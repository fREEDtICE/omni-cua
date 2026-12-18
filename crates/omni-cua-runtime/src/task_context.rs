use crate::device_node::{DeviceNode, DeviceNodeError, FrameReceiver};
use crate::prefix_cache::AppendOnlySession;
use crate::redact::redact_secrets;
use crate::session_brain::TaskRequest;
use omni_cua_action::ActionExecError;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_model::ModelImage;
use omni_cua_protocol::{AtomErrorCode, FramePacket, SseEvent};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

pub(crate) struct TaskContext<'a> {
    pub(crate) req: &'a TaskRequest,
    pub(crate) device: &'a dyn DeviceNode,
    pub(crate) sse_tx: &'a mpsc::Sender<SseEvent>,
    pub(crate) cancel_rx: &'a mut watch::Receiver<bool>,
    pub(crate) sdk_cancel_rx: &'a mut watch::Receiver<bool>,
    pub(crate) started: Instant,
    pub(crate) deadline: tokio::time::Instant,
    pub(crate) total_steps: u32,
    pub(crate) last_frame_seq: u64,
    pub(crate) last_frame_size: (u32, u32),
    pub(crate) turn_images: HashMap<u64, ModelImage>,
    pub(crate) exact_secrets: Vec<String>,
    pub(crate) terminated: bool,
}

