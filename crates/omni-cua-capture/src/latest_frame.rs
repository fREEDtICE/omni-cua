use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::FramePacket;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::watch;

/// Non-blocking latest-frame slot backed by `tokio::sync::watch`.
///
/// Producers overwrite stale unread frames without ever blocking the capture pipeline.
#[derive(Debug)]
pub struct LatestFrameSlot {
    tx: watch::Sender<Option<FramePacket>>,
    dropped_frames: AtomicU64,
}

impl LatestFrameSlot {
    pub fn new() -> (Self, watch::Receiver<Option<FramePacket>>) {
        let (tx, rx) = watch::channel(None);
        (
            Self {
                tx,
                dropped_frames: AtomicU64::new(0),
            },
            rx,
        )
    }

    /// Publishes the newest frame; returns `false` if a failpoint simulates a capture drop.
    pub fn publish(&self, frame: FramePacket) -> bool {
        if omni_fail_point_return!("capture::stream::frame_drop", "simulated frame drop").is_some()
        {
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.tx.send_replace(Some(frame));
        true
    }

    pub fn latest(&self) -> Option<FramePacket> {
        self.tx.borrow().clone()
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}
