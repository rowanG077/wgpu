use arrayvec::ArrayVec;
use parking_lot::Mutex;

/// Timing data for an acquired swapchain image, in nanoseconds.
/// Targets and reports use the same clock as [`crate::Adapter::get_presentation_timestamp`].
#[derive(Debug, Default)]
pub struct PresentationTiming {
    /// First requested ID in the current swapchain time domain, or zero before its first request.
    pub first_id: u64,
    pub(crate) presented: ArrayVec<(u64, u64), 8>,
    /// Refresh duration in nanoseconds (minimum for VRR), or zero when unknown.
    pub refresh_ns: u64,
    /// True when the driver reports that the surface is currently using variable refresh.
    pub variable_refresh: bool,
    /// Whether this swapchain accepts absolute presentation targets.
    pub can_target: bool,
    pub(crate) host_offset: i128,
    pub(crate) request: Mutex<(u64, u64)>,
}

impl PresentationTiming {
    /// Completed, non-discarded (ID, timestamp) pairs in presentation order.
    pub fn presented(&self) -> &[(u64, u64)] {
        &self.presented
    }

    /// Request feedback for this image. IDs must strictly increase on this swapchain.
    /// A zero target or a feedback-only swapchain leaves scheduling to the compositor.
    pub fn request(&self, id: u64, target_ns: u64) {
        let target = if self.can_target && target_ns != 0 {
            u64::try_from(i128::from(target_ns) - self.host_offset).unwrap_or(0)
        } else {
            0
        };
        *self.request.lock() = (id, target);
    }
}
