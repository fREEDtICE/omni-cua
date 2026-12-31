use crate::frame_wait::wait_disconnected;
use async_trait::async_trait;
use omni_cua_action::{ActionDriver, ActionExecError, BatchRunner, SystemScanner};
use omni_cua_capture::{
    EncodedFrameImage, FramePerfMetrics, LatestFrameImageReader, LatestFrameSlot,
};
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, AtomReceipt, DisplayInfo, FramePacket, ScanRequest, ScanResult,
    StreamConfig,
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

pub(crate) fn validate_frame_thresholds(cfg: &StreamConfig) -> Result<(), DeviceNodeError> {
    if !(0.0..=1.0).contains(&cfg.diff_threshold)
        || !(0.0..=1.0).contains(&cfg.keyframe_ratio_threshold)
    {
        return Err(DeviceNodeError::Disconnected {
            code: AtomErrorCode::InternalError,
            message: "frame change and keyframe thresholds must be finite ratios in [0, 1]".into(),
        });
    }
    Ok(())
}

/// Unique narrow boundary decoupling `DeviceRuntime` from `SessionBrain`
/// (`docs/01-architecture-design.md` §2.2).
///
/// Both in-process (`LocalDeviceNode`) and remote WS/gRPC (`RemoteDeviceNode`)
/// implement this exact trait so deployment splits require zero caller changes.
#[async_trait]
pub trait DeviceNode: Send + Sync {
    fn device_identity(&self) -> &str {
        "local-desktop"
    }
    /// Use the same opaque device key for arbitration and the operation
    /// journal. Never expose a platform's raw device identifier on the wire.
    fn device_key(&self) -> String {
        if self.device_identity().is_empty() {
            return String::new();
        }
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(self.device_identity().as_bytes()))
    }
    fn physical_input_available(&self) -> bool {
        false
    }
    fn semantics(&self) -> Option<&dyn crate::runtime::SemanticDevice> {
        None
    }
    /// A trusted backend may bind a business effect to a stable protected target.
    fn business_object(&self, _atoms: &[AtomOp]) -> Option<crate::runtime::BusinessObject> {
        None
    }
    fn business_fact(&self, _operation: &str, _frame: u64) -> Option<crate::runtime::EvidenceFact> {
        None
    }
    fn subscribe_input(&self, _handler: crate::runtime::InputHandler) -> bool {
        false
    }
    fn idle_detection(&self) -> bool {
        false
    }
    /// A separate device service must confirm each generation before use.
    /// Local sessions already share the Runtime's physical-device gate.
    async fn grant_managed(&self, _goal: &str, _generation: &str) -> Result<bool, DeviceNodeError> {
        Ok(true)
    }
    async fn release_managed(&self, _goal: &str) -> Result<(), DeviceNodeError> {
        Ok(())
    }

    async fn execute_managed(
        &self,
        _generation: &str,
        _operation: &str,
        batch: Vec<AtomOp>,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        self.execute_atoms(batch).await
    }
    async fn revoke_managed(&self, _generation: &str) -> Result<(), DeviceNodeError> {
        self.emergency_stop().await
    }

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

    /// Enumerates all active displays on this device node (primary first).
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError> {
        let scan = self
            .scan(ScanRequest {
                include_installed_apps: false,
                app_query: None,
            })
            .await?;
        Ok(vec![scan.profile.display])
    }

    /// Hot-switches the single active capture stream & coordinate mapper to `display_id`.
    /// Implementations MUST ensure `ActiveState` is clean (zero stuck keys/buttons) before
    /// changing coordinate frames.
    async fn select_display(&self, _display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
        Err(DeviceNodeError::ActionFailed(ActionExecError::Driver {
            code: AtomErrorCode::UnsupportedOnPlatform,
            message: "display switching is not supported on this device node".to_string(),
        }))
    }

    /// Lightweight on-demand lookup returning the display ID currently hosting `app_id`
    /// (or the frontmost app window when `app_id` is `None`), if determinable.
    async fn locate_app_display(
        &self,
        _app_id: Option<&str>,
    ) -> Result<Option<String>, DeviceNodeError> {
        Ok(None)
    }

    /// Release session-local resources on shared semantic backends. The
    /// Runtime has already revoked the session's own grants. Do not issue a
    /// global emergency stop on behalf of one closing application.
    async fn close_managed_session(&self) {}

    /// Idempotent session teardown: stops resident capture streams off the async runtime thread
    /// before releasing the session so concurrent `Arc` holders never trigger blocking drops on
    /// Tokio worker threads.
    async fn shutdown(&self) {
        let _ = self.emergency_stop().await;
    }
}

/// Pluggable local single-active display controller attached to [`LocalDeviceNode`].
#[async_trait]
pub trait LocalDisplayController: Send + Sync {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError>;
    fn active_display(&self) -> DisplayInfo;
    async fn switch_display(&self, display_id: &str) -> Result<DisplayInfo, DeviceNodeError>;
    async fn configure_stream(&self, _cfg: &StreamConfig) -> Result<(), DeviceNodeError> {
        Ok(())
    }
    async fn locate_app_display(
        &self,
        app_id: Option<&str>,
    ) -> Result<Option<String>, DeviceNodeError>;
    async fn shutdown(&self);
}

