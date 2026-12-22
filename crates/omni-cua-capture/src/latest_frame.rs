use crate::pipeline::{CapturedFrame, EncodedFrameImage, FramePerfMetrics};
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::FramePacket;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Number of recent encoded frame images retained to prevent Producer/Consumer races between
/// `watch::Receiver::borrow_and_update` and `LatestFrameImageReader::image_for_seq`.
const IMAGE_RING_CAPACITY: usize = 4;

type ImageRingEntry = (u64, EncodedFrameImage, Option<FramePerfMetrics>);

/// Read-only zero-copy handle for retrieving the encoded image attached to a `FramePacket` seq.
#[derive(Debug, Clone)]
pub struct LatestFrameImageReader {
    inner: Arc<Mutex<VecDeque<ImageRingEntry>>>,
}

impl LatestFrameImageReader {
    /// Returns the encoded image matching `frame_seq`, if one was captured for that exact sequence.
    pub fn image_for_seq(&self, frame_seq: u64) -> Option<EncodedFrameImage> {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .iter()
            .rev()
            .find(|(seq, _, _)| *seq == frame_seq)
            .map(|(_, img, _)| img.clone())
    }

    /// Returns capture pipeline micro-timings matching `frame_seq`, if recorded.
    pub fn perf_for_seq(&self, frame_seq: u64) -> Option<FramePerfMetrics> {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .iter()
            .rev()
            .find(|(seq, _, _)| *seq == frame_seq)
            .and_then(|(_, _, perf)| *perf)
    }
}

/// Non-blocking latest-frame slot backed by `tokio::sync::watch`.
///
/// Producers overwrite stale unread frames without ever blocking the capture pipeline.
#[derive(Debug)]
pub struct LatestFrameSlot {
    tx: watch::Sender<Option<FramePacket>>,
    recent_images: Arc<Mutex<VecDeque<ImageRingEntry>>>,
    dropped_frames: AtomicU64,
}

impl LatestFrameSlot {
    pub fn new() -> (Self, watch::Receiver<Option<FramePacket>>) {
        let (tx, rx) = watch::channel(None);
        (
            Self {
                tx,
                recent_images: Arc::new(Mutex::new(VecDeque::with_capacity(IMAGE_RING_CAPACITY))),
                dropped_frames: AtomicU64::new(0),
            },
            rx,
        )
    }

    /// Returns a cheap cloneable reader handle for retrieving the encoded image paired with
    /// published frames.
    pub fn image_reader(&self) -> LatestFrameImageReader {
        LatestFrameImageReader {
            inner: Arc::clone(&self.recent_images),
        }
    }

    /// Publishes a metadata-only frame; returns `false` if a failpoint simulates a capture drop.
    pub fn publish(&self, frame: FramePacket) -> bool {
        self.publish_captured(CapturedFrame::metadata_only(frame))
    }

    /// Publishes the latest observation. A metadata-only heartbeat with identical
    /// geometry carries no new observation and must not hide an unread change.
    /// Returns `false` if a failpoint simulates a capture drop.
    pub fn publish_captured(&self, frame: CapturedFrame) -> bool {
        if omni_fail_point_return!("capture::stream::frame_drop", "simulated frame drop").is_some()
        {
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let packet = &frame.packet;
        if frame.image.is_none()
            && !packet.is_keyframe
            && packet.changed_ratio == 0.0
            && packet.dirty_rects.is_empty()
            && self
                .tx
                .borrow()
                .as_ref()
                .is_some_and(|prior| prior.width == packet.width && prior.height == packet.height)
        {
            return true;
        }
        if let Some(img) = frame.image {
            let mut guard = match self.recent_images.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.len() >= IMAGE_RING_CAPACITY {
                guard.pop_front();
            }
            guard.push_back((frame.packet.frame_seq, img, frame.perf));
        }
        self.tx.send_replace(Some(frame.packet));
        true
    }

    pub fn latest(&self) -> Option<FramePacket> {
        self.tx.borrow().clone()
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}
