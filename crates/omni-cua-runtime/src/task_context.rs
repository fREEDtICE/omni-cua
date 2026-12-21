use crate::device_node::{DeviceNode, DeviceNodeError, FrameReceiver};
use crate::perf_trace::PerfTracer;
use crate::session_brain::TaskRequest;
use crate::session_memory::{CompactionReport, SentTurnSnapshot, WorkingMemory};
use crate::steer::{SteerHub, deactivate_steer_hub};
use omni_cua_action::ActionExecError;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_model::{ContextConfig, ModelImage, ModelTurnRequest, redact_secrets};
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, AtomReceipt, FramePacket, ScanRequest, ScanResult, SseEvent,
};
use serde_json::json;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

pub(crate) struct TurnPerfAcc {
    pub(crate) turn: u32,
    pub(crate) started: Instant,
    pub(crate) first_action_ms: Option<u64>,
    pub(crate) action_batches: u32,
    pub(crate) ttft_ms: Option<u64>,
    pub(crate) prompt_tokens: Option<u64>,
    pub(crate) prompt_cache_hit_tokens: Option<u64>,
    pub(crate) completion_tokens: Option<u64>,
    pub(crate) reasoning_tokens: Option<u64>,
    pub(crate) done: bool,
}

impl TurnPerfAcc {
    pub(crate) fn start(turn: u32) -> Self {
        Self {
            turn,
            started: Instant::now(),
            first_action_ms: None,
            action_batches: 0,
            ttft_ms: None,
            prompt_tokens: None,
            prompt_cache_hit_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            done: false,
        }
    }

    pub(crate) fn note_action_batch(&mut self) {
        if self.first_action_ms.is_none() {
            self.first_action_ms =
                Some(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX));
        }
        self.action_batches = self.action_batches.saturating_add(1);
    }

    pub(crate) fn note_usage(
        &mut self,
        prompt_tokens: u64,
        prompt_cache_hit_tokens: u64,
        completion_tokens: u64,
        reasoning_tokens: Option<u64>,
        ttft_ms: u64,
    ) {
        self.prompt_tokens = Some(prompt_tokens);
        self.prompt_cache_hit_tokens = Some(prompt_cache_hit_tokens);
        self.completion_tokens = Some(completion_tokens);
        self.reasoning_tokens = reasoning_tokens;
        self.ttft_ms = Some(ttft_ms);
    }

    pub(crate) fn flush(self, ctx: &TaskContext<'_>) {
        let turn_total_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        ctx.trace(
            "model_turn",
            json!({
                "turn": self.turn,
                "ttft_ms": self.ttft_ms,
                "first_action_ms": self.first_action_ms,
                "turn_total_ms": turn_total_ms,
                "action_batches": self.action_batches,
                "prompt_tokens": self.prompt_tokens,
                "prompt_cache_hit_tokens": self.prompt_cache_hit_tokens,
                "completion_tokens": self.completion_tokens,
                "reasoning_tokens": self.reasoning_tokens,
                "images_in_context": ctx.images_in_context,
                "context_window": ctx.context_config.context_window,
                "max_context_images": ctx.context_config.max_context_images,
                "context_window_exceeded": self
                    .prompt_tokens
                    .zip(ctx.context_config.context_window)
                    .map(|(used, cap)| used > u64::from(cap)),
                "latest_image_bytes": ctx.latest_image_bytes,
                "done": self.done,
            }),
        );
    }
}

pub(crate) struct TaskContext<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) tracer: &'a PerfTracer,
    pub(crate) req: &'a TaskRequest,
    pub(crate) device: &'a dyn DeviceNode,
    pub(crate) steer_hub: &'a Mutex<SteerHub>,
    pub(crate) sse_tx: &'a mpsc::Sender<SseEvent>,
    pub(crate) cancel_rx: &'a mut watch::Receiver<bool>,
    pub(crate) sdk_cancel_rx: &'a mut watch::Receiver<bool>,
    pub(crate) started: Instant,
    pub(crate) deadline: tokio::time::Instant,
    pub(crate) total_steps: u32,
    pub(crate) turn_count: u32,
    pub(crate) last_frame_seq: u64,
    pub(crate) last_frame_size: (u32, u32),
    pub(crate) active_display_id: Option<String>,
    pub(crate) latest_image_bytes: usize,
    pub(crate) images_in_context: usize,
    pub(crate) context_config: ContextConfig,
    pub(crate) request_timeout_ms: u64,
    pub(crate) exact_secrets: Vec<String>,
    pub(crate) terminated: bool,
    pub(crate) terminal_record: Option<(&'static str, String)>,
}

