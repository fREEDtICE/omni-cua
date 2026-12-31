//! Single-active display hot-switching and event-driven `os_open` auto-follow helpers.
//!
//! Keeps single-display steady state at strictly zero extra overhead while allowing seamless
//! in-place switching to secondary monitors without breaking L2 Prefix KV Cache immutability.

use crate::device_node::{DeviceNodeError, FrameReceiver};
use crate::frame_wait::{
    FrameWaitOutcome, SettleWindows, frame_has_visual_change, snapshot_latest_frame_seq,
    wait_cancelled, wait_for_l1_changed_frame, wait_for_post_action_frame,
};
use crate::session_memory::WorkingMemory;
use crate::stagnation::StagnationGuard;
use crate::steer::{ActiveSteerGuard, wait_urgent_steer};
use crate::task_context::{PixelInterrupt, TaskContext, emit_frame_delta};
use omni_cua_protocol::AtomErrorCode;
use serde_json::json;
use std::time::{Duration, Instant};

const DEFAULT_POST_ACTION_SETTLE_MS: u64 = 350;
const DEFAULT_POST_ACTION_COALESCE_MS: u64 = 120;
const OS_OPEN_POST_ACTION_SETTLE_MS: u64 = 1500;
const OS_OPEN_POST_ACTION_COALESCE_MS: u64 = 180;
const AUTO_FOLLOW_RETRY_DELAY: Duration = Duration::from_millis(350);
const AUTO_FOLLOW_KEYFRAME_SETTLE: Duration = Duration::from_millis(1200);
const AUTO_FOLLOW_SMALL_DELTA_RATIO: f32 = 0.05;

pub(crate) enum FrameLoopOutcome {
    Continue,
    UrgentSteer,
    Terminated,
}

/// Waits for the first non-stationary L1 frame at the start of a task and emits it into
/// `WorkingMemory` + SSE stream, interrupting immediately on urgent steers.
pub(crate) async fn await_initial_changed_frame(
    frame_rx: &mut FrameReceiver,
    memory: &mut WorkingMemory,
    steer: &mut ActiveSteerGuard,
    ctx: &mut TaskContext<'_>,
) -> FrameLoopOutcome {
    let (urgent_rx, steer_hub) = steer.split_mut();
    let mut probe_seq = ctx.last_frame_seq;
    let outcome = tokio::select! {
        biased;
        res = wait_for_l1_changed_frame(
            ctx.device,
            frame_rx,
            &mut probe_seq,
            ctx.req.stream_config.diff_threshold,
            ctx.cancel_rx,
            ctx.sdk_cancel_rx,
            ctx.deadline,
        ) => Some(res),
        _ = wait_urgent_steer(urgent_rx, steer_hub) => None,
    };
    let Some(outcome) = outcome else {
        return FrameLoopOutcome::UrgentSteer;
    };
    ctx.last_frame_seq = probe_seq;
    match outcome {
        FrameWaitOutcome::Ready(frame) => {
            if emit_frame_delta(ctx, memory, &frame).await {
                FrameLoopOutcome::Continue
            } else {
                FrameLoopOutcome::Terminated
            }
        }
        FrameWaitOutcome::Cancelled => {
            ctx.cancel_and_emit().await;
            FrameLoopOutcome::Terminated
        }
        FrameWaitOutcome::TimedOut => {
            ctx.fail_and_emit(
                AtomErrorCode::InternalError,
                "timed out waiting for non-stationary frame",
            )
            .await;
            FrameLoopOutcome::Terminated
        }
        FrameWaitOutcome::Disconnected => {
            ctx.video_disconnected().await;
            FrameLoopOutcome::Terminated
        }
    }
}

pub(crate) struct PostTurnPolicy<'a> {
    pub(crate) has_os_open: bool,
    pub(crate) opened_app_id: Option<Option<&'a str>>,
    pub(crate) auto_follow_display: bool,
}

