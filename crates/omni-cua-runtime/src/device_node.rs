use async_trait::async_trait;
use omni_cua_action::{ActionDriver, ActionExecError, BatchRunner, SystemScanner};
use omni_cua_capture::{
    EncodedFrameImage, FramePerfMetrics, LatestFrameImageReader, LatestFrameSlot,
};
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, AtomReceipt, FramePacket, ScanRequest, ScanResult, StreamConfig,
};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::sync::watch;

/// Receiver handle for subscribing to the latest incremental frame packets.
pub type FrameReceiver = watch::Receiver<Option<FramePacket>>;

/// Unified error across both `LocalDeviceNode` and `RemoteDeviceNode`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DeviceNodeError {
    #[error("device scan failed: {0}")]
    ScanFailed(String),
    #[error("atom execution failed: {0}")]
    ActionFailed(#[from] ActionExecError),
    #[error("device disconnected ({code:?}): {message}")]
    Disconnected {
        code: AtomErrorCode,
        message: String,
    },
}

/// Unique narrow boundary decoupling `DeviceRuntime` from `SessionBrain`
/// (`docs/01-architecture-design.md` §2.2).
///
/// Both in-process (`LocalDeviceNode`) and remote WS/gRPC (`RemoteDeviceNode`)
/// implement this exact trait so deployment splits require zero caller changes.
#[async_trait]
pub trait DeviceNode: Send + Sync {
    async fn subscribe_frames(&self, cfg: StreamConfig) -> Result<FrameReceiver, DeviceNodeError>;

    /// Returns the encoded frame image paired with `frame_seq` (if captured), keeping K2
    /// `FramePacket` metadata and SSE `FrameDelta` payloads lightweight.
    async fn latest_frame_image(&self, _frame_seq: u64) -> Option<EncodedFrameImage> {
        None
    }

    /// Returns capture pipeline micro-timings paired with `frame_seq`, if available.
    async fn latest_frame_perf(&self, _frame_seq: u64) -> Option<FramePerfMetrics> {
        None
    }

    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError>;

    async fn execute_atoms(&self, batch: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError>;

    async fn emergency_stop(&self) -> Result<(), DeviceNodeError>;

    /// Idempotent session teardown: stops resident capture streams off the async runtime thread
    /// before releasing the session so concurrent `Arc` holders never trigger blocking drops on
    /// Tokio worker threads.
    async fn shutdown(&self) {
        let _ = self.emergency_stop().await;
    }
}

/// Default in-process zero-copy `DeviceNode` binding `LatestFrameSlot`, `SystemScanner`,
/// and `BatchRunner`.
pub struct LocalDeviceNode<S, D> {
    frame_rx: FrameReceiver,
    image_reader: LatestFrameImageReader,
    scanner: Arc<S>,
    runner: BatchRunner<D>,
    capture_guard: Mutex<Option<Box<dyn Send + Sync>>>,
}

impl<S: std::fmt::Debug, D: std::fmt::Debug> std::fmt::Debug for LocalDeviceNode<S, D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalDeviceNode")
            .field("scanner", &self.scanner)
            .field("runner", &self.runner)
            .finish()
    }
}

impl<S: SystemScanner, D: ActionDriver + 'static> LocalDeviceNode<S, D> {
    pub fn new(scanner: Arc<S>, driver: Arc<D>) -> (Self, LatestFrameSlot) {
        let (slot, rx) = LatestFrameSlot::new();
        let image_reader = slot.image_reader();
        (
            Self {
                frame_rx: rx,
                image_reader,
                scanner,
                runner: BatchRunner::new(driver),
                capture_guard: Mutex::new(None),
            },
            slot,
        )
    }

    /// Attaches an opaque resident capture handle (such as `MacosScreenCapture`) whose teardown
    /// is bound to this node's lifetime.
    pub fn attach_capture_guard(&self, guard: Box<dyn Send + Sync>) {
        let mut slot = match self.capture_guard.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *slot = Some(guard);
    }

    pub async fn is_action_state_clean(&self) -> bool {
        self.runner.is_state_clean().await
    }
}

#[async_trait]
impl<S: SystemScanner, D: ActionDriver + 'static> DeviceNode for LocalDeviceNode<S, D> {
    async fn subscribe_frames(&self, _cfg: StreamConfig) -> Result<FrameReceiver, DeviceNodeError> {
        Ok(self.frame_rx.clone())
    }

    async fn latest_frame_image(&self, frame_seq: u64) -> Option<EncodedFrameImage> {
        self.image_reader.image_for_seq(frame_seq)
    }

    async fn latest_frame_perf(&self, frame_seq: u64) -> Option<FramePerfMetrics> {
        self.image_reader.perf_for_seq(frame_seq)
    }

    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        self.scanner
            .scan(&req)
            .await
            .map_err(|e| DeviceNodeError::ScanFailed(e.to_string()))
    }

    async fn execute_atoms(&self, batch: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        self.runner
            .execute_batch(&batch)
            .await
            .map_err(DeviceNodeError::from)
    }

    async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
        self.runner.emergency_stop().await;
        Ok(())
    }

    async fn shutdown(&self) {
        self.runner.emergency_stop().await;
        let guard = {
            let mut slot = match self.capture_guard.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            slot.take()
        };
        if let Some(guard) = guard {
            let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
        }
    }
}