pub(crate) struct TaskContextInit<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) tracer: &'a PerfTracer,
    pub(crate) req: &'a TaskRequest,
    pub(crate) device: &'a dyn DeviceNode,
    pub(crate) steer_hub: &'a Mutex<SteerHub>,
    pub(crate) sse_tx: &'a mpsc::Sender<SseEvent>,
    pub(crate) default_edge: u32,
    pub(crate) context_config: ContextConfig,
    pub(crate) request_timeout_ms: u64,
    pub(crate) exact_secrets: Vec<String>,
}

impl<'a> TaskContext<'a> {
    pub(crate) fn new(
        init: TaskContextInit<'a>,
        cancel_rx: &'a mut watch::Receiver<bool>,
        sdk_cancel_rx: &'a mut watch::Receiver<bool>,
    ) -> Self {
        let now = Instant::now();
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(init.req.timeout_ms.max(1));
        let edge = init.default_edge.max(1);
        Self {
            session_id: init.session_id,
            tracer: init.tracer,
            req: init.req,
            device: init.device,
            steer_hub: init.steer_hub,
            sse_tx: init.sse_tx,
            cancel_rx,
            sdk_cancel_rx,
            started: now,
            deadline,
            total_steps: 0,
            turn_count: 0,
            last_frame_seq: 0,
            last_frame_size: (edge, edge),
            active_display_id: None,
            latest_image_bytes: 0,
            images_in_context: 0,
            context_config: init.context_config,
            request_timeout_ms: init.request_timeout_ms,
            exact_secrets: init.exact_secrets,
            terminated: false,
            terminal_record: None,
        }
    }

    pub(crate) fn trace(&self, span: &str, fields: serde_json::Value) {
        self.tracer.record(self.session_id, span, fields);
    }

    pub(crate) fn trace_init(&self, scan_ms: u64, subscribe_ms: u64, scan: &ScanResult) {
        self.trace(
            "task_init",
            json!({
                "scan_ms": scan_ms,
                "subscribe_ms": subscribe_ms,
                "installed_apps": scan.profile.installed_apps.len(),
                "display_logical": scan.profile.display.logical_size,
                "display_physical": scan.profile.display.physical_size,
                "scale_factor": scan.profile.display.scale_factor,
                "request_timeout_ms": self.request_timeout_ms,
                "context_window": self.context_config.context_window,
                "max_context_images": self.context_config.max_context_images,
            }),
        );
    }

    pub(crate) fn trace_action_batch(&self, atoms: &[AtomOp], exec_ms: u64, ok: bool) {
        let sleep_ms: u64 = atoms
            .iter()
            .filter_map(|op| match op {
                AtomOp::Sleep { ms } => Some(u64::from(*ms)),
                _ => None,
            })
            .sum();
        self.trace(
            "action_batch",
            json!({
                "step": self.total_steps,
                "atom_count": atoms.len(),
                "exec_ms": exec_ms,
                "sleep_ms": sleep_ms,
                "os_exec_ms": exec_ms.saturating_sub(sleep_ms),
                "ok": ok,
            }),
        );
    }

    pub(crate) fn trace_compaction(&self, report: &CompactionReport) {
        self.trace(
            "context_compacted",
            json!({
                "level": report.level,
                "before_tokens": report.before_tokens,
                "after_tokens": report.after_tokens,
                "dropped_images": report.dropped_images,
                "folded_entries": report.folded_entries,
                "compaction_count": report.compaction_count,
            }),
        );
    }

