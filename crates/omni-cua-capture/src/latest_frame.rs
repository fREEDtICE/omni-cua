use crate::pipeline::{CaptureError, CapturedFrame, EncodedFrameImage, FramePerfMetrics};
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::{FramePacket, StreamConfig};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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

#[derive(Debug)]
pub(crate) struct FrameStream {
    tx: watch::Sender<Option<FramePacket>>,
    subscription: Arc<FrameSubscription>,
}

/// Serializes task subscription with one device sample, through image publication.
/// Does not own a frame sender, so device disconnects still close the channel.
#[derive(Debug)]
pub struct FrameSubscription {
    sample: tokio::sync::Mutex<()>,
    config: watch::Sender<Option<StreamConfig>>,
    pending: Mutex<Option<(Instant, Instant)>>,
}

impl FrameSubscription {
    /// An atom-only node may never start capture. Once configured, losing
    /// the producer is terminal even if the remote subscriber saw EOF first.
    pub fn has_subscribed(&self) -> bool {
        self.config.borrow().is_some()
    }

    /// Ask the resident capture stream for one observation after the batch.
    /// No timer or background polling when there is no input.
    pub fn request_observation(&self) {
        let now = Instant::now();
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = Some((now, now));
    }

    pub async fn subscribe(
        &self,
        cfg: StreamConfig,
        receiver: &watch::Receiver<Option<FramePacket>>,
    ) -> watch::Receiver<Option<FramePacket>> {
        let _boundary = self.sample.lock().await;
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.config.send_replace(Some(cfg));
        receiver.clone()
    }
}

impl FrameStream {
    /// Allow one real sample through the normal encoder, including a static
    /// sample. The regular 120 ms coalescing window still applies in Runtime.
    pub(crate) fn observation_due(&self, moved: bool) -> bool {
        let mut request = self
            .subscription
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some((start, quiet)) = request.as_mut() else {
            return false;
        };
        let now = Instant::now();
        if moved {
            *quiet = now;
        }
        let age = now.duration_since(*start);
        if age < Duration::from_millis(250)
            && now.duration_since(*quiet) < Duration::from_millis(75)
        {
            return false;
        }
        *request = None;
        // Never wake an idle stream for a previous action long after settlement.
        age < Duration::from_millis(350)
    }

    pub(crate) fn active_config(&self) -> Option<StreamConfig> {
        // LocalDeviceNode retains the original receiver. Tasks (including SSE
        // streams on the node server) each hold a clone only while subscribed.
        if self.tx.receiver_count() > 1 {
            self.subscription.config.borrow().clone()
        } else {
            None
        }
    }
}

/// Non-blocking latest-frame slot backed by `tokio::sync::watch`.
///
/// Producers overwrite stale unread frames without ever blocking the capture pipeline.
#[derive(Debug)]
pub struct LatestFrameSlot {
    pub(crate) stream: Arc<FrameStream>,
    recent_images: Arc<Mutex<VecDeque<ImageRingEntry>>>,
    dropped_frames: AtomicU64,
}

impl LatestFrameSlot {
    pub fn new() -> (Self, watch::Receiver<Option<FramePacket>>) {
        let (tx, rx) = watch::channel(None);
        (
            Self {
                stream: Arc::new(FrameStream {
                    tx,
                    subscription: Arc::new(FrameSubscription {
                        sample: tokio::sync::Mutex::new(()),
                        config: watch::channel(None).0,
                        pending: Mutex::new(None),
                    }),
                }),
                recent_images: Arc::new(Mutex::new(VecDeque::with_capacity(IMAGE_RING_CAPACITY))),
                dropped_frames: AtomicU64::new(0),
            },
            rx,
        )
    }

    /// The active task can update the resident filter without retaining the frame sender.
    pub fn subscription(&self) -> Arc<FrameSubscription> {
        self.stream.subscription.clone()
    }

    /// Device callback only. Call from the capture thread, outside the async runtime.
    /// The next subscriber sees either the previous baseline or the fully published one.
    pub fn capture_and_publish(
        &self,
        capture: impl FnOnce() -> Result<Option<CapturedFrame>, CaptureError>,
    ) -> Result<(), CaptureError> {
        let _boundary = self.stream.subscription.sample.blocking_lock();
        if let Some(frame) = capture()? {
            self.publish_captured(frame);
        }
        Ok(())
    }

    /// Stop reading the remote SSE stream when its task releases the receiver.
    pub async fn closed(&self) {
        self.stream.tx.closed().await;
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
                .stream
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
        self.stream.tx.send_replace(Some(frame.packet));
        true
    }

    pub fn latest(&self) -> Option<FramePacket> {
        self.stream.tx.borrow().clone()
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }
}
