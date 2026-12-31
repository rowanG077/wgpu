//! Optional, swapchain-local presentation feedback in the first-pixel-out time domain.
mod ffi;

use alloc::{boxed::Box, vec::Vec};
use arrayvec::ArrayVec;
use ash::{khr, vk};
use core::{ffi::CStr, ptr};
use parking_lot::Mutex;

use super::{Adapter, DeviceShared};

const TIMING: &CStr = c"VK_EXT_present_timing";
const REQUIRED: [&CStr; 3] = [
    TIMING,
    c"VK_KHR_present_id2",
    c"VK_KHR_calibrated_timestamps",
];
const SLOTS: u32 = 64;

#[derive(Default)]
pub(super) struct Enable {
    timing: ffi::Features,
    id: ffi::IdFeatures,
}

// None means no feedback. Absolute presentation targets are optional.
pub(super) fn capabilities(
    instance: &super::InstanceShared,
    device: vk::PhysicalDevice,
    properties: &super::adapter::PhysicalDeviceProperties,
) -> Option<bool> {
    if !instance
        .flags
        .contains(wgt::InstanceFlags::VULKAN_PRESENT_TIMING)
        || instance.instance_api_version < vk::API_VERSION_1_1
        || !instance
            .extensions
            .contains(&khr::get_surface_capabilities2::NAME)
        || !REQUIRED.iter().all(|e| properties.supports_extension(e))
    {
        return None;
    }
    let mut ids = ffi::IdFeatures::default();
    let mut timing = ffi::Features {
        next: ptr::from_mut(&mut ids).cast(),
        ..Default::default()
    };
    let mut query = vk::PhysicalDeviceFeatures2 {
        p_next: ptr::from_mut(&mut timing).cast(),
        ..Default::default()
    };
    // SAFETY: both output structures are supported by this device and outlive the query.
    unsafe {
        instance
            .raw
            .get_physical_device_features2(device, &mut query)
    };
    (timing.timing != 0 && ids.enabled != 0).then_some(timing.absolute != 0)
}

impl Enable {
    pub(super) fn configure(
        &mut self,
        adapter: &Adapter,
        extensions: &mut Vec<&'static CStr>,
        info: &mut vk::DeviceCreateInfo<'_>,
    ) {
        let Some(absolute) = adapter.private_caps.present_timing else {
            return;
        };
        if REQUIRED.iter().any(|e| extensions.contains(e)) {
            return;
        }
        self.id.enabled = vk::TRUE;
        self.id.next = info.p_next.cast_mut();
        self.timing.timing = vk::TRUE;
        self.timing.absolute = absolute.into();
        self.timing.next = ptr::from_mut(&mut self.id).cast();
        info.p_next = ptr::from_ref(&self.timing).cast();
        extensions.extend(REQUIRED);
    }
}

pub(super) fn support(device: &DeviceShared, surface: vk::SurfaceKHR) -> Option<bool> {
    let absolute = device.private_caps.present_timing?;
    if !device.enabled_extensions.contains(&TIMING) {
        return None;
    }
    let instance = &device.instance;
    let get = khr::get_surface_capabilities2::Instance::new(&instance.entry, &instance.raw);
    let mut ids = ffi::IdCapabilities::default();
    let mut caps = ffi::Capabilities {
        next: ptr::from_mut(&mut ids).cast(),
        ..Default::default()
    };
    let mut output = vk::SurfaceCapabilities2KHR {
        p_next: ptr::from_mut(&mut caps).cast(),
        ..Default::default()
    };
    let input = vk::PhysicalDeviceSurfaceInfo2KHR::default().surface(surface);
    // SAFETY: both extensions were enabled together, and surface belongs to this instance.
    let result = unsafe {
        get.get_physical_device_surface_capabilities2(device.physical_device, &input, &mut output)
    };
    (result.is_ok()
        && ids.supported != 0
        && caps.timing != 0
        && caps.stages & ffi::FIRST_PIXEL_OUT != 0)
        .then_some(absolute && caps.absolute != 0)
}

pub(super) const FLAGS: vk::SwapchainCreateFlagsKHR =
    vk::SwapchainCreateFlagsKHR::from_raw(ffi::CREATE_ID | ffi::CREATE_TIMING);

/// Timing data for an acquired Vulkan swapchain image, in nanoseconds.
/// Targets and reports use CLOCK_MONOTONIC, independent of the swapchain clock.
#[derive(Debug)]
pub struct PresentationTiming {
    /// First requested ID in the current swapchain time domain, or zero before its first request.
    pub first_id: u64,
    presented: ArrayVec<(u64, u64), 8>,
    /// Refresh duration in nanoseconds (minimum for VRR), or zero when unknown.
    pub refresh_ns: u64,
    /// True when Vulkan reports that the surface is currently using variable refresh.
    pub variable_refresh: bool,
    /// Whether this swapchain accepts absolute presentation targets.
    pub can_target: bool,
    host_offset: i128,
    request: Mutex<(u64, u64)>,
}