    pub(crate) fn trace_settle(&self, settle_ms: u64, outcome: &str, changed_ratio: Option<f32>) {
        self.trace(
            "post_action_settle",
            json!({
                "step": self.total_steps,
                "settle_ms": settle_ms,
                "outcome": outcome,
                "changed_ratio": changed_ratio,
            }),
        );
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
            deactivate_steer_hub(self.steer_hub);
            let _ = self.device.emergency_stop().await;
            self.terminated = true;
        }
        self.sse_tx.send(event).await.is_ok()
    }

    pub(crate) async fn finish_terminal(&mut self, event: SseEvent) {
        if self.terminated {
            return;
        }
        deactivate_steer_hub(self.steer_hub);
        let outcome = event.terminal_outcome();
        let record = match &event {
            SseEvent::TaskCompleted {
                reason, summary, ..
            } => Some((
                "completed",
                self.redact(summary.as_deref().unwrap_or(reason.as_str())),
            )),
            SseEvent::TaskFailed { reason, .. } => Some(("failed", self.redact(reason))),
            SseEvent::TaskCancelled { reason, .. } => Some(("cancelled", self.redact(reason))),
            SseEvent::TaskStagnated { reason, .. } => Some(("stagnated", self.redact(reason))),
            _ => None,
        };
        self.terminal_record = record;
        let _ = self.device.emergency_stop().await;
        self.terminated = true;
        self.trace(
            "task_done",
            json!({
                "outcome": outcome,
                "total_steps": self.total_steps,
                "total_elapsed_ms": self.elapsed_ms(),
            }),
        );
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

pub(crate) async fn wait_single_cancel(rx: &mut watch::Receiver<bool>) {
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

const SMALL_CONTROL_MAX_THRESHOLD: f32 = 0.005;
const SMALL_CONTROL_MIN_RATIO: f32 = 0.0007;
const SMALL_CONTROL_MIN_DENSITY: f32 = 0.12;

pub(crate) fn frame_has_visual_change(frame: &FramePacket, diff_threshold: f32) -> bool {
    if frame.is_keyframe || frame.changed_ratio > diff_threshold {
        return true;
    }
    if diff_threshold <= SMALL_CONTROL_MAX_THRESHOLD
        && frame.changed_ratio >= SMALL_CONTROL_MIN_RATIO
        && !frame.dirty_rects.is_empty()
    {
        let dirty_area: f32 = frame.dirty_rects.iter().map(|r| r.width * r.height).sum();
        if dirty_area > 0.0 && (frame.changed_ratio / dirty_area) >= SMALL_CONTROL_MIN_DENSITY {
            return true;
        }
    }
    false
}

pub(crate) fn is_read_only_atom(op: &AtomOp) -> bool {
    matches!(
        op,
        AtomOp::ScanDevice | AtomOp::ScanApps { .. } | AtomOp::ClipboardGet
    )
}

pub(crate) async fn append_scan_feedback(
    atoms: &[AtomOp],
    memory: &mut WorkingMemory,
    ctx: &mut TaskContext<'_>,
) -> bool {
    for op in atoms {
        let (req, label) = match op {
            AtomOp::ScanApps { query } => (
                ScanRequest {
                    include_installed_apps: true,
                    app_query: query.clone(),
                },
                Some(query.as_deref().unwrap_or("*")),
            ),
            AtomOp::ScanDevice => (
                ScanRequest {
                    include_installed_apps: false,
                    app_query: None,
                },
                None,
            ),
            _ => continue,
        };
        let scan_res = tokio::select! {
            biased;
            _ = wait_cancelled(ctx.cancel_rx, ctx.sdk_cancel_rx) => {
                ctx.cancel_and_emit().await;
                return false;
            }
            _ = tokio::time::sleep_until(ctx.deadline) => {
                ctx.fail_and_emit(
                    AtomErrorCode::InternalError,
                    "task exceeded timeout_ms during scan feedback",
                )
                .await;
                return false;
            }
            res = ctx.device.scan(req) => res,
        };
        match scan_res {
            Ok(res) => match label {
                Some(q) => {
                    let payload = serde_json::to_string(&res.profile.installed_apps)
                        .unwrap_or_else(|_| "[]".to_string());
                    memory.append_turn("user", format!("scan_apps_result({q}): {payload}"));
                }
                None => {
                    let payload =
                        serde_json::to_string(&res.profile).unwrap_or_else(|_| "{}".to_string());
                    memory.append_turn("user", format!("scan_device_result: {payload}"));
                }
            },
            Err(err) => {
                let (code, msg) = map_device_error(&err);
                ctx.fail_and_emit(code, msg).await;
                return false;
            }
        }
    }
    true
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
            if frame_has_visual_change(&frame, diff_threshold) {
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

#[derive(Debug, Clone, Copy)]
pub(crate) struct SettleWindows {
    pub(crate) settle: Duration,
    pub(crate) coalesce: Duration,
}

pub(crate) async fn wait_for_post_action_frame(
    frame_rx: &mut FrameReceiver,
    last_seq: &mut u64,
    diff_threshold: f32,
    windows: SettleWindows,
    cancel_rx: &mut watch::Receiver<bool>,
    sdk_cancel_rx: &mut watch::Receiver<bool>,
    task_deadline: tokio::time::Instant,
) -> FrameWaitOutcome {
    let settle_deadline = (tokio::time::Instant::now() + windows.settle).min(task_deadline);
    let mut latest_changed: Option<FramePacket> = None;
    let mut active_deadline = settle_deadline;

    loop {
        if let Some(frame) = frame_rx.borrow_and_update().clone()
            && frame.frame_seq > *last_seq
        {
            *last_seq = frame.frame_seq;
            if frame_has_visual_change(&frame, diff_threshold) {
                latest_changed = Some(frame);
                if windows.coalesce.is_zero() {
                    if let Some(ready) = latest_changed.take() {
                        return FrameWaitOutcome::Ready(ready);
                    }
                } else {
                    active_deadline =
                        (tokio::time::Instant::now() + windows.coalesce).min(settle_deadline);
                }
            }
        }
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx, sdk_cancel_rx) => return FrameWaitOutcome::Cancelled,
            _ = tokio::time::sleep_until(active_deadline) => {
                return match latest_changed {
                    Some(frame) => FrameWaitOutcome::Ready(frame),
                    None => FrameWaitOutcome::TimedOut,
                };
            }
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
    memory: &mut WorkingMemory,
    frame: &FramePacket,
) -> bool {
    let serialized = serde_json::to_string(frame).unwrap_or_default();
    let entry_seq = memory.append_turn("user", format!("frame_delta: {serialized}"));
    let mut mime_type: Option<&'static str> = None;
    let mut image_bytes: usize = 0;
    if let Some(img) = ctx.device.latest_frame_image(frame.frame_seq).await {
        mime_type = Some(img.mime_type);
        image_bytes = img.bytes.len();
        ctx.latest_image_bytes = image_bytes;
        memory.turn_images.insert(
            entry_seq,
            ModelImage {
                mime_type: img.mime_type.to_string(),
                bytes: img.bytes,
            },
        );
    }
    ctx.images_in_context = memory.turn_images.len();
    let perf = if ctx.tracer.is_enabled() {
        ctx.device.latest_frame_perf(frame.frame_seq).await
    } else {
        None
    };
    ctx.trace(
        "frame_delta",
        json!({
            "frame_seq": frame.frame_seq,
            "is_keyframe": frame.is_keyframe,
            "changed_ratio": frame.changed_ratio,
            "dirty_rects": frame.dirty_rects.len(),
            "width": frame.width,
            "height": frame.height,
            "mime_type": mime_type,
            "image_bytes": image_bytes,
            "l1_diff_us": perf.map(|p| p.l1_diff_us),
            "encode_us": perf.map(|p| p.encode_us),
            "dropped_static_frames": perf.map(|p| p.dropped_static_frames),
        }),
    );
    ctx.emit(SseEvent::FrameDelta {
        frame_seq: frame.frame_seq,
        ts_ms: frame.ts_ms,
        is_keyframe: frame.is_keyframe,
        changed_ratio: frame.changed_ratio,
        dirty_rects: frame.dirty_rects.clone(),
    })
    .await
}

pub(crate) async fn emit_dry_run_receipts(
    atoms: &[AtomOp],
    memory: &mut WorkingMemory,
    ctx: &mut TaskContext<'_>,
) -> bool {
    let receipts: Vec<AtomReceipt> = atoms
        .iter()
        .enumerate()
        .map(|(index, op)| AtomReceipt {
            index,
            op: op.op_name().to_string(),
            ok: true,
            elapsed_ms: 0,
            error_code: None,
            error_message: Some("dry_run".to_string()),
            clipboard_text: None,
        })
        .collect();
    memory.append_turn(
        "user",
        format!(
            "dry_run_receipts: step={} count={}",
            ctx.total_steps,
            receipts.len()
        ),
    );
    memory.push_ledger_note(format!(
        "step {} (dry_run): ok ({} ops)",
        ctx.total_steps,
        receipts.len()
    ));
    ctx.emit(SseEvent::ActionExecuted {
        step: ctx.total_steps,
        receipts,
        elapsed_ms: 0,
        foreground_app: None,
    })
    .await
}

pub(crate) async fn handle_batch_result(
    exec_result: Result<Vec<AtomReceipt>, DeviceNodeError>,
    atoms: &[AtomOp],
    raw_macro: Option<&str>,
    exec_elapsed: u64,
    memory: &mut WorkingMemory,
    ctx: &mut TaskContext<'_>,
) -> bool {
    match exec_result {
        Ok(receipts) => {
            let summary = serde_json::to_string(&receipts).unwrap_or_default();
            let macro_tag = raw_macro
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            memory.append_turn(
                "user",
                format!(
                    "action_receipts step={}{macro_tag}: {summary}",
                    ctx.total_steps
                ),
            );
            memory.push_ledger_note(format!(
                "step {}{}: ok ({} ops)",
                ctx.total_steps,
                ctx.redact(&macro_tag),
                receipts.len()
            ));
            ctx.emit(SseEvent::ActionExecuted {
                step: ctx.total_steps,
                receipts,
                elapsed_ms: exec_elapsed,
                foreground_app: None,
            })
            .await
        }
        Err(DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped)) => {
            ctx.cancel_and_emit().await;
            false
        }
        Err(DeviceNodeError::ActionFailed(ActionExecError::Driver {
            code: AtomErrorCode::AppNotFound,
            message,
        })) => {
            let clean = ctx.redact(&message);
            let receipt = AtomReceipt {
                index: 0,
                op: atoms.first().map_or("os_open", AtomOp::op_name).to_string(),
                ok: false,
                elapsed_ms: exec_elapsed,
                error_code: Some(AtomErrorCode::AppNotFound),
                error_message: Some(clean.clone()),
                clipboard_text: None,
            };
            memory.append_turn(
                "user",
                format!(
                    "action_error step={}: APP_NOT_FOUND {clean}",
                    ctx.total_steps
                ),
            );
            memory.push_ledger_note(format!("step {}: APP_NOT_FOUND {clean}", ctx.total_steps));
            ctx.emit(SseEvent::ActionExecuted {
                step: ctx.total_steps,
                receipts: vec![receipt],
                elapsed_ms: exec_elapsed,
                foreground_app: None,
            })
            .await
        }
        Err(err) => {
            let (code, msg) = map_device_error(&err);
            ctx.fail_and_emit(code, msg).await;
            false
        }
    }
}

const MAX_CONSECUTIVE_EMPTY_TURNS: u8 = 1;
const MAX_TOTAL_EMPTY_TURNS: u8 = 3;

/// Bounded protocol-reminder retry when a fast no-thinking model emits plain prose without any
/// JSON action or completion; preserves L2 `SealedPrefix` immutability by appending strictly at
/// the tail, and fails closed once consecutive or total retry budgets are exhausted.
pub(crate) async fn handle_empty_model_turn(
    consecutive_empty: &mut u8,
    total_empty: &mut u8,
    memory: &mut WorkingMemory,
    ctx: &mut TaskContext<'_>,
) -> bool {
    *consecutive_empty = consecutive_empty.saturating_add(1);
    *total_empty = total_empty.saturating_add(1);
    if *consecutive_empty <= MAX_CONSECUTIVE_EMPTY_TURNS && *total_empty <= MAX_TOTAL_EMPTY_TURNS {
        memory.append_turn(
            "user",
            "protocol_reminder: your last turn emitted no JSON action or completion; \
             output ONLY a valid JSON AtomOp/batch or {\"done\":true,\"summary\":\"...\"}.",
        );
        return true;
    }
    ctx.fail_and_emit(
        AtomErrorCode::InternalError,
        "model turn ended without action or completion",
    )
    .await;
    false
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

pub(crate) async fn prepare_turn_request(
    mem: &mut crate::session_memory::WorkingMemoryGuard,
    ctx: &mut TaskContext<'_>,
) -> Option<(ModelTurnRequest, SentTurnSnapshot)> {
    let (messages, compaction) = match mem.working_mut().prepare_turn_messages(ctx.context_config) {
        Ok(pair) => pair,
        Err(err) => {
            ctx.fail_and_emit(AtomErrorCode::InternalError, err.to_string())
                .await;
            return None;
        }
    };
    if let Some(report) = compaction {
        ctx.trace_compaction(&report);
    }
    let snapshot = mem.working_mut().snapshot_sent_turn();
    ctx.images_in_context = snapshot.image_count;
    mem.sync_status();
    Some((
        ModelTurnRequest {
            static_prefix_json: mem.working_mut().prefix_json().unwrap_or_default(),
            messages,
            resized_width: ctx.last_frame_size.0,
            resized_height: ctx.last_frame_size.1,
        },
        snapshot,
    ))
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
