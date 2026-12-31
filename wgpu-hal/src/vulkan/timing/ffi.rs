//! VK_EXT_present_timing and VK_KHR_present_id2 declarations missing from ash 0.38.
//! Field order and structure tags follow the Vulkan registry.
use ash::vk;
use core::ffi::c_void;

pub const CREATE_TIMING: u32 = 0x200;
pub const CREATE_ID: u32 = 0x40;
pub const FIRST_PIXEL_OUT: u32 = 4;
pub const STAGE_LOCAL: i32 = 1000208000;

macro_rules! structure {
    ($name:ident, $tag:literal, $($field:ident: $ty:ty),* $(,)?) => {
        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        pub struct $name {
            pub s_type: vk::StructureType,
            pub next: *mut c_void,
            $(pub $field: $ty,)*
        }
        impl Default for $name {
            fn default() -> Self {
                Self {
                    s_type: vk::StructureType::from_raw($tag),
                    next: core::ptr::null_mut(),
                    $($field: Default::default(),)*
                }
            }
        }
    };
}

// SAFETY: Layout and allowed chains match vk.xml. The next pointers only link the feature query.
unsafe impl vk::ExtendsPhysicalDeviceFeatures2 for Features {}
unsafe impl vk::ExtendsDeviceCreateInfo for Features {}
unsafe impl Send for Features {}
unsafe impl Sync for Features {}
unsafe impl vk::ExtendsPhysicalDeviceFeatures2 for IdFeatures {}
unsafe impl vk::ExtendsDeviceCreateInfo for IdFeatures {}
unsafe impl Send for IdFeatures {}
unsafe impl Sync for IdFeatures {}

structure!(Features, 1000208000, timing: u32, absolute: u32, relative: u32);
structure!(IdFeatures, 1000479002, enabled: u32);
structure!(Capabilities, 1000208008, timing: u32, absolute: u32, relative: u32, stages: u32);
structure!(IdCapabilities, 1000479000, supported: u32);
structure!(Calibration, 1000208009, swapchain: vk::SwapchainKHR, stage: u32, domain_id: u64);
structure!(Properties, 1000208001, duration: u64, interval: u64);
structure!(Domains, 1000208002, count: u32, domains: *mut i32, ids: *mut u64);
structure!(PresentId, 1000479001, count: u32, ids: *const u64);
structure!(Timings, 1000208003, count: u32, timings: *const Timing);
structure!(Timing, 1000208004, flags: u32, target: u64, domain_id: u64, queries: u32, target_stage: u32);
structure!(PastInfo, 1000208005, flags: u32, swapchain: vk::SwapchainKHR);
structure!(Results, 1000208006, properties_counter: u64, domains_counter: u64, count: u32, entries: *mut Record);
structure!(Record, 1000208007, id: u64, target: u64, stage_count: u32, stages: *mut Stage, domain: i32, domain_id: u64, complete: u32);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Stage {
    pub stage: u32,
    pub time: u64,
}

pub type SetSize = unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, u32) -> vk::Result;
pub type GetDomains =
    unsafe extern "system" fn(vk::Device, vk::SwapchainKHR, *mut Domains, *mut u64) -> vk::Result;
pub type GetProperties = unsafe extern "system" fn(
    vk::Device,
    vk::SwapchainKHR,
    *mut Properties,
    *mut u64,
) -> vk::Result;
pub type GetResults =
    unsafe extern "system" fn(vk::Device, *const PastInfo, *mut Results) -> vk::Result;