impl PresentationTiming {
    /// Completed, non-discarded (ID, timestamp) pairs in presentation order.
    pub fn presented(&self) -> &[(u64, u64)] {
        &self.presented
    }

    /// Request feedback for this image. IDs must strictly increase on this swapchain.
    /// A zero target leaves scheduling to the compositor.
    pub fn request(&self, id: u64, target_ns: u64) {
        let target = if self.can_target && target_ns != 0 {
            u64::try_from(i128::from(target_ns) - self.host_offset).unwrap_or(0)
        } else {
            0
        };
        *self.request.lock() = (id, target);
    }
}

struct Domain {
    clock: i32,
    id: u64,
    counter: u64,
    calibrate: Option<vk::PFN_vkGetCalibratedTimestampsKHR>,
}

impl Domain {
    fn query(get: ffi::GetDomains, device: &DeviceShared, raw: vk::SwapchainKHR) -> Option<Self> {
        let dev = device.raw.handle();
        let mut clocks = [-1; 8];
        let mut ids = [0; 8];
        let mut out = ffi::Domains {
            count: clocks.len() as u32,
            domains: clocks.as_mut_ptr(),
            ids: ids.as_mut_ptr(),
            ..Default::default()
        };
        let mut counter = 0;
        // SAFETY: the swapchain has both timing and ID flags.
        unsafe { get(dev, raw, &mut out, &mut counter) }
            .result()
            .ok()?;
        let index = clocks
            .iter()
            .position(|&d| d == ffi::CLOCK_MONOTONIC)
            .or_else(|| clocks.iter().position(|&d| d == ffi::STAGE_LOCAL))?;
        let clock = clocks[index];
        let calibrate = if clock == ffi::STAGE_LOCAL {
            let inst = &device.instance;
            let api = khr::calibrated_timestamps::Instance::new(&inst.entry, &inst.raw);
            // SAFETY: VK_KHR_calibrated_timestamps is enabled with timing.
            let supported = unsafe {
                api.get_physical_device_calibrateable_time_domains(device.physical_device)
            }
            .ok()?;
            if !supported.contains(&vk::TimeDomainKHR::CLOCK_MONOTONIC)
                || !supported.contains(&vk::TimeDomainKHR::from_raw(clock))
            {
                return None;
            }
            let api = khr::calibrated_timestamps::Device::new(&inst.raw, &device.raw);
            Some(api.fp().get_calibrated_timestamps_khr)
        } else {
            None
        };
        Some(Self {
            clock,
            id: ids[index],
            counter,
            calibrate,
        })
    }

    fn host_offset(&self, dev: vk::Device, raw: vk::SwapchainKHR) -> Option<i128> {
        let Some(calibrate) = self.calibrate else {
            return Some(0);
        };
        let stage = ffi::Calibration {
            swapchain: raw,
            stage: ffi::FIRST_PIXEL_OUT,
            domain_id: self.id,
            ..Default::default()
        };
        let queries = [
            vk::CalibratedTimestampInfoKHR::default()
                .time_domain(vk::TimeDomainKHR::CLOCK_MONOTONIC),
            vk::CalibratedTimestampInfoKHR {
                p_next: ptr::from_ref(&stage).cast(),
                time_domain: vk::TimeDomainKHR::from_raw(self.clock),
                ..Default::default()
            },
        ];
        let mut stamps = [0; 2];
        let mut deviation = 0;
        // SAFETY: both domains were advertised, and stage belongs to this swapchain.
        unsafe {
            calibrate(
                dev,
                2,
                queries.as_ptr(),
                stamps.as_mut_ptr(),
                &mut deviation,
            )
        }
        .result()
        .ok()?;
        let [host, local] = stamps;
        (local != 0 && deviation < 1_000_000).then_some(i128::from(host) - i128::from(local))
    }
}

pub(super) struct Timing {
    domain: Domain,
    get_domains: ffi::GetDomains,
    get_results: ffi::GetResults,
    get_properties: ffi::GetProperties,
    first_id: u64,
    last_id: u64,
    pending: u32,
    variable_refresh: bool,
    can_target: bool,
    disabled: bool,
}

impl Timing {
    pub(super) fn new(
        device: &DeviceShared,
        raw: vk::SwapchainKHR,
        can_target: bool,
    ) -> Option<Self> {
        let dev = device.raw.handle();
        // SAFETY: these four entry points have the Vulkan registry signatures in ffi.
        macro_rules! load {
            ($name:expr, $ty:ty) => {{
                let function = unsafe {
                    device
                        .instance
                        .raw
                        .get_device_proc_addr(dev, $name.as_ptr())
                }?;
                unsafe { core::mem::transmute::<unsafe extern "system" fn(), $ty>(function) }
            }};
        }
        let domains = load!(c"vkGetSwapchainTimeDomainPropertiesEXT", ffi::GetDomains);
        let set_size = load!(c"vkSetSwapchainPresentTimingQueueSizeEXT", ffi::SetSize);
        let get_properties = load!(c"vkGetSwapchainTimingPropertiesEXT", ffi::GetProperties);
        let get_results = load!(c"vkGetPastPresentationTimingEXT", ffi::GetResults);
        unsafe { set_size(dev, raw, SLOTS) }.result().ok()?;
        Some(Self {
            domain: Domain::query(domains, device, raw)?,
            get_domains: domains,
            get_results,
            get_properties,
            first_id: 0,
            last_id: 0,
            pending: 0,
            variable_refresh: false,
            can_target,
            disabled: false,
        })
    }

