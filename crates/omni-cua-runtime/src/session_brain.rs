use crate::device_node::{DeviceNode, DeviceNodeError, FrameReceiver};
use crate::perf_trace::PerfTracer;
use crate::prefix_cache::{AppendOnlySession, default_system_prompt};
use crate::stagnation::StagnationGuard;
use crate::task_context::{
    FrameWaitOutcome, SettleWindows, TaskContext, TaskContextInit, TurnPerfAcc,
    append_scan_feedback, emit_dry_run_receipts, emit_frame_delta, frame_has_visual_change,
    handle_batch_result, is_read_only_atom, map_device_error, resolve_exact_secrets,
    snapshot_latest_frame_seq, wait_cancelled, wait_for_l1_changed_frame,
    wait_for_post_action_frame, wait_single_cancel,
};
use omni_cua_action::ActionExecError;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_model::{ModelEvent, ModelMessage, ModelTransport, ModelTurnRequest};
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, AtomReceipt, DeployMode, ScanRequest, ScanResult, SseEvent, StreamConfig,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedMutexGuard, mpsc, watch};

const DEFAULT_POST_ACTION_SETTLE_MS: u64 = 350;
const DEFAULT_POST_ACTION_COALESCE_MS: u64 = 120;
const OS_OPEN_POST_ACTION_SETTLE_MS: u64 = 1500;
const OS_OPEN_POST_ACTION_COALESCE_MS: u64 = 200;

fn default_max_steps() -> u32 {
    32
}

fn default_timeout_ms() -> u64 {
    120_000
}

fn default_max_stagnant_steps() -> u32 {
    3
}

/// Task execution request submitted to `SessionBrain` / `POST /v1/sessions/{id}/tasks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRequest {
    pub goal: String,
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_max_stagnant_steps")]
    pub max_stagnant_steps: u32,
    #[serde(default)]
    pub stream_config: StreamConfig,
}

/// Single-trunk `SessionBrain` binding a `DeviceNode` and `ModelTransport` (`docs/01` §2.1).
pub struct SessionBrain {
    session_id: String,
    deploy_mode: DeployMode,
    device: Arc<dyn DeviceNode>,
    transport: Arc<dyn ModelTransport>,
    task_lock: Arc<tokio::sync::Mutex<()>>,
    active_cancels: Mutex<Vec<watch::Sender<bool>>>,
    closed_tx: watch::Sender<bool>,
    tracer: PerfTracer,
}

impl std::fmt::Debug for SessionBrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionBrain")
            .field("session_id", &self.session_id)
            .field("deploy_mode", &self.deploy_mode)
            .field("model", &self.transport.config().model)
            .finish()
    }
}

struct ActiveCancelGuard<'a> {
    slot: &'a Mutex<Vec<watch::Sender<bool>>>,
}

impl Drop for ActiveCancelGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            guard.clear();
        }
    }
}

#[derive(Default)]
struct TurnExecFlags {
    actions_executed: bool,
    has_os_open: bool,
    has_mutating_op: bool,
}

enum TurnOutcome {
    Continue(TurnExecFlags),
    Terminated,
}

type StreamHandle = tokio::task::JoinHandle<Result<(), omni_cua_model::ModelTransportError>>;

