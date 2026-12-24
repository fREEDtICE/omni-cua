mod pixels;
pub(crate) use pixels::PixelInterrupt;

use crate::device_node::{DeviceNode, DeviceNodeError, FrameReceiver};
use crate::frame_wait::{wait_cancelled, wait_disconnected};
use crate::perf_trace::PerfTracer;
use crate::session_brain::TaskRequest;
use crate::session_memory::{CompactionReport, SentTurnSnapshot, WorkingMemory};
use crate::steer::{SteerHub, deactivate_steer_hub};
use omni_cua_action::ActionExecError;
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
    pub(crate) video: Option<FrameReceiver>,
    pub(crate) model_abort: Option<tokio::task::AbortHandle>,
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
    pub(crate) completion: crate::completion::Completion,
    pixel_cache: Option<pixels::Sample>,
    pub(crate) tools: crate::tool_dispatch::Limits,
    pub(crate) diagnostics: Option<omni_cua_model::diagnostics::TaskTrace>,
    pub(crate) turn_count: u32,
    pub(crate) last_frame_seq: u64,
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
        let mut completion = crate::completion::Completion::default();
        completion.replace_goal(&init.req.goal);
        Self {
            video: None,
            model_abort: None,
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
            completion,
            pixel_cache: None,
            tools: Default::default(),
            diagnostics: omni_cua_model::diagnostics::TaskTrace::from_env(),
            turn_count: 0,
            last_frame_seq: 0,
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

    fn previous_image<'mem>(
        &self,
        memory: &'mem WorkingMemory,
        frame: &FramePacket,
    ) -> Option<&'mem ModelImage> {
        // The capture diff is relative to a device frame, which may never
        // have reached the model. Compare with the last image in its context.
        if self.completion.frame_size(&self.active_display_id) != Some((frame.width, frame.height))
        {
            return None;
        }
        let (_, prev) = memory.turn_images.iter().max_by_key(|(k, _)| *k)?;
        (!prev.bytes.is_empty()).then_some(prev)
    }

    // Use exactly the same reuse rule for get_current_screen and delivery.
    pub(crate) fn reusable_image(
        &self,
        memory: &WorkingMemory,
        frame: &FramePacket,
        image: &omni_cua_capture::EncodedFrameImage,
    ) -> Option<ModelImage> {
        let prev = self.previous_image(memory, frame)?;
        (image.mime_type == prev.mime_type && image.bytes == prev.bytes).then(|| prev.clone())
    }

    fn append_observation(
        &mut self,
        memory: &mut WorkingMemory,
        frame: &FramePacket,
        text: String,
        image: Option<omni_cua_capture::EncodedFrameImage>,
    ) {
        let reused = image
            .as_ref()
            .and_then(|im| self.reusable_image(memory, frame, im));
        if let Some(prev) = reused {
            memory.append_turn("user", format!("{text} (reuse previous image pixels)"));
            self.completion
                .observe(frame, &self.active_display_id, Some(prev));
            return;
        }
        let image = image.map(|img| ModelImage {
            mime_type: img.mime_type.to_string(),
            bytes: img.bytes,
        });
        let entry = memory.append_turn("user", text);
        if let Some(img) = &image {
            self.latest_image_bytes = img.bytes.len();
            memory.turn_images.insert(entry, img.clone());
        }
        self.images_in_context = memory.turn_images.len();
        self.completion.observe(
            frame,
            &self.active_display_id,
            image.filter(|im| !im.bytes.is_empty()),
        );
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

    pub(crate) async fn finish_terminal(&mut self, mut event: SseEvent) {
        if self.terminated {
            return;
        }
        deactivate_steer_hub(self.steer_hub);
        if let Some(model) = self.model_abort.take() {
            model.abort();
        }
        if let Err(err) = self.device.emergency_stop().await {
            let (code, reason) = map_device_error(&err);
            let failure = format!("emergency_stop failed: {reason}");
            match &mut event {
                SseEvent::TaskStagnated { reason, .. }
                | SseEvent::TaskCancelled { reason, .. }
                | SseEvent::TaskFailed { reason, .. } => {
                    // A cleanup error cannot change an already decided non-success outcome.
                    reason.push_str("; ");
                    reason.push_str(&failure);
                }
                _ => {
                    event = SseEvent::TaskFailed {
                        reason: failure,
                        error_code: Some(code),
                        total_steps: self.total_steps,
                        total_elapsed_ms: self.elapsed_ms(),
                    };
                }
            }
        }
        let event = crate::sse_guard::redact_event(event, &self.exact_secrets);
        if let Some(trace) = &self.diagnostics {
            trace.record(self.turn_count, &event, &self.exact_secrets);
        }
        let outcome = event.terminal_outcome();
        let record = match &event {
            SseEvent::TaskCompleted {
                reason, summary, ..
            } => Some((
                "completed",
                summary.clone().unwrap_or_else(|| reason.clone()),
            )),
            SseEvent::TaskFailed { reason, .. } => Some(("failed", reason.clone())),
            SseEvent::TaskCancelled { reason, .. } => Some(("cancelled", reason.clone())),
            SseEvent::TaskStagnated { reason, .. } => Some(("stagnated", reason.clone())),
            _ => None,
        };
        self.terminal_record = record;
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
        self.finish_terminal(SseEvent::TaskFailed {
            reason: reason.as_ref().to_owned(),
            error_code: Some(code),
            total_steps: self.total_steps,
            total_elapsed_ms: self.elapsed_ms(),
        })
        .await;
    }

    /// Guard a wait after video subscription, including delays between device requests.
    /// Terminal delivery is deliberately outside this guard so cleanup happens first.
    pub(crate) async fn while_connected<T>(
        &mut self,
        work: impl Future<Output = T>,
        operation: &str,
    ) -> Option<T> {
        let Some(video) = &self.video else {
            self.video_disconnected().await;
            return None;
        };
        tokio::select! {
            biased;
            _ = wait_cancelled(self.cancel_rx, self.sdk_cancel_rx) => self.cancel_and_emit().await,
            _ = wait_disconnected(video) => self.video_disconnected().await,
            _ = tokio::time::sleep_until(self.deadline) => {
                self.fail_and_emit(AtomErrorCode::InternalError,
                    format!("task exceeded timeout_ms during {operation}")).await;
            }
            value = work => return Some(value),
        }
        None
    }

    pub(crate) async fn video_disconnected(&mut self) {
        self.fail_and_emit(
            AtomErrorCode::DeviceDisconnected,
            "device video frame stream closed",
        )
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
        let Some(scan_res) = ctx
            .while_connected(ctx.device.scan(req), "scan feedback")
            .await
        else {
            return false;
        };
        match scan_res {
            Ok(res) => match label {
                Some(q) => {
                    let payload = serde_json::to_string(&res.profile.installed_apps)
                        .unwrap_or_else(|_| "[]".to_string());
                    memory.feedback(format!("scan_apps_result({q}): {payload}"));
                }
                None => {
                    let payload =
                        serde_json::to_string(&res.profile).unwrap_or_else(|_| "{}".to_string());
                    memory.feedback(format!("scan_device_result: {payload}"));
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

pub(crate) async fn emit_frame_delta(
    ctx: &mut TaskContext<'_>,
    memory: &mut WorkingMemory,
    frame: &FramePacket,
) -> bool {
    let lookup = ctx.device.latest_frame_image(frame.frame_seq);
    let Some(image) = ctx.while_connected(lookup, "frame lookup").await else {
        return false;
    };
    emit_frame_with_image(ctx, memory, frame, image, None).await
}

pub(crate) async fn emit_frame_with_image(
    ctx: &mut TaskContext<'_>,
    memory: &mut WorkingMemory,
    frame: &FramePacket,
    image: Option<omni_cua_capture::EncodedFrameImage>,
    observation: Option<String>,
) -> bool {
    let serialized = serde_json::to_string(frame).unwrap_or_default();
    if image.as_ref().is_none_or(|img| img.bytes.is_empty())
        && !memory.turn_images.is_empty()
        && ctx.completion.frame_size(&ctx.active_display_id) != Some((frame.width, frame.height))
    {
        ctx.fail_and_emit(
            AtomErrorCode::InternalError,
            "no image for the new display or frame size",
        )
        .await;
        return false;
    }
    let mime_type = image.as_ref().map(|img| img.mime_type);
    let image_bytes = image.as_ref().map_or(0, |img| img.bytes.len());
    ctx.append_observation(
        memory,
        frame,
        match observation {
            Some(note) => format!("frame_delta: {serialized}\n{note}"),
            None => format!("frame_delta: {serialized}"),
        },
        image,
    );
    let perf = if ctx.tracer.is_enabled() {
        let lookup = ctx.device.latest_frame_perf(frame.frame_seq);
        let Some(perf) = ctx.while_connected(lookup, "frame metrics").await else {
            return false;
        };
        perf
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
    memory.feedback(format!(
        "dry_run_receipts: step={} count={}",
        ctx.total_steps,
        receipts.len()
    ));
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
            if !crate::completion::valid_receipts(atoms, &receipts) {
                ctx.fail_and_emit(
                    AtomErrorCode::InternalError,
                    "device did not confirm the complete action batch",
                )
                .await;
                return false;
            }
            let summary = serde_json::to_string(&receipts).unwrap_or_default();
            let macro_tag = raw_macro
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            memory.feedback(format!(
                "action_receipts step={}{macro_tag}: {summary}",
                ctx.total_steps
            ));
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
            memory.feedback(format!(
                "action_error step={}: APP_NOT_FOUND {clean}",
                ctx.total_steps
            ));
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
    coords: omni_cua_protocol::CoordSpace,
    managed: bool,
) -> Option<(ModelTurnRequest, SentTurnSnapshot)> {
    let Some((resized_width, resized_height)) = ctx.completion.request_size(
        &ctx.active_display_id,
        coords == omni_cua_protocol::CoordSpace::PixelResized,
    ) else {
        ctx.fail_and_emit(
            AtomErrorCode::InternalError,
            "missing observation or invalid image dimensions for the active display",
        )
        .await;
        return None;
    };
    let (messages, compaction) = match mem
        .working_mut()
        .prepare_turn_messages(ctx.context_config, ctx.tools.correction_after)
    {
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
    if managed
        && let Some(window) = ctx.context_config.context_window
        && mem.working_mut().estimate_prompt_tokens() > u64::from(window)
    {
        ctx.fail_and_emit(
            AtomErrorCode::InternalError,
            "managed request exceeds context_window",
        )
        .await;
        return None;
    }
    let snapshot = mem.working_mut().snapshot_sent_turn();
    ctx.images_in_context = snapshot.image_count;
    mem.sync_status();
    Some((
        ModelTurnRequest {
            static_prefix_json: mem.working_mut().prefix_json().unwrap_or_default(),
            messages,
            resized_width,
            resized_height,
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