    pub(super) fn acquire(
        &mut self,
        device: &DeviceShared,
        raw: vk::SwapchainKHR,
    ) -> Option<Box<PresentationTiming>> {
        let dev = device.raw.handle();
        if self.disabled {
            return None;
        }
        let mut presented = ArrayVec::new();
        let mut refresh_ns = 0;
        let mut host_offset = None;
        if self.pending != 0 {
            let mut props = ffi::Properties::default();
            let result = unsafe { (self.get_properties)(dev, raw, &mut props, ptr::null_mut()) };
            if !matches!(result, vk::Result::SUCCESS | vk::Result::NOT_READY) {
                self.disabled = true;
                return None;
            }
            if result == vk::Result::SUCCESS {
                refresh_ns = props.duration;
                self.variable_refresh = props.interval == u64::MAX;
            }
            let input = ffi::PastInfo {
                swapchain: raw,
                ..Default::default()
            };
            let mut stages = [ffi::Stage::default(); 8];
            let mut records = [ffi::Record::default(); 8];
            for (record, stage) in records.iter_mut().zip(stages.iter_mut()) {
                record.stage_count = 1;
                record.stages = stage;
            }
            let mut results = ffi::Results {
                count: records.len() as u32,
                entries: records.as_mut_ptr(),
                ..Default::default()
            };
            // SAFETY: acquisition serializes host access. We request exactly one stage per present.
            let status = unsafe { (self.get_results)(dev, &input, &mut results) };
            if !matches!(status, vk::Result::SUCCESS | vk::Result::INCOMPLETE) {
                self.disabled = true;
                return None;
            }
            if results.domains_counter != self.domain.counter {
                // A window can move to another display without replacing its swapchain.
                let Some(domain) = Domain::query(self.get_domains, device, raw) else {
                    self.disabled = true;
                    return None;
                };
                self.domain = domain;
                self.first_id = 0;
            }
            for (record, stage) in records.iter().zip(&stages).take(results.count as usize) {
                if record.complete == 0 {
                    continue;
                }
                self.pending = self.pending.saturating_sub(1);
                if self.first_id != 0
                    && record.id >= self.first_id
                    && record.domain_id == self.domain.id
                    && record.domain == self.domain.clock
                    && record.stage_count == 1
                    && stage.stage == ffi::FIRST_PIXEL_OUT
                    && stage.time != 0
                    && stage.time != u64::MAX
                {
                    presented.push((record.id, stage.time));
                }
            }
            // Complete the queue accounting even if this clock sample is unavailable.
            let offset = self.domain.host_offset(dev, raw)?;
            for (_, stamp) in &mut presented {
                *stamp = u64::try_from(i128::from(*stamp) + offset).ok()?;
            }
            host_offset = Some(offset);
        }
        Some(Box::new(PresentationTiming {
            first_id: self.first_id,
            presented,
            refresh_ns,
            variable_refresh: self.variable_refresh,
            can_target: self.can_target && host_offset.is_some(),
            host_offset: host_offset.unwrap_or(0),
            request: Mutex::new((0, 0)),
        }))
    }

    pub(super) fn queue(
        &mut self,
        frame: &PresentationTiming,
        info: &vk::PresentInfoKHR<'_>,
        present: impl FnOnce(&vk::PresentInfoKHR<'_>) -> Result<bool, vk::Result>,
    ) -> Result<bool, vk::Result> {
        let (id, target) = *frame.request.lock();
        if self.disabled
            || frame.first_id != self.first_id
            || id <= self.last_id
            || self.pending >= SLOTS
        {
            return present(info);
        }
        let timing = ffi::Timing {
            queries: ffi::FIRST_PIXEL_OUT,
            domain_id: self.domain.id,
            target_stage: ffi::FIRST_PIXEL_OUT,
            target,
            flags: if target != 0 { ffi::NEAREST_REFRESH } else { 0 },
            ..Default::default()
        };
        let mut timings = ffi::Timings {
            count: 1,
            timings: &timing,
            next: info.p_next.cast_mut(),
            ..Default::default()
        };
        let ids = ffi::PresentId {
            count: 1,
            ids: &id,
            next: ptr::from_mut(&mut timings).cast(),
            ..Default::default()
        };
        let enriched = vk::PresentInfoKHR {
            p_next: ptr::from_ref(&ids).cast(),
            ..*info
        };
        let result = present(&enriched);
        if result.is_ok() {
            if self.first_id == 0 {
                self.first_id = id;
            }
            self.last_id = id;
            self.pending += 1;
        }
        result
    }
}
