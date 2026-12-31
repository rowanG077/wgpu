//! Optional, swapchain-local presentation feedback in the first-pixel-out time domain.
mod ffi;

use alloc::boxed::Box;
use ash::{khr, vk};
use core::{ffi::CStr, ptr};

use super::DeviceShared;

const TIMING: &CStr = c"VK_EXT_present_timing";
pub(super) const REQUIRED: [&CStr; 3] = [
    TIMING,
    c"VK_KHR_present_id2",
    c"VK_KHR_calibrated_timestamps",
];
const SLOTS: u32 = 64;
#[cfg(windows)]
const HOST_CLOCK: vk::TimeDomainKHR = vk::TimeDomainKHR::QUERY_PERFORMANCE_COUNTER;
#[cfg(target_os = "linux")]
const HOST_CLOCK: vk::TimeDomainKHR = vk::TimeDomainKHR::CLOCK_MONOTONIC;

#[derive(Debug, Default)]
pub(super) struct Features {
    pub timing: ffi::Features,
    pub id: ffi::IdFeatures,
}

impl Features {
    pub fn supported(&self) -> bool {
        self.timing.timing != 0 && self.id.enabled != 0
    }

    pub fn enabled() -> Self {
        let mut features = Self::default();
        features.timing.timing = vk::TRUE;
        features.id.enabled = vk::TRUE;
        features
    }
}

pub(super) fn supported(device: &DeviceShared, surface: vk::SurfaceKHR) -> bool {
    if !device
        .instance
        .flags
        .contains(wgt::InstanceFlags::PRESENTATION_FEEDBACK)
        || !device.enabled_extensions.contains(&TIMING)
    {
        return false;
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
    result.is_ok()
        && ids.supported != 0
        && caps.timing != 0
        && caps.stages & ffi::FIRST_PIXEL_OUT != 0
}

pub(super) const FLAGS: vk::SwapchainCreateFlagsKHR =
    vk::SwapchainCreateFlagsKHR::from_raw(ffi::CREATE_ID | ffi::CREATE_TIMING);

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
            .position(|&d| d == HOST_CLOCK.as_raw())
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
            if !supported.contains(&HOST_CLOCK)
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

    fn timestamp(
        &self,
        record: &ffi::Record,
        stage: &ffi::Stage,
        offset: Option<i128>,
    ) -> Option<wgt::PresentationTimestamp> {
        if record.domain_id != self.id
            || record.domain != self.clock
            || record.stage_count != 1
            || stage.stage != ffi::FIRST_PIXEL_OUT
            || stage.time == 0
            || stage.time == u64::MAX
        {
            return None;
        }
        let time = u128::try_from(i128::from(stage.time) + offset?).ok()?;
        Some(wgt::PresentationTimestamp(time))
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
            vk::CalibratedTimestampInfoKHR::default().time_domain(HOST_CLOCK),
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
        // Only the calibration API returns raw QPC ticks. Present times are in nanoseconds.
        #[cfg(windows)]
        let host = crate::auxil::dxgi::time::qpc_ns(host) as u64;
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
    disabled: bool,
}

impl Timing {
    pub(super) fn new(device: &DeviceShared, raw: vk::SwapchainKHR) -> Option<Self> {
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
        // SAFETY: The swapchain was created with timing enabled and has no pending requests.
        unsafe { set_size(dev, raw, SLOTS) }.result().ok()?;
        Some(Self {
            domain: Domain::query(domains, device, raw)?,
            get_domains: domains,
            get_results,
            get_properties,
            first_id: 0,
            last_id: 0,
            pending: 0,
            disabled: false,
        })
    }

    pub(super) fn acquire(
        &mut self,
        device: &DeviceShared,
        raw: vk::SwapchainKHR,
    ) -> Option<Box<wgt::PresentationFeedback>> {
        let dev = device.raw.handle();
        if self.disabled {
            return None;
        }
        let mut frame = crate::new_presentation_feedback();
        if self.pending != 0 {
            let mut props = ffi::Properties::default();
            // SAFETY: The swapchain is live and exclusively held throughout acquisition.
            let result = unsafe { (self.get_properties)(dev, raw, &mut props, ptr::null_mut()) };
            if !matches!(result, vk::Result::SUCCESS | vk::Result::NOT_READY) {
                self.disabled = true;
                return None;
            }
            if result == vk::Result::SUCCESS
                && props.duration != 0
                && props.interval == props.duration
            {
                frame.refresh_interval = Some(core::time::Duration::from_nanos(props.duration));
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
            if results.count == 0 {
                return Some(frame);
            }
            let offset = self.domain.host_offset(dev, raw);
            for (record, stage) in records.iter().zip(&stages).take(results.count as usize) {
                if record.complete == 0 {
                    continue;
                }
                self.pending = self.pending.saturating_sub(1);
                if self.first_id == 0 || record.id < self.first_id {
                    continue;
                }
                if let Some(timestamp) = self.domain.timestamp(record, stage, offset) {
                    frame.presented.push(wgt::PresentedFrame {
                        frame_id: record.id,
                        timestamp,
                    });
                }
            }
        }
        Some(frame)
    }

    pub(super) fn queue(
        &mut self,
        id: u64,
        info: &vk::PresentInfoKHR<'_>,
        present: impl FnOnce(&vk::PresentInfoKHR<'_>) -> Result<bool, vk::Result>,
    ) -> Result<bool, vk::Result> {
        if self.disabled || id <= self.last_id || self.pending >= SLOTS {
            return present(info);
        }
        let timing = ffi::Timing {
            queries: ffi::FIRST_PIXEL_OUT,
            domain_id: self.domain.id,
            target_stage: ffi::FIRST_PIXEL_OUT,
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
        // Vulkan requires IDs to increase even when a presentation fails.
        self.last_id = id;
        let result = present(&enriched);
        if result.is_ok() {
            if self.first_id == 0 {
                self.first_id = id;
            }
            self.pending += 1;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_displayed_frames_in_the_calibrated_domain_are_reported() {
        let domain = Domain {
            clock: ffi::STAGE_LOCAL,
            id: 8,
            counter: 1,
            calibrate: None,
        };
        let mut record = ffi::Record {
            domain: domain.clock,
            domain_id: domain.id,
            stage_count: 1,
            ..Default::default()
        };
        let mut stage = ffi::Stage {
            stage: ffi::FIRST_PIXEL_OUT,
            time: 12_000,
        };
        assert_eq!(
            domain.timestamp(&record, &stage, Some(-2_000)),
            Some(wgt::PresentationTimestamp(10_000))
        );
        assert_eq!(domain.timestamp(&record, &stage, None), None);
        record.domain_id = 7;
        assert_eq!(domain.timestamp(&record, &stage, Some(0)), None);
        record.domain_id = domain.id;
        for missing in [0, u64::MAX] {
            stage.time = missing;
            assert_eq!(domain.timestamp(&record, &stage, Some(1)), None);
        }
    }
}