/// Waits for post-action UI settling after mutating ops, automatically hot-switching displays
/// when `auto_follow_display` is enabled and an `os_open` app landed on a secondary display.
pub(crate) async fn observe_post_turn_delta(
    frame_rx: &mut FrameReceiver,
    memory: &mut WorkingMemory,
    stagnation: &mut StagnationGuard,
    steer: &mut ActiveSteerGuard,
    ctx: &mut TaskContext<'_>,
    policy: PostTurnPolicy<'_>,
) -> FrameLoopOutcome {
    let (settle_ms_cfg, coalesce_ms_cfg) = if policy.has_os_open {
        (
            OS_OPEN_POST_ACTION_SETTLE_MS,
            OS_OPEN_POST_ACTION_COALESCE_MS,
        )
    } else {
        (
            DEFAULT_POST_ACTION_SETTLE_MS,
            DEFAULT_POST_ACTION_COALESCE_MS,
        )
    };
    let settle_start = Instant::now();
    let ack_seq = ctx.last_frame_seq;
    let (urgent_rx, steer_hub) = steer.split_mut();
    let mut probe_seq = ctx.last_frame_seq;
    let maybe_frame = tokio::select! {
        biased;
        res = wait_for_post_action_frame(
            frame_rx,
            &mut probe_seq,
            ctx.req.stream_config.diff_threshold,
            SettleWindows {
                settle: Duration::from_millis(settle_ms_cfg),
                coalesce: Duration::from_millis(coalesce_ms_cfg),
            },
            ctx.cancel_rx,
            ctx.sdk_cancel_rx,
            ctx.deadline,
        ) => Some(res),
        _ = wait_urgent_steer(urgent_rx, steer_hub) => None,
    };
    let Some(maybe_frame) = maybe_frame else {
        return FrameLoopOutcome::UrgentSteer;
    };
    ctx.last_frame_seq = probe_seq;
    let settle_ms = u64::try_from(settle_start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let settled = matches!(maybe_frame, FrameWaitOutcome::Ready(_));
    match maybe_frame {
        FrameWaitOutcome::Cancelled => {
            ctx.trace_settle(settle_ms, "cancelled", None);
            ctx.cancel_and_emit().await;
            return FrameLoopOutcome::Terminated;
        }
        FrameWaitOutcome::Disconnected => {
            ctx.trace_settle(settle_ms, "disconnected", None);
            ctx.video_disconnected().await;
            return FrameLoopOutcome::Terminated;
        }
        _ => {}
    }
    let fresh = probe_seq > ack_seq;
    let small = frame_rx
        .borrow()
        .as_ref()
        .is_some_and(|f| f.changed_ratio < AUTO_FOLLOW_SMALL_DELTA_RATIO);
    if policy.auto_follow_display
        && let Some(app_hint) = policy.opened_app_id
        && (!fresh || small)
    {
        match maybe_auto_follow_display(frame_rx, memory, stagnation, ctx, app_hint, settled).await
        {
            AutoFollowOutcome::SwitchedContinue => return FrameLoopOutcome::Continue,
            AutoFollowOutcome::Terminated => return FrameLoopOutcome::Terminated,
            AutoFollowOutcome::NoSwitch => {}
        }
    }
    let Some(frame) = frame_rx.borrow_and_update().clone() else {
        ctx.fail_and_emit(
            AtomErrorCode::DeviceDisconnected,
            "no video frame available",
        )
        .await;
        return FrameLoopOutcome::Terminated;
    };
    let status = if frame.frame_seq <= ack_seq {
        "latest_available"
    } else if settled && frame.frame_seq == probe_seq {
        "settled"
    } else {
        "settle_timeout"
    };
    ctx.last_frame_seq = frame.frame_seq;
    ctx.trace_settle(settle_ms, status, Some(frame.changed_ratio));
    let delivered = ctx.completion.presented_seq() == Some(frame.frame_seq);
    // The latest-only slot may have coalesced an entire animation while the
    // model was streaming. Describe the delivered result, not unseen motion.
    let image = if delivered {
        None
    } else {
        let lookup = ctx.device.latest_frame_image(frame.frame_seq);
        let Some(image) = ctx.while_connected(lookup, "frame lookup").await else {
            return FrameLoopOutcome::Terminated;
        };
        image
    };
    let repeated = delivered
        || match &image {
            Some(img) => match ctx.repeated_pixels(steer, memory, &frame, img).await {
                Ok(same) => same,
                Err(PixelInterrupt::UrgentSteer) => return FrameLoopOutcome::UrgentSteer,
                Err(PixelInterrupt::Terminated) => return FrameLoopOutcome::Terminated,
            },
            None => !frame_has_visual_change(&frame, ctx.req.stream_config.diff_threshold),
        };
    ctx.completion.observation_status = Some(status);
    let note = match status {
        "latest_available" => {
            "No newer sample after acknowledgement. This image may predate the action."
        }
        "settle_timeout" => "The screen may still be moving.",
        _ => "The quiet window elapsed.",
    };
    let mut observation = format!(
        "post_action_observation: {status}, frame_seq={}. {note}",
        frame.frame_seq
    );
    if stagnation.observe_step(repeated) {
        observation.push_str(" Several actions without new screen evidence. Review progress and consider a different strategy or report stagnation.");
    }
    if delivered {
        memory.append_turn("user", observation);
    } else if !crate::task_context::emit_frame_with_image(
        ctx,
        memory,
        &frame,
        image,
        Some(observation),
    )
    .await
    {
        return FrameLoopOutcome::Terminated;
    }
    FrameLoopOutcome::Continue
}

pub(crate) enum AutoFollowOutcome {
    /// Target app is on the active display (or undetectable); keep normal settle result.
    NoSwitch,
    /// Switched to another display, appended tail `display_switched`, and emitted its new frame.
    SwitchedContinue,
    /// Task terminated (cancelled, timed out, or disconnected) while locating/switching display.
    Terminated,
}

/// Checks whether a newly opened app landed on a different display; if so, hot-switches the
/// single active capture stream & `CoordMapper` in place, appends a tail-only `display_switched`
/// message (preserving L2 Prefix KV Cache immutability), and delivers the new display's keyframe.
pub(crate) async fn maybe_auto_follow_display(
    frame_rx: &mut FrameReceiver,
    memory: &mut WorkingMemory,
    stagnation: &mut StagnationGuard,
    ctx: &mut TaskContext<'_>,
    opened_app_id: Option<&str>,
    allow_retry_delay: bool,
) -> AutoFollowOutcome {
    let device = ctx.device;
    // Keep the retry timer and both lookups inside a single disconnect guard.
    let locate = async {
        let first = device.locate_app_display(opened_app_id).await;
        if !allow_retry_delay
            || matches!(
                first,
                Ok(Some(_)) | Err(DeviceNodeError::Disconnected { .. })
            )
        {
            return first;
        }
        tokio::time::sleep(AUTO_FOLLOW_RETRY_DELAY).await;
        device.locate_app_display(opened_app_id).await
    };
    let target_id = match ctx.while_connected(locate, "display location lookup").await {
        Some(Ok(Some(id))) => id,
        Some(Err(DeviceNodeError::Disconnected { code, message })) => {
            ctx.fail_and_emit(code, message).await;
            return AutoFollowOutcome::Terminated;
        }
        None => return AutoFollowOutcome::Terminated,
        _ => return AutoFollowOutcome::NoSwitch,
    };
    if ctx.active_display_id.as_deref() == Some(target_id.as_str()) {
        return AutoFollowOutcome::NoSwitch;
    }

    snapshot_latest_frame_seq(frame_rx, &mut ctx.last_frame_seq);
    let switch_start = Instant::now();
    let switch = device.select_display(&target_id);
    let Some(switch_res) = ctx
        .while_connected(switch, "auto-follow display switch")
        .await
    else {
        return AutoFollowOutcome::Terminated;
    };

    let new_display = match switch_res {
        Ok(d) if d.id.as_ref().is_some_and(|id| id != &target_id) => {
            ctx.fail_and_emit(
                AtomErrorCode::InternalError,
                "display switch acknowledged a different display",
            )
            .await;
            return AutoFollowOutcome::Terminated;
        }
        Ok(d) => d,
        Err(DeviceNodeError::Disconnected { code, message }) => {
            ctx.fail_and_emit(code, message).await;
            return AutoFollowOutcome::Terminated;
        }
        Err(_) => return AutoFollowOutcome::NoSwitch,
    };

    let switch_ms = u64::try_from(switch_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.active_display_id = new_display.id.clone().or(Some(target_id));
    let payload = serde_json::to_string(&new_display).unwrap_or_else(|_| "{}".to_string());
    memory.append_turn("user", format!("display_switched: {payload}"));
    memory.push_ledger_note(format!(
        "display_switched: {}",
        new_display.id.as_deref().unwrap_or("unknown")
    ));
    ctx.trace(
        "display_switched",
        json!({
            "display_id": new_display.id,
            "is_primary": new_display.is_primary,
            "origin": new_display.origin,
            "logical_size": new_display.logical_size,
            "switch_ms": switch_ms,
        }),
    );

    let frame_outcome = wait_for_switch_keyframe(
        frame_rx,
        &mut ctx.last_frame_seq,
        AUTO_FOLLOW_KEYFRAME_SETTLE,
        ctx.cancel_rx,
        ctx.sdk_cancel_rx,
        ctx.deadline,
    )
    .await;

    match frame_outcome {
        FrameWaitOutcome::Ready(frame) => {
            stagnation.reset();
            ctx.completion.observation_status = Some("display_switched");
            if emit_frame_delta(ctx, memory, &frame).await {
                AutoFollowOutcome::SwitchedContinue
            } else {
                AutoFollowOutcome::Terminated
            }
        }
        FrameWaitOutcome::Cancelled => {
            ctx.cancel_and_emit().await;
            AutoFollowOutcome::Terminated
        }
        FrameWaitOutcome::Disconnected => {
            ctx.fail_and_emit(
                AtomErrorCode::DeviceDisconnected,
                "device video frame stream closed after display switch",
            )
            .await;
            AutoFollowOutcome::Terminated
        }
        FrameWaitOutcome::TimedOut => {
            ctx.fail_and_emit(
                AtomErrorCode::InternalError,
                "timed out waiting for a keyframe after display switch",
            )
            .await;
            AutoFollowOutcome::Terminated
        }
    }
}

async fn wait_for_switch_keyframe(
    frame_rx: &mut FrameReceiver,
    last_seq: &mut u64,
    settle: Duration,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    sdk_cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    task_deadline: tokio::time::Instant,
) -> FrameWaitOutcome {
    let deadline = (tokio::time::Instant::now() + settle).min(task_deadline);
    loop {
        if let Some(frame) = frame_rx.borrow_and_update().clone()
            && frame.frame_seq > *last_seq
        {
            *last_seq = frame.frame_seq;
            if frame.is_keyframe {
                return FrameWaitOutcome::Ready(frame);
            }
        }
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(deadline) => return match frame_rx.has_changed() {
                Err(_) => FrameWaitOutcome::Disconnected,
                Ok(_) => FrameWaitOutcome::TimedOut,
            },
            res = frame_rx.changed() => {
                if res.is_err() {
                    return FrameWaitOutcome::Disconnected;
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) struct MacosLocalDisplayController {
    scanner: std::sync::Arc<omni_cua_action::MacosSystemScanner>,
    driver: std::sync::Arc<omni_cua_action::MacosActionDriver>,
    capture: std::sync::Mutex<Option<std::sync::Arc<omni_cua_capture::MacosScreenCapture>>>,
    switch_lock: tokio::sync::Mutex<()>,
    closed: std::sync::atomic::AtomicBool,
}

#[cfg(target_os = "macos")]
impl MacosLocalDisplayController {
    pub(crate) fn new(
        scanner: std::sync::Arc<omni_cua_action::MacosSystemScanner>,
        driver: std::sync::Arc<omni_cua_action::MacosActionDriver>,
        capture: omni_cua_capture::MacosScreenCapture,
    ) -> Self {
        Self {
            scanner,
            driver,
            capture: std::sync::Mutex::new(Some(std::sync::Arc::new(capture))),
            switch_lock: tokio::sync::Mutex::new(()),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[cfg(target_os = "macos")]
#[async_trait::async_trait]
impl crate::device_node::LocalDisplayController for MacosLocalDisplayController {
    fn list_displays(&self) -> Result<Vec<omni_cua_protocol::DisplayInfo>, DeviceNodeError> {
        self.scanner
            .list_displays()
            .map_err(|err| DeviceNodeError::ScanFailed(err.to_string()))
    }

    fn active_display(&self) -> omni_cua_protocol::DisplayInfo {
        self.driver.active_display()
    }

    async fn switch_display(
        &self,
        display_id: &str,
    ) -> Result<omni_cua_protocol::DisplayInfo, DeviceNodeError> {
        let _switch_guard = self.switch_lock.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "macOS capture stream is already shut down".to_string(),
            });
        }
        let displays = self.list_displays()?;
        let target = displays
            .into_iter()
            .find(|d| d.id.as_deref() == Some(display_id))
            .ok_or_else(|| {
                DeviceNodeError::ActionFailed(omni_cua_action::ActionExecError::Driver {
                    code: AtomErrorCode::InvalidCoordinate,
                    message: format!("display '{display_id}' not found among active displays"),
                })
            })?;
        let numeric_id = display_id.parse::<u32>().map_err(|_| {
            DeviceNodeError::ActionFailed(omni_cua_action::ActionExecError::Driver {
                code: AtomErrorCode::InvalidCoordinate,
                message: format!("invalid macOS display_id '{display_id}'"),
            })
        })?;
        let capture = {
            let guard = match self.capture.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.clone()
        }
        .ok_or_else(|| DeviceNodeError::Disconnected {
            code: AtomErrorCode::DeviceDisconnected,
            message: "macOS capture stream is already shut down".to_string(),
        })?;

        tokio::task::spawn_blocking(move || capture.switch_display(numeric_id))
            .await
            .map_err(|err| DeviceNodeError::Disconnected {
                code: AtomErrorCode::InternalError,
                message: format!("display switch task failed: {err}"),
            })?
            .map_err(|err| DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: err.to_string(),
            })?;

        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "macOS capture stream shut down during display switch".to_string(),
            });
        }
        self.driver.set_display(target.clone()).map_err(|err| {
            DeviceNodeError::ActionFailed(omni_cua_action::ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: err.to_string(),
            })
        })?;
        Ok(target)
    }

    async fn configure_stream(
        &self,
        cfg: &omni_cua_protocol::StreamConfig,
    ) -> Result<(), DeviceNodeError> {
        let _switch_guard = self.switch_lock.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "macOS capture stream is already shut down".to_string(),
            });
        }
        let capture = {
            let guard = match self.capture.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.clone()
        }
        .ok_or_else(|| DeviceNodeError::Disconnected {
            code: AtomErrorCode::DeviceDisconnected,
            message: "macOS capture stream is already shut down".to_string(),
        })?;
        let cfg_cloned = cfg.clone();

        tokio::task::spawn_blocking(move || capture.update_config(cfg_cloned))
            .await
            .map_err(|err| DeviceNodeError::Disconnected {
                code: AtomErrorCode::InternalError,
                message: format!("stream config update task failed: {err}"),
            })?
            .map_err(|err| {
                let code = match err {
                    omni_cua_capture::CaptureError::Disconnected(_) => {
                        AtomErrorCode::DeviceDisconnected
                    }
                    omni_cua_capture::CaptureError::PermissionDenied(_) => {
                        AtomErrorCode::PermissionDenied
                    }
                    _ => AtomErrorCode::InternalError,
                };
                DeviceNodeError::Disconnected {
                    code,
                    message: err.to_string(),
                }
            })?;

        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "macOS capture stream shut down during stream config update".to_string(),
            });
        }
        Ok(())
    }

    async fn locate_app_display(
        &self,
        app_id: Option<&str>,
    ) -> Result<Option<String>, DeviceNodeError> {
        let maybe_display = self
            .scanner
            .locate_app_display(app_id)
            .await
            .map_err(|err| DeviceNodeError::ScanFailed(err.to_string()))?;
        Ok(maybe_display.and_then(|d| d.id))
    }

    async fn shutdown(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        let cap = {
            let mut guard = match self.capture.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        if let Some(cap) = cap {
            let _ = tokio::task::spawn_blocking(move || {
                cap.stop_in_place();
                drop(cap);
            })
            .await;
        }
    }
}