impl<'a> TaskContext<'a> {
    pub(crate) fn new(
        req: &'a TaskRequest,
        device: &'a dyn DeviceNode,
        sse_tx: &'a mpsc::Sender<SseEvent>,
        cancel_rx: &'a mut watch::Receiver<bool>,
        sdk_cancel_rx: &'a mut watch::Receiver<bool>,
        default_edge: u32,
        exact_secrets: Vec<String>,
    ) -> Self {
        let now = Instant::now();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(req.timeout_ms.max(1));
        let edge = default_edge.max(1);
        Self {
            req,
            device,
            sse_tx,
            cancel_rx,
            sdk_cancel_rx,
            started: now,
            deadline,
            total_steps: 0,
            last_frame_seq: 0,
            last_frame_size: (edge, edge),
            turn_images: HashMap::new(),
            exact_secrets,
            terminated: false,
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        *self.cancel_rx.borrow() || *self.sdk_cancel_rx.borrow()
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn redact(&self, raw: &str) -> String {
        let refs: Vec<&str> = self.exact_secrets.iter().map(String::as_str).collect();
        redact_secrets(raw, &refs)
    }

    pub(crate) async fn emit(&mut self, event: SseEvent) -> bool {
        if self.terminated {
            return false;
        }
        if let Some(reason) = omni_fail_point_return!(
            "runtime::session::sse_emit_error",
            "simulated SSE emit channel failure"
        ) {
            self.fail_and_emit(AtomErrorCode::InternalError, reason)
                .await;
            return false;
        }
        if event.is_terminal() {
            let _ = self.device.emergency_stop().await;
            self.terminated = true;
        }
        self.sse_tx.send(event).await.is_ok()
    }

    pub(crate) async fn finish_terminal(&mut self, event: SseEvent) {
        if self.terminated {
            return;
        }
        let _ = self.device.emergency_stop().await;
        self.terminated = true;
        let _ = self.sse_tx.send(event).await;
    }

    pub(crate) async fn fail_and_emit(&mut self, code: AtomErrorCode, reason: impl AsRef<str>) {
        let clean = self.redact(reason.as_ref());
        self.finish_terminal(SseEvent::TaskFailed {
            reason: clean,
            error_code: Some(code),
            total_steps: self.total_steps,
            total_elapsed_ms: self.elapsed_ms(),
        })
        .await;
    }

    pub(crate) async fn cancel_and_emit(&mut self) {
        self.finish_terminal(SseEvent::TaskCancelled {
            reason: "emergency_stop".to_string(),
            total_steps: self.total_steps,
            total_elapsed_ms: self.elapsed_ms(),
        })
        .await;
    }
}

pub(crate) enum FrameWaitOutcome {
    Ready(FramePacket),
    Cancelled,
    TimedOut,
    Disconnected,
}

async fn wait_single_cancel(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

pub(crate) async fn wait_cancelled(
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
) {
    tokio::select! {
        biased;
        _ = wait_single_cancel(cancel_rx) => {}
        _ = wait_single_cancel(sdk_cancel_rx) => {}
    }
}

/// Advances `last_seq` to the latest frame already sitting in `frame_rx` so stale frames
/// published during model inference are never mistaken for post-action visual changes.
pub(crate) fn snapshot_latest_frame_seq(frame_rx: &mut FrameReceiver, last_seq: &mut u64) {
    if let Some(frame) = frame_rx.borrow_and_update().as_ref()
        && frame.frame_seq > *last_seq
    {
        *last_seq = frame.frame_seq;
    }
}

pub(crate) async fn wait_for_l1_changed_frame(
    frame_rx: &mut FrameReceiver,
    last_seq: &mut u64,
    diff_threshold: f32,
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> FrameWaitOutcome {
    loop {
        if let Some(frame) = frame_rx.borrow_and_update().clone()
            && frame.frame_seq > *last_seq
        {
            *last_seq = frame.frame_seq;
            if frame.is_keyframe || frame.changed_ratio > diff_threshold {
                return FrameWaitOutcome::Ready(frame);
            }
        }
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(deadline) => return FrameWaitOutcome::TimedOut,
            res = frame_rx.changed() => {
                if res.is_err() {
                    return FrameWaitOutcome::Disconnected;
                }
            }
        }
    }
}

pub(crate) async fn wait_for_post_action_frame(
    frame_rx: &mut FrameReceiver,
    last_seq: &mut u64,
    diff_threshold: f32,
    settle_window: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
    task_deadline: tokio::time::Instant,
) -> FrameWaitOutcome {
    let settle_deadline = (tokio::time::Instant::now() + settle_window).min(task_deadline);
    loop {
        if let Some(frame) = frame_rx.borrow_and_update().clone()
            && frame.frame_seq > *last_seq
        {
            *last_seq = frame.frame_seq;
            if frame.is_keyframe || frame.changed_ratio > diff_threshold {
                return FrameWaitOutcome::Ready(frame);
            }
        }
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(settle_deadline) => return FrameWaitOutcome::TimedOut,
            res = frame_rx.changed() => {
                if res.is_err() {
                    return FrameWaitOutcome::Disconnected;
                }
            }
        }
    }
}

pub(crate) async fn emit_frame_delta(
    ctx: &mut TaskContext<'_>,
    session: &mut AppendOnlySession,
    frame: &FramePacket,
) -> bool {
    let serialized = serde_json::to_string(frame).unwrap_or_default();
    let entry_seq = session.append_turn("user", format!("frame_delta: {serialized}"));
    if let Some(img) = ctx.device.latest_frame_image(frame.frame_seq).await {
        ctx.turn_images.insert(
            entry_seq,
            ModelImage {
                mime_type: img.mime_type.to_string(),
                bytes: img.bytes,
            },
        );
    }
    ctx.emit(SseEvent::FrameDelta {
        frame_seq: frame.frame_seq,
        ts_ms: frame.ts_ms,
        is_keyframe: frame.is_keyframe,
        changed_ratio: frame.changed_ratio,
        dirty_rects: frame.dirty_rects.clone(),
    })
    .await
}

pub(crate) fn map_device_error(err: &DeviceNodeError) -> (AtomErrorCode, String) {
    match err {
        DeviceNodeError::Disconnected { code, message } => (*code, message.clone()),
        DeviceNodeError::ActionFailed(ActionExecError::Driver { code, message }) => {
            (*code, message.clone())
        }
        DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped) => {
            (AtomErrorCode::Cancelled, "emergency_stop".to_string())
        }
        DeviceNodeError::ScanFailed(msg) => (AtomErrorCode::InternalError, msg.clone()),
    }
}

pub(crate) fn resolve_exact_secrets(api_key_env: Option<&str>) -> Vec<String> {
    api_key_env
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .and_then(|name| std::env::var(name).ok())
        .filter(|val| !val.trim().is_empty())
        .into_iter()
        .collect()
}