/// Default in-process zero-copy `DeviceNode` binding `LatestFrameSlot`, `SystemScanner`,
/// and `BatchRunner`.
pub struct LocalDeviceNode<S, D> {
    pub(crate) identity: String,
    frame_rx: FrameReceiver,
    subscription: Arc<omni_cua_capture::latest_frame::FrameSubscription>,
    image_reader: LatestFrameImageReader,
    scanner: Arc<S>,
    runner: BatchRunner<D>,
    capture_guard: Mutex<Option<Box<dyn Send + Sync>>>,
    display_controller: Mutex<Option<Arc<dyn LocalDisplayController>>>,
    display_rw: tokio::sync::RwLock<()>,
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
                identity: "local-desktop".into(),
                frame_rx: rx,
                subscription: slot.subscription(),
                image_reader,
                scanner,
                runner: BatchRunner::new(driver),
                capture_guard: Mutex::new(None),
                display_controller: Mutex::new(None),
                display_rw: tokio::sync::RwLock::new(()),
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

    /// Attaches a single-active display controller enabling in-place hot-switching, active-display
    /// profile synchronization, and on-demand window-to-display lookup.
    pub fn attach_display_controller(&self, controller: Arc<dyn LocalDisplayController>) {
        let mut slot = match self.display_controller.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *slot = Some(controller);
    }

    fn current_display_controller(&self) -> Option<Arc<dyn LocalDisplayController>> {
        let slot = match self.display_controller.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.clone()
    }

    pub async fn is_action_state_clean(&self) -> bool {
        self.runner.is_state_clean().await
    }
}

#[async_trait]
impl<S: SystemScanner, D: ActionDriver + 'static> DeviceNode for LocalDeviceNode<S, D> {
    fn device_identity(&self) -> &str {
        &self.identity
    }
    fn physical_input_available(&self) -> bool {
        !self.identity.is_empty()
    }
    async fn subscribe_frames(&self, cfg: StreamConfig) -> Result<FrameReceiver, DeviceNodeError> {
        validate_frame_thresholds(&cfg)?;
        if let Some(controller) = self.current_display_controller() {
            controller.configure_stream(&cfg).await?;
        }
        Ok(self.subscription.subscribe(cfg, &self.frame_rx).await)
    }

    async fn latest_frame_image(&self, frame_seq: u64) -> Option<EncodedFrameImage> {
        self.image_reader.image_for_seq(frame_seq)
    }

    async fn latest_frame_perf(&self, frame_seq: u64) -> Option<FramePerfMetrics> {
        self.image_reader.perf_for_seq(frame_seq)
    }

    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        let mut result = self
            .scanner
            .scan(&req)
            .await
            .map_err(|e| DeviceNodeError::ScanFailed(e.to_string()))?;
        if let Some(controller) = self.current_display_controller() {
            result.profile.display = controller.active_display();
        }
        Ok(result)
    }

    async fn execute_atoms(&self, batch: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        let _read = self.display_rw.read().await;
        crate::session_brain::direct::before_device(&batch)?;
        let subscribed = self.subscription.has_subscribed();
        let result = self
            .runner
            .execute_until(&batch, || async {
                if crate::session_brain::direct::cancelled() {
                    return;
                }
                if subscribed {
                    wait_disconnected(&self.frame_rx).await;
                } else {
                    std::future::pending::<()>().await;
                }
            })
            .await;
        // A synchronous final atom can itself coincide with loss of capture.
        if subscribed && self.frame_rx.has_changed().is_err() {
            self.runner.emergency_stop().await;
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "video stream disconnected during atom execution".into(),
            });
        }
        let receipts = result?;
        if batch
            .iter()
            .any(|op| !crate::task_context::is_read_only_atom(op))
        {
            self.subscription.request_observation();
        }
        Ok(receipts)
    }

    async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
        self.runner.emergency_stop().await;
        if !self.runner.is_state_clean().await {
            return Err(DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: "emergency_stop could not confirm release of all inputs".into(),
            }));
        }
        Ok(())
    }

    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError> {
        if let Some(controller) = self.current_display_controller() {
            return controller.list_displays();
        }
        let scan = self
            .scan(ScanRequest {
                include_installed_apps: false,
                app_query: None,
            })
            .await?;
        Ok(vec![scan.profile.display])
    }

    async fn select_display(&self, display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
        let trimmed = display_id.trim();
        if trimmed.is_empty() {
            return Err(DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: AtomErrorCode::InvalidCoordinate,
                message: "display_id must not be empty".to_string(),
            }));
        }
        let Some(controller) = self.current_display_controller() else {
            return Err(DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: "display switching is not supported on this device node".to_string(),
            }));
        };
        let active = controller.active_display();
        if active.id.as_deref() == Some(trimmed) {
            return Ok(active);
        }
        // Abort any in-flight `execute_atoms` first, then acquire the exclusive display write lock
        // and re-verify zero held keys/buttons before mutating coordinate frames.
        self.emergency_stop().await?;
        let _write = self.display_rw.write().await;
        self.emergency_stop().await?;
        controller.switch_display(trimmed).await
    }

    async fn locate_app_display(
        &self,
        app_id: Option<&str>,
    ) -> Result<Option<String>, DeviceNodeError> {
        if let Some(controller) = self.current_display_controller() {
            return controller.locate_app_display(app_id).await;
        }
        Ok(None)
    }

    async fn shutdown(&self) {
        if self.emergency_stop().await.is_err() {
            let _ =
                crate::session_brain::direct::CLEANUP_FAILED.try_with(|failed| failed.set(true));
        }
        let controller = {
            let mut slot = match self.display_controller.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            slot.take()
        };
        if let Some(controller) = controller {
            controller.shutdown().await;
        }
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
