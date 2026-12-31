use alloc::boxed::Box;
use windows::Win32::Graphics::Dxgi::{IDXGISwapChain3, DXGI_FRAME_STATISTICS};

use super::time::qpc_ns;

// DXGI permits up to 16 swapchain buffers.
const SLOTS: usize = 16;

#[derive(Default)]
pub(crate) struct Timing {
    started: bool,
    // Key by the exact ID returned after Present, including when a frame is skipped.
    pending: [(u32, u64); SLOTS],
    sync: Option<(u32, u64)>,
}

impl Timing {
    pub(crate) fn new(flags: wgt::InstanceFlags) -> Option<Self> {
        flags
            .contains(wgt::InstanceFlags::PRESENTATION_FEEDBACK)
            .then(Self::default)
    }

    pub(crate) fn presented(
        &mut self,
        chain: &IDXGISwapChain3,
        id: u64,
        status: windows::core::HRESULT,
    ) {
        // A successful HRESULT such as DXGI_STATUS_OCCLUDED need not mean a flip was queued.
        if status != windows::Win32::Foundation::S_OK {
            *self = Self::default();
            return;
        }
        // SAFETY: the swapchain lock also serializes Present and this query.
        if let Ok(count) = unsafe { chain.GetLastPresentCount() } {
            self.record(count, id);
        }
    }

    fn record(&mut self, count: u32, id: u64) {
        self.started = true;
        self.pending[count as usize % SLOTS] = (count, id);
    }

    pub(crate) fn acquire(&mut self, chain: &IDXGISwapChain3) -> Box<wgt::PresentationFeedback> {
        let mut frame = crate::new_presentation_feedback();
        if !self.started {
            return frame;
        }
        let mut stats = DXGI_FRAME_STATISTICS::default();
        // SAFETY: stats is writable and the swapchain lock is held.
        if unsafe { chain.GetFrameStatistics(&mut stats) }.is_err() {
            // Includes DXGI_ERROR_FRAME_STATISTICS_DISJOINT on mode changes.
            *self = Self::default();
            return frame;
        }
        if stats.SyncQPCTime > 0 {
            let time = qpc_ns(stats.SyncQPCTime as u64) as u64;
            if let Some((frame_id, timestamp)) = self.report(
                stats.PresentCount,
                stats.PresentRefreshCount,
                stats.SyncRefreshCount,
                time,
            ) {
                frame.presented.push(wgt::PresentedFrame {
                    frame_id,
                    timestamp: wgt::PresentationTimestamp(timestamp.into()),
                });
            }
        }
        frame
    }

    fn report(&mut self, count: u32, refresh: u32, sync: u32, time: u64) -> Option<(u64, u64)> {
        let previous = self.sync.replace((sync, time));
        let slot = &mut self.pending[count as usize % SLOTS];
        if slot.0 != count || slot.1 == 0 {
            return None;
        }
        // SyncQPCTime timestamps a sampled vblank, which can differ from the
        // displayed frame's vblank. Use refresh counters, never submission rate.
        let delta = refresh.wrapping_sub(sync) as i32;
        let display = if delta == 0 {
            time
        } else {
            let (last_sync, last_time) = previous?;
            let elapsed = sync.wrapping_sub(last_sync);
            let period = time
                .checked_sub(last_time)?
                .checked_div(u64::from(elapsed))?;
            if !(1_000_000..=50_000_000).contains(&period) || delta.unsigned_abs() > SLOTS as u32 {
                return None;
            }
            time.checked_add_signed(i64::from(delta) * period as i64)?
        };
        Some((core::mem::take(&mut slot.1), display))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_report_the_displayed_present_once() {
        let mut timing = Timing::default();
        timing.record(4, 100);
        timing.record(5, 200);
        assert_eq!(
            timing.report(5, 10, 10, 100_000_000),
            Some((200, 100_000_000))
        );
        assert_eq!(timing.report(5, 10, 11, 110_000_000), None);
        timing.record(20, 300);
        assert_eq!(timing.report(4, 12, 12, 120_000_000), None);
        assert_eq!(
            timing.report(20, 12, 12, 120_000_000),
            Some((300, 120_000_000))
        );
    }

    #[test]
    fn sync_sample_is_adjusted_to_the_presented_refresh_across_rollover() {
        let mut timing = Timing::default();
        timing.record(8, 1);
        assert_eq!(timing.report(7, u32::MAX, u32::MAX, 100_000_000), None);
        assert_eq!(timing.report(8, 0, 1, 120_000_000), Some((1, 110_000_000)));
        timing.record(9, 2);
        assert_eq!(timing.report(9, 4, 3, 140_000_000), Some((2, 150_000_000)));
    }
}