impl SessionBrain {
    pub fn new(
        session_id: impl Into<String>,
        deploy_mode: DeployMode,
        device: Arc<dyn DeviceNode>,
        transport: Arc<dyn ModelTransport>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            deploy_mode,
            device,
            transport,
            task_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_cancels: Mutex::new(Vec::new()),
            closed_tx: watch::channel(false).0,
            tracer: PerfTracer::from_env(),
        }
    }

    /// Overrides the session's performance tracer (useful for deterministic profiling/tests).
    pub fn with_perf_tracer(mut self, tracer: PerfTracer) -> Self {
        self.tracer = tracer;
        self
    }

    fn session_closed_err() -> DeviceNodeError {
        DeviceNodeError::Disconnected {
            code: AtomErrorCode::DeviceDisconnected,
            message: "session shut down".to_string(),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn deploy_mode(&self) -> DeployMode {
        self.deploy_mode
    }

    /// Acquires exclusive task slot; returns `None` if a task is already running on this session.
    pub fn try_acquire_task_slot(&self) -> Option<OwnedMutexGuard<()>> {
        Arc::clone(&self.task_lock).try_lock_owned().ok()
    }

    pub async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        if *self.closed_tx.borrow() {
            return Err(Self::session_closed_err());
        }
        let mut closed_rx = self.closed_tx.subscribe();
        tokio::select! {
            biased;
            _ = wait_single_cancel(&mut closed_rx) => Err(Self::session_closed_err()),
            res = self.device.scan(req) => res,
        }
    }

    pub async fn execute_atoms(
        &self,
        batch: Vec<AtomOp>,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        if *self.closed_tx.borrow() {
            return Err(Self::session_closed_err());
        }
        let mut closed_rx = self.closed_tx.subscribe();
        tokio::select! {
            biased;
            _ = wait_single_cancel(&mut closed_rx) => {
                let _ = self.device.emergency_stop().await;
                Err(DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped))
            }
            res = self.device.execute_atoms(batch) => res,
        }
    }

    /// Signals cancellation to any running task (both HTTP `/tasks` and direct Rust SDK `run_task`)
    /// and immediately triggers `<50ms` `emergency_stop`.
    pub async fn stop(&self) -> Result<(), DeviceNodeError> {
        if let Ok(guard) = self.active_cancels.lock() {
            for tx in guard.iter() {
                let _ = tx.send(true);
            }
        }
        self.device.emergency_stop().await
    }

    /// Permanently closes the session, cancels active tasks, releases held OS keys/pointers,
    /// and tears down attached capture streams off the async worker thread (idempotent).
    pub async fn shutdown(&self) {
        if let Ok(guard) = self.active_cancels.lock() {
            self.closed_tx.send_replace(true);
            for tx in guard.iter() {
                let _ = tx.send(true);
            }
        }
        let _ = self.device.emergency_stop().await;
        self.device.shutdown().await;
    }

    /// Registers a per-task cancel channel atomically against `shutdown()` state.
    pub(crate) fn create_cancel_channel(&self) -> (watch::Sender<bool>, watch::Receiver<bool>) {
        if let Ok(mut guard) = self.active_cancels.lock() {
            let closed = *self.closed_tx.borrow();
            let (tx, rx) = watch::channel(closed);
            if !closed {
                guard.push(tx.clone());
            }
            return (tx, rx);
        }
        watch::channel(*self.closed_tx.borrow())
    }

    /// Executes the single-trunk CUA loop, streaming `SseEvent`s into `sse_tx` with an explicit
    /// terminal-event guarantee and zero-stuck-keys cleanup on every exit path.
    pub async fn run_task(
        &self,
        req: TaskRequest,
        sse_tx: mpsc::Sender<SseEvent>,
        mut cancel_rx: watch::Receiver<bool>,
    ) {
        let (_sdk_tx, mut sdk_rx) = self.create_cancel_channel();
        let _cancel_guard = ActiveCancelGuard {
            slot: &self.active_cancels,
        };
        let exact_secrets = resolve_exact_secrets(self.transport.config().api_key_env.as_deref());
        let mut ctx = TaskContext::new(
            TaskContextInit {
                session_id: &self.session_id,
                tracer: &self.tracer,
                req: &req,
                device: self.device.as_ref(),
                sse_tx: &sse_tx,
                default_edge: self.transport.config().image_max_long_edge,
                exact_secrets,
            },
            &mut cancel_rx,
            &mut sdk_rx,
        );

        self.run_task_loop(&mut ctx).await;
        // Belt-and-suspenders: guarantee ActiveState is clean even on early SSE client disconnect.
        let _ = self.device.emergency_stop().await;
    }

    async fn run_task_loop(&self, ctx: &mut TaskContext<'_>) {
        let Some((mut session, mut frame_rx)) = self.initialize_task(ctx).await else {
            return;
        };

        let mut stagnation = StagnationGuard::new(
            ctx.req.max_stagnant_steps,
            ctx.req.stream_config.diff_threshold,
        );
        let max_steps = ctx.req.max_steps.max(1);
        let mut need_initial_frame = true;

        while ctx.total_steps < max_steps && !ctx.terminated {
            if ctx.is_cancelled() {
                ctx.cancel_and_emit().await;
                return;
            }
            if tokio::time::Instant::now() >= ctx.deadline {
                ctx.fail_and_emit(AtomErrorCode::InternalError, "task exceeded timeout_ms")
                    .await;
                return;
            }

            if need_initial_frame {
                if !self
                    .await_initial_changed_frame(&mut frame_rx, &mut session, ctx)
                    .await
                {
                    return;
                }
                need_initial_frame = false;
            }

            match self
                .run_single_turn(&mut frame_rx, &mut session, ctx, max_steps)
                .await
            {
                TurnOutcome::Terminated => return,
                TurnOutcome::Continue(flags) => {
                    if !flags.actions_executed {
                        ctx.fail_and_emit(
                            AtomErrorCode::InternalError,
                            "model turn ended without action or completion",
                        )
                        .await;
                        return;
                    }
                    if flags.has_mutating_op
                        && !self
                            .observe_post_turn_delta(
                                &mut frame_rx,
                                &mut session,
                                &mut stagnation,
                                ctx,
                                flags.has_os_open,
                            )
                            .await
                    {
                        return;
                    }
                }
            }
        }

        if !ctx.terminated {
            ctx.fail_and_emit(
                AtomErrorCode::InternalError,
                format!("reached max_steps ({max_steps}) without completion"),
            )
            .await;
        }
    }

    async fn initialize_task(
        &self,
        ctx: &mut TaskContext<'_>,
    ) -> Option<(AppendOnlySession, FrameReceiver)> {
        if ctx.req.goal.trim().is_empty() {
            ctx.fail_and_emit(AtomErrorCode::InternalError, "task goal must not be empty")
                .await;
            return None;
        }

        let scan_start = Instant::now();
        let scan_res = tokio::select! {
            biased;
            _ = wait_cancelled(ctx.cancel_rx, ctx.sdk_cancel_rx) => {
                ctx.cancel_and_emit().await;
                return None;
            }
            res = self.device.scan(ScanRequest {
                include_installed_apps: true,
                app_query: None,
            }) => res,
        };
        let scan_ms = u64::try_from(scan_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let scan = match scan_res {
            Ok(s) => s,
            Err(err) => {
                let (code, msg) = map_device_error(&err);
                ctx.fail_and_emit(code, msg).await;
                return None;
            }
        };

        let prompt = default_system_prompt(self.transport.config().coord_space);
        let mut session = match AppendOnlySession::new(&prompt, &scan.profile) {
            Ok(s) => s,
            Err(err) => {
                ctx.fail_and_emit(AtomErrorCode::InternalError, err.to_string())
                    .await;
                return None;
            }
        };

        let sub_start = Instant::now();
        let sub_res = tokio::select! {
            biased;
            _ = wait_cancelled(ctx.cancel_rx, ctx.sdk_cancel_rx) => {
                ctx.cancel_and_emit().await;
                return None;
            }
            res = self.device.subscribe_frames(ctx.req.stream_config.clone()) => res,
        };
        let subscribe_ms = u64::try_from(sub_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let frame_rx = match sub_res {
            Ok(rx) => rx,
            Err(err) => {
                let (code, msg) = map_device_error(&err);
                ctx.fail_and_emit(code, msg).await;
                return None;
            }
        };
        ctx.trace_init(scan_ms, subscribe_ms, &scan);

        if !ctx
            .emit(SseEvent::SessionReady {
                session_id: self.session_id.clone(),
                device_profile: scan.profile.clone(),
                deploy_mode: self.deploy_mode,
            })
            .await
        {
            return None;
        }

        session.append_turn("user", format!("goal: {}", ctx.req.goal.trim()));
        if let Some(fg) = &scan.profile.foreground {
            session.append_turn(
                "user",
                format!("foreground_update: {} ({})", fg.app_id, fg.title),
            );
        }
        Some((session, frame_rx))
    }

    async fn await_initial_changed_frame(
        &self,
        frame_rx: &mut FrameReceiver,
        session: &mut AppendOnlySession,
        ctx: &mut TaskContext<'_>,
    ) -> bool {
        match wait_for_l1_changed_frame(
            frame_rx,
            &mut ctx.last_frame_seq,
            ctx.req.stream_config.diff_threshold,
            ctx.cancel_rx,
            ctx.sdk_cancel_rx,
            ctx.deadline,
        )
        .await
        {
            FrameWaitOutcome::Ready(frame) => {
                ctx.last_frame_size = (frame.width.max(1), frame.height.max(1));
                emit_frame_delta(ctx, session, &frame).await
            }
            FrameWaitOutcome::Cancelled => {
                ctx.cancel_and_emit().await;
                false
            }
            FrameWaitOutcome::TimedOut => {
                ctx.fail_and_emit(
                    AtomErrorCode::InternalError,
                    "timed out waiting for non-stationary frame",
                )
                .await;
                false
            }
            FrameWaitOutcome::Disconnected => {
                ctx.fail_and_emit(
                    AtomErrorCode::DeviceDisconnected,
                    "device video frame stream closed",
                )
                .await;
                false
            }
        }
    }

    async fn run_single_turn(
        &self,
        frame_rx: &mut FrameReceiver,
        session: &mut AppendOnlySession,
        ctx: &mut TaskContext<'_>,
        max_steps: u32,
    ) -> TurnOutcome {
        let turn_req = ModelTurnRequest {
            static_prefix_json: String::from_utf8_lossy(session.prefix().canonical_bytes())
                .into_owned(),
            messages: session
                .entries()
                .iter()
                .map(|e| ModelMessage {
                    role: e.role.clone(),
                    content: e.content.clone(),
                    image: ctx.turn_images.get(&e.seq).cloned(),
                })
                .collect(),
            resized_width: ctx.last_frame_size.0,
            resized_height: ctx.last_frame_size.1,
        };

        ctx.turn_count = ctx.turn_count.saturating_add(1);
        let mut turn_perf = TurnPerfAcc::start(ctx.turn_count);
        let (ev_tx, mut ev_rx) = mpsc::channel::<ModelEvent>(32);
        let transport = Arc::clone(&self.transport);
        let mut stream_handle =
            tokio::spawn(async move { transport.stream_turn(&turn_req, ev_tx).await });

        let mut flags = TurnExecFlags::default();
        let mut done_summary: Option<Option<String>> = None;

        while let Some(ev) = self
            .recv_model_event(&mut ev_rx, ctx, &mut stream_handle)
            .await
        {
            match ev {
                ModelEvent::ActionBatch { atoms, raw_macro } => {
                    turn_perf.note_action_batch();
                    if ctx.total_steps >= max_steps {
                        stream_handle.abort();
                        turn_perf.flush(ctx);
                        ctx.fail_and_emit(
                            AtomErrorCode::InternalError,
                            format!("reached max_steps ({max_steps}) without completion"),
                        )
                        .await;
                        return TurnOutcome::Terminated;
                    }
                    if !flags.actions_executed {
                        // Ignore stale frames published while the model was inferring.
                        snapshot_latest_frame_seq(frame_rx, &mut ctx.last_frame_seq);
                    }
                    flags.actions_executed = true;
                    if atoms.iter().any(|op| matches!(op, AtomOp::OsOpen { .. })) {
                        flags.has_os_open = true;
                    }
                    if atoms.iter().any(|op| !is_read_only_atom(op)) {
                        flags.has_mutating_op = true;
                    }
                    ctx.total_steps = ctx.total_steps.saturating_add(1);
                    let planned_json =
                        serde_json::to_string(&atoms).unwrap_or_else(|_| "[]".to_string());
                    session.append_turn(
                        "assistant",
                        format!("planned_batch step={}: {planned_json}", ctx.total_steps),
                    );
                    if !ctx
                        .emit(SseEvent::ActionPlanned {
                            step: ctx.total_steps,
                            atoms: atoms.clone(),
                            raw_macro,
                        })
                        .await
                    {
                        stream_handle.abort();
                        turn_perf.flush(ctx);
                        return TurnOutcome::Terminated;
                    }
                    if !self
                        .execute_planned_batch(atoms, session, ctx, &mut stream_handle)
                        .await
                    {
                        turn_perf.flush(ctx);
                        return TurnOutcome::Terminated;
                    }
                }
                ModelEvent::Usage {
                    prompt_tokens,
                    prompt_cache_hit_tokens,
                    completion_tokens,
                    reasoning_tokens,
                    ttft_ms,
                } => {
                    turn_perf.note_usage(
                        prompt_tokens,
                        prompt_cache_hit_tokens,
                        completion_tokens,
                        reasoning_tokens,
                        ttft_ms,
                    );
                    if !ctx
                        .emit(SseEvent::UsageUpdate {
                            prompt_tokens,
                            prompt_cache_hit_tokens,
                            completion_tokens,
                            ttft_ms,
                        })
                        .await
                    {
                        stream_handle.abort();
                        turn_perf.flush(ctx);
                        return TurnOutcome::Terminated;
                    }
                }
                ModelEvent::Done { summary } => {
                    turn_perf.done = true;
                    done_summary = Some(summary);
                }
            }
        }

        turn_perf.flush(ctx);
        if ctx.terminated {
            return TurnOutcome::Terminated;
        }
        self.finalize_turn(stream_handle, done_summary, flags, ctx)
            .await
    }

    async fn recv_model_event(
        &self,
        ev_rx: &mut mpsc::Receiver<ModelEvent>,
        ctx: &mut TaskContext<'_>,
        stream_handle: &mut StreamHandle,
    ) -> Option<ModelEvent> {
        tokio::select! {
            biased;
            _ = wait_cancelled(ctx.cancel_rx, ctx.sdk_cancel_rx) => {
                stream_handle.abort();
                ctx.cancel_and_emit().await;
                None
            }
            _ = tokio::time::sleep_until(ctx.deadline) => {
                stream_handle.abort();
                ctx.fail_and_emit(
                    AtomErrorCode::InternalError,
                    "task exceeded timeout_ms during model stream",
                )
                .await;
                None
            }
            maybe_ev = ev_rx.recv() => maybe_ev,
        }
    }

    async fn finalize_turn(
        &self,
        stream_handle: StreamHandle,
        done_summary: Option<Option<String>>,
        flags: TurnExecFlags,
        ctx: &mut TaskContext<'_>,
    ) -> TurnOutcome {
        match stream_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                ctx.fail_and_emit(AtomErrorCode::InternalError, err.to_string())
                    .await;
                return TurnOutcome::Terminated;
            }
            Err(join_err) => {
                ctx.fail_and_emit(
                    AtomErrorCode::InternalError,
                    format!("model stream task failed: {join_err}"),
                )
                .await;
                return TurnOutcome::Terminated;
            }
        }

        if let Some(summary) = done_summary {
            ctx.finish_terminal(SseEvent::TaskCompleted {
                reason: "model reported completion".to_string(),
                summary,
                total_steps: ctx.total_steps,
                total_elapsed_ms: ctx.elapsed_ms(),
            })
            .await;
            return TurnOutcome::Terminated;
        }
        TurnOutcome::Continue(flags)
    }

    async fn execute_planned_batch(
        &self,
        atoms: Vec<AtomOp>,
        session: &mut AppendOnlySession,
        ctx: &mut TaskContext<'_>,
        stream_handle: &mut StreamHandle,
    ) -> bool {
        if ctx.req.dry_run {
            if !emit_dry_run_receipts(&atoms, session, ctx).await {
                stream_handle.abort();
                return false;
            }
            return true;
        }

        let exec_start = Instant::now();
        let exec_result = tokio::select! {
            biased;
            _ = wait_cancelled(ctx.cancel_rx, ctx.sdk_cancel_rx) => {
                stream_handle.abort();
                ctx.cancel_and_emit().await;
                return false;
            }
            _ = tokio::time::sleep_until(ctx.deadline) => {
                stream_handle.abort();
                ctx.fail_and_emit(
                    AtomErrorCode::InternalError,
                    "task exceeded timeout_ms during atom execution",
                )
                .await;
                return false;
            }
            res = self.device.execute_atoms(atoms.clone()) => res,
        };

        if let Some(reason) = omni_fail_point_return!(
            "runtime::session::after_action_before_receipt",
            "simulated failure after action before receipt"
        ) {
            stream_handle.abort();
            ctx.fail_and_emit(AtomErrorCode::InternalError, reason)
                .await;
            return false;
        }

        let exec_ok = exec_result.is_ok();
        let exec_elapsed = u64::try_from(exec_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        ctx.trace_action_batch(&atoms, exec_elapsed, exec_ok);
        if !handle_batch_result(exec_result, &atoms, exec_elapsed, session, ctx).await {
            stream_handle.abort();
            return false;
        }
        if exec_ok && !append_scan_feedback(&atoms, session, ctx).await {
            stream_handle.abort();
            return false;
        }
        true
    }

    async fn observe_post_turn_delta(
        &self,
        frame_rx: &mut FrameReceiver,
        session: &mut AppendOnlySession,
        stagnation: &mut StagnationGuard,
        ctx: &mut TaskContext<'_>,
        has_os_open: bool,
    ) -> bool {
        let (settle_ms_cfg, coalesce_ms_cfg) = if has_os_open {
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
        let maybe_frame = wait_for_post_action_frame(
            frame_rx,
            &mut ctx.last_frame_seq,
            ctx.req.stream_config.diff_threshold,
            SettleWindows {
                settle: Duration::from_millis(settle_ms_cfg),
                coalesce: Duration::from_millis(coalesce_ms_cfg),
            },
            ctx.cancel_rx,
            ctx.sdk_cancel_rx,
            ctx.deadline,
        )
        .await;
        let settle_ms = u64::try_from(settle_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        match maybe_frame {
            FrameWaitOutcome::Ready(frame) => {
                ctx.trace_settle(settle_ms, "frame_ready", Some(frame.changed_ratio));
                ctx.last_frame_size = (frame.width.max(1), frame.height.max(1));
                let diff_threshold = ctx.req.stream_config.diff_threshold;
                let effective_ratio = if frame_has_visual_change(&frame, diff_threshold) {
                    frame.changed_ratio.max(diff_threshold + f32::EPSILON)
                } else {
                    frame.changed_ratio
                };
                if let Some(stagnated) =
                    stagnation.observe_step(effective_ratio, ctx.total_steps, ctx.elapsed_ms())
                {
                    ctx.finish_terminal(stagnated).await;
                    return false;
                }
                emit_frame_delta(ctx, session, &frame).await
            }
            FrameWaitOutcome::Cancelled => {
                ctx.trace_settle(settle_ms, "cancelled", None);
                ctx.cancel_and_emit().await;
                false
            }
            FrameWaitOutcome::Disconnected => {
                ctx.trace_settle(settle_ms, "disconnected", None);
                ctx.fail_and_emit(
                    AtomErrorCode::DeviceDisconnected,
                    "device video frame stream closed",
                )
                .await;
                false
            }
            FrameWaitOutcome::TimedOut => {
                ctx.trace_settle(settle_ms, "timeout_no_change", Some(0.0));
                if let Some(stagnated) =
                    stagnation.observe_step(0.0, ctx.total_steps, ctx.elapsed_ms())
                {
                    ctx.finish_terminal(stagnated).await;
                    return false;
                }
                session.append_turn("user", "post_action_observation: no_visual_change");
                true
            }
        }
    }
}
