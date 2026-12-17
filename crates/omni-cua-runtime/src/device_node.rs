use async_trait::async_trait;
use omni_cua_action::{ActionDriver, ActionExecError, BatchRunner, SystemScanner};
use omni_cua_capture::LatestFrameSlot;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, AtomReceipt, FramePacket, ScanRequest, ScanResult, StreamConfig,
};
use std::sync::Arc;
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

    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError>;

    async fn execute_atoms(&self, batch: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError>;

    async fn emergency_stop(&self) -> Result<(), DeviceNodeError>;
}

/// Default in-process zero-copy `DeviceNode` binding `LatestFrameSlot`, `SystemScanner`,
/// and `BatchRunner`.
#[derive(Debug)]
pub struct LocalDeviceNode<S, D> {
    frame_rx: FrameReceiver,
    scanner: Arc<S>,
    runner: BatchRunner<D>,
}

impl<S: SystemScanner, D: ActionDriver + 'static> LocalDeviceNode<S, D> {
    pub fn new(scanner: Arc<S>, driver: Arc<D>) -> (Self, LatestFrameSlot) {
        let (slot, rx) = LatestFrameSlot::new();
        (
            Self {
                frame_rx: rx,
                scanner,
                runner: BatchRunner::new(driver),
            },
            slot,
        )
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
}
