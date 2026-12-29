mod managed;
use crate::device_node::{DeviceNode, DeviceNodeError, FrameReceiver};
use crate::display_switch::{
    FrameLoopOutcome, PostTurnPolicy, await_initial_changed_frame, observe_post_turn_delta,
};
use crate::frame_wait::{wait_cancelled, wait_single_cancel};
use crate::perf_trace::PerfTracer;
use crate::redact_secrets;
pub use crate::session_memory::TaskRequest;
use crate::session_memory::{
    SessionMemory, SessionPhase, SessionStatus, WorkingMemory, WorkingMemoryGuard,
};
use crate::stagnation::StagnationGuard;
use crate::steer::{
    ActiveSteerGuard, SteerError, SteerHub, SteerRequest, SteerResponse, UrgentInterrupt,
    apply_urgent_steers, deactivate_steer_hub, has_pending_urgent,
};
use crate::task_context::{
    TaskContext, TaskContextInit, handle_empty_model_turn, map_device_error, resolve_exact_secrets,
};
use crate::turn_runner::{TurnExecFlags, TurnOutcome, TurnRuntime, run_single_turn};
pub(crate) use managed::{Limits, Submission};
use omni_cua_action::ActionExecError;
use omni_cua_model::ModelTransport;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, AtomReceipt, DeployMode, DisplayInfo, ScanRequest, ScanResult, SseEvent,
};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{OwnedMutexGuard, mpsc, watch};

/// Single-trunk `SessionBrain` binding a `DeviceNode` and `ModelTransport` (`docs/01` §2.1).
pub struct SessionBrain {
    session_id: String,
    deploy_mode: DeployMode,
    device: Arc<dyn DeviceNode>,
    transport: Arc<dyn ModelTransport>,
    task_lock: Arc<tokio::sync::Mutex<()>>,
    active_cancels: Mutex<Vec<watch::Sender<bool>>>,
    closed_tx: watch::Sender<bool>,
    memory: Arc<Mutex<SessionMemory>>,
    steer_hub: Arc<Mutex<SteerHub>>,
    tracer: PerfTracer,
    auto_follow_display: bool,
    managed: Option<Arc<crate::runtime::Session>>,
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

impl SessionBrain {
    pub fn new(
        session_id: impl Into<String>,
        deploy_mode: DeployMode,
        device: Arc<dyn DeviceNode>,
        transport: Arc<dyn ModelTransport>,
    ) -> Self {
        let session_id = session_id.into();
        let memory = Arc::new(Mutex::new(SessionMemory::new(
            session_id.clone(),
            deploy_mode,
        )));
        Self {
            session_id,
            deploy_mode,
            device,
            transport,
            task_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_cancels: Mutex::new(Vec::new()),
            closed_tx: watch::channel(false).0,
            memory,
            steer_hub: Arc::new(Mutex::new(SteerHub::new())),
            tracer: PerfTracer::from_env(),
            auto_follow_display: true,
            managed: None,
        }
    }

    /// Overrides the session's performance tracer (useful for deterministic profiling/tests).
    pub fn with_perf_tracer(mut self, tracer: PerfTracer) -> Self {
        self.tracer = tracer;
        self
    }

    /// Configures whether `os_open` automatically hot-switches to a secondary display when the
    /// launched application opens outside the currently active display (defaults to `true`).
    pub fn with_auto_follow_display(mut self, enabled: bool) -> Self {
        self.auto_follow_display = enabled;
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

    /// Returns a lightweight, zero-image read-only status snapshot suitable for external
    /// control-plane routers and operational monitoring.
    pub fn status(&self) -> SessionStatus {
        let mut status = match self.memory.lock() {
            Ok(mem) => mem.status(),
            Err(poisoned) => poisoned.into_inner().status(),
        };
        if let Some(session) = &self.managed {
            if status.phase != SessionPhase::Closed {
                session.status(&mut status);
            }
            return status;
        }
        if status.phase == SessionPhase::Running {
            // Single source of truth: read live queue length directly from SteerHub (non-nested).
            status.pending_queue_len = match self.steer_hub.lock() {
                Ok(hub) => hub.pending_len(),
                Err(poisoned) => poisoned.into_inner().pending_len(),
            };
        }
        status
    }

    /// Submits a deterministic mid-task steering command (`SteerAmend`, `PreemptReset`,
    /// `AddSubgoal`, or `Enqueue`) to the currently running task.
    pub fn steer(&self, req: SteerRequest) -> Result<SteerResponse, SteerError> {
        if let Some(session) = &self.managed {
            return session.steer(req, &self.session_id, None);
        }
        let mode = req.mode;
        let pending_queue_len = match self.steer_hub.lock() {
            Ok(mut hub) => hub.submit(req)?,
            Err(poisoned) => poisoned.into_inner().submit(req)?,
        };
        let phase = match self.memory.lock() {
            Ok(mem) => mem.status().phase,
            Err(poisoned) => poisoned.into_inner().status().phase,
        };
        match phase {
            SessionPhase::Running => Ok(SteerResponse {
                accepted: true,
                session_id: self.session_id.clone(),
                mode,
                phase,
                pending_queue_len,
            }),
            SessionPhase::Idle => Err(SteerError::NoActiveTask),
            SessionPhase::Closed => Err(SteerError::SessionClosed),
        }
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

    pub async fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError> {
        if *self.closed_tx.borrow() {
            return Err(Self::session_closed_err());
        }
        let mut closed_rx = self.closed_tx.subscribe();
        tokio::select! {
            biased;
            _ = wait_single_cancel(&mut closed_rx) => Err(Self::session_closed_err()),
            res = self.device.list_displays() => res,
        }
    }

    pub(crate) async fn locate_app_display(
        &self,
        app_id: &str,
    ) -> Result<Option<String>, DeviceNodeError> {
        let mut closed_rx = self.closed_tx.subscribe();
        tokio::select! {
            biased;
            _=wait_single_cancel(&mut closed_rx)=>Err(Self::session_closed_err()),
            result=self.device.locate_app_display(Some(app_id))=>result,
        }
    }

    pub async fn select_display(&self, display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
        let _slot = if self.managed.is_some() {
            Some(
                self.try_acquire_task_slot()
                    .ok_or_else(|| DeviceNodeError::ScanFailed("display busy".into()))?,
            )
        } else {
            None
        };
        if *self.closed_tx.borrow() {
            return Err(Self::session_closed_err());
        }
        let mut closed_rx = self.closed_tx.subscribe();
        tokio::select! {
            biased;
            _ = wait_single_cancel(&mut closed_rx) => Err(Self::session_closed_err()),
            res = self.device.select_display(display_id) => res,
        }
    }

    pub async fn execute_atoms(
        &self,
        batch: Vec<AtomOp>,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        if *self.closed_tx.borrow() {
            return Err(Self::session_closed_err());
        }
        if self.managed.is_some() {
            return Err(DeviceNodeError::ScanFailed(
                "direct input disabled for managed sessions".into(),
            ));
        }
        // Direct HTTP, CLI and MCP writes share the same slot as managed tasks.
        // The managed loop already owns the slot and calls DeviceNode directly.
        let _slot = self.try_acquire_task_slot().ok_or_else(|| {
            DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: AtomErrorCode::Cancelled,
                message: "session already has active input".to_string(),
            })
        })?;
        let (_tx, mut cancel_rx) = self.create_cancel_channel();
        let _cancel_guard = ActiveCancelGuard {
            slot: &self.active_cancels,
        };
        let mut closed_rx = self.closed_tx.subscribe();
        tokio::select! {
            biased;
            _ = crate::frame_wait::wait_cancelled(&mut cancel_rx, &mut closed_rx) => {
                // Both stop and shutdown independently dispatch emergency_stop.
                Err(DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped))
            }
            res = self.device.execute_atoms(batch) => res,
        }
    }

    /// Signals cancellation to any running task (both HTTP `/tasks` and direct Rust SDK `run_task`)
    /// and immediately triggers `<50ms` `emergency_stop`.
    pub async fn stop(&self) -> Result<(), DeviceNodeError> {
        if let Some(session) = &self.managed {
            return session.stop().await;
        }
        deactivate_steer_hub(&self.steer_hub);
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
        if let Some(session) = &self.managed
            && let Some(control) = session.current()
        {
            control.stop()
        }
        if let Ok(mut hub) = self.steer_hub.lock() {
            hub.mark_closed();
        }
        if let Ok(mut mem) = self.memory.lock() {
            mem.mark_closed();
        }
        if let Ok(guard) = self.active_cancels.lock() {
            self.closed_tx.send_replace(true);
            for tx in guard.iter() {
                let _ = tx.send(true);
            }
        }
        if let Some(session) = &self.managed {
            let _ = session.stop().await;
        } else {
            let _ = self.device.emergency_stop().await;
        }
        if self.managed.is_some() && self.device.semantics().is_some() {
            self.device.close_managed_session().await;
        } else {
            self.device.shutdown().await;
        }
        crate::archive::flush().await;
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

    /// Atomically acquires the task slot, transitions status to `Running`, and activates the
    /// steer mailbox BEFORE spawning the task future — eliminating any spawn-scheduling race
    /// for immediate `POST /steer` or pipelined MCP `run_task(steer_mode)` calls.
    pub(crate) fn try_spawn_task(
        self: &Arc<Self>,
        submission: Submission,
        sse_tx: mpsc::Sender<SseEvent>,
    ) -> Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> {
        let task_slot = self.try_acquire_task_slot()?;
        if let Some(session) = &self.managed {
            let initiated = submission.user_initiated;
            let mut req = submission.managed();
            let control = session.begin(&mut req, None, initiated);
            let (tx, rx) = watch::channel(*self.closed_tx.borrow());
            return Some((tx, self.spawn_managed(task_slot, req, control, sse_tx, rx)));
        }
        let req = submission.task;
        let (cancel_tx, cancel_rx) = self.create_cancel_channel();
        let exact_secrets = resolve_exact_secrets(self.transport.config().api_key_env.as_deref());
        let refs: Vec<&str> = exact_secrets.iter().map(String::as_str).collect();
        let safe_goal = redact_secrets(&req.goal, &refs);
        let mem_guard = WorkingMemoryGuard::checkout(Arc::clone(&self.memory), &safe_goal);
        let steer_guard = ActiveSteerGuard::activate(Arc::clone(&self.steer_hub));
        let session = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let _slot = task_slot;
            session
                .run_task_with_guards(
                    req,
                    sse_tx,
                    cancel_rx,
                    exact_secrets,
                    mem_guard,
                    steer_guard,
                )
                .await;
        });
        Some((cancel_tx, handle))
    }

    /// Executes the single-trunk CUA loop, streaming `SseEvent`s into `sse_tx` with an explicit
    /// terminal-event guarantee and zero-stuck-keys cleanup on every exit path.
    pub async fn run_task(
        &self,
        req: TaskRequest,
        sse_tx: mpsc::Sender<SseEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) {
        let Some(_slot) = self.try_acquire_task_slot() else {
            let _ = sse_tx
                .send(SseEvent::TaskFailed {
                    reason: "session already has an active task".to_owned(),
                    error_code: Some(AtomErrorCode::InternalError),
                    total_steps: 0,
                    total_elapsed_ms: 0,
                })
                .await;
            return;
        };
        if let Some(session) = &self.managed {
            let mut req = req;
            let control = session.begin(&mut req, None, false);
            return self
                .join_managed(_slot, req, control, sse_tx, cancel_rx)
                .await;
        }
        let exact_secrets = resolve_exact_secrets(self.transport.config().api_key_env.as_deref());
        let refs: Vec<&str> = exact_secrets.iter().map(String::as_str).collect();
        let safe_goal = redact_secrets(&req.goal, &refs);
        let mem_guard = WorkingMemoryGuard::checkout(Arc::clone(&self.memory), &safe_goal);
        let steer_guard = ActiveSteerGuard::activate(Arc::clone(&self.steer_hub));
        self.run_task_with_guards(
            req,
            sse_tx,
            cancel_rx,
            exact_secrets,
            mem_guard,
            steer_guard,
        )
        .await;
    }

    async fn run_task_with_guards(
        &self,
        req: TaskRequest,
        sse_tx: mpsc::Sender<SseEvent>,
        mut cancel_rx: watch::Receiver<bool>,
        exact_secrets: Vec<String>,
        mut mem_guard: WorkingMemoryGuard,
        mut steer_guard: ActiveSteerGuard,
    ) {
        let (_sdk_tx, mut sdk_rx) = self.create_cancel_channel();
        let _cancel_guard = ActiveCancelGuard {
            slot: &self.active_cancels,
        };
        let request_timeout_ms =
            u64::try_from(self.transport.request_timeout().as_millis()).unwrap_or(u64::MAX);
        let mut ctx = TaskContext::new(
            TaskContextInit {
                session_id: &self.session_id,
                tracer: &self.tracer,
                req: &req,
                device: self.device.as_ref(),
                steer_hub: self.steer_hub.as_ref(),
                sse_tx: &sse_tx,
                context_config: self.transport.context_config(),
                request_timeout_ms,
                exact_secrets,
            },
            &mut cancel_rx,
            &mut sdk_rx,
        );

        let memory = mem_guard.working_mut();
        if req.context_mode == crate::ContextMode::Fresh {
            memory.reset_for_preempt();
        }
        if self.transport.action_format() == omni_cua_model::ActionFormat::Playbook {
            memory.archive.begin();
            memory.archive.note("task", 0);
        }
        self.run_task_loop(&mut ctx, &mut mem_guard, &mut steer_guard)
            .await;
        drop(steer_guard);
        // Belt-and-suspenders: guarantee ActiveState is clean even on early SSE client disconnect
        // (finish_terminal already ran emergency_stop when `ctx.terminated` is true).
        if !ctx.terminated {
            let _ = self.device.emergency_stop().await;
        }
        if let Some((outcome, detail)) = ctx.terminal_record.take() {
            mem_guard
                .working_mut()
                .record_task_outcome(outcome, &detail);
        }
        mem_guard
            .working_mut()
            .archive
            .note("finished", ctx.total_steps);
        drop(mem_guard);
    }

    async fn run_task_loop(
        &self,
        ctx: &mut TaskContext<'_>,
        mem: &mut WorkingMemoryGuard,
        steer: &mut ActiveSteerGuard,
    ) {
        let Some(mut frame_rx) = self.initialize_task(ctx, mem.working_mut()).await else {
            return;
        };
        mem.sync_status();

        let mut stagnation = StagnationGuard::new(ctx.req.max_stagnant_steps);
        let max_steps = ctx.req.max_steps.max(1);
        let mut need_initial_frame = true;
        let mut consecutive_empty_turns: u8 = 0;
        let mut total_empty_turns: u8 = 0;

        let mut final_observation = false;
        while (ctx.total_steps < max_steps || final_observation) && !ctx.terminated {
            final_observation = false;
            if ctx.is_cancelled() {
                ctx.cancel_and_emit().await;
                return;
            }
            if tokio::time::Instant::now() >= ctx.deadline {
                ctx.fail_and_emit(AtomErrorCode::InternalError, "task exceeded timeout_ms")
                    .await;
                return;
            }
            if has_pending_urgent(steer.hub()) {
                let interrupt = UrgentInterrupt {
                    interrupted_atoms: false,
                    stage: "loop_top",
                };
                if !handle_urgent_interrupt(
                    steer.hub(),
                    &mut frame_rx,
                    mem,
                    &mut stagnation,
                    ctx,
                    interrupt,
                )
                .await
                {
                    return;
                }
                need_initial_frame = need_initial_frame && mem.working_mut().turn_images.is_empty();
                consecutive_empty_turns = 0;
                continue;
            }

            if need_initial_frame {
                match await_initial_changed_frame(&mut frame_rx, mem.working_mut(), steer, ctx)
                    .await
                {
                    FrameLoopOutcome::Continue => {
                        need_initial_frame = false;
                        mem.sync_status();
                    }
                    FrameLoopOutcome::UrgentSteer => {
                        let interrupt = UrgentInterrupt {
                            interrupted_atoms: false,
                            stage: "initial_frame",
                        };
                        if !handle_urgent_interrupt(
                            steer.hub(),
                            &mut frame_rx,
                            mem,
                            &mut stagnation,
                            ctx,
                            interrupt,
                        )
                        .await
                        {
                            return;
                        }
                        need_initial_frame = mem.working_mut().turn_images.is_empty();
                        continue;
                    }
                    FrameLoopOutcome::Terminated => return,
                }
            }

            let mut rt = TurnRuntime {
                frame_rx: &mut frame_rx,
                mem,
                steer,
                stagnation: &mut stagnation,
                ctx,
            };
            match run_single_turn(&self.transport, &mut rt, max_steps).await {
                TurnOutcome::Terminated => return,
                TurnOutcome::RelayContinue => consecutive_empty_turns = 0,
                TurnOutcome::UrgentSteer {
                    interrupted_atoms,
                    stage,
                } => {
                    let interrupt = UrgentInterrupt {
                        interrupted_atoms,
                        stage,
                    };
                    if !handle_urgent_interrupt(
                        steer.hub(),
                        &mut frame_rx,
                        mem,
                        &mut stagnation,
                        ctx,
                        interrupt,
                    )
                    .await
                    {
                        return;
                    }
                    consecutive_empty_turns = 0;
                }
                TurnOutcome::Continue(flags) => {
                    let last_write = flags.has_mutating_op && rt.ctx.total_steps == max_steps;
                    if !self
                        .handle_turn_continue(
                            flags,
                            &mut consecutive_empty_turns,
                            &mut total_empty_turns,
                            &mut rt,
                        )
                        .await
                    {
                        return;
                    }
                    // One final decision with a fresh image or a readable result. The action handler still rejects
                    // every model batch once the original step budget is exhausted.
                    final_observation = last_write && !ctx.req.dry_run;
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

    async fn handle_turn_continue(
        &self,
        flags: TurnExecFlags,
        consecutive_empty_turns: &mut u8,
        total_empty_turns: &mut u8,
        rt: &mut TurnRuntime<'_, '_>,
    ) -> bool {
        if !flags.actions_executed {
            return handle_empty_model_turn(
                consecutive_empty_turns,
                total_empty_turns,
                rt.mem.working_mut(),
                rt.ctx,
            )
            .await;
        }
        *consecutive_empty_turns = 0;
        if flags.has_mutating_op {
            match observe_post_turn_delta(
                rt.frame_rx,
                rt.mem.working_mut(),
                rt.stagnation,
                rt.steer,
                rt.ctx,
                PostTurnPolicy {
                    has_os_open: flags.has_os_open,
                    opened_app_id: flags.opened_app_id.as_ref().map(|o| o.as_deref()),
                    auto_follow_display: self.auto_follow_display && !rt.ctx.req.dry_run,
                },
            )
            .await
            {
                FrameLoopOutcome::Continue => {}
                FrameLoopOutcome::UrgentSteer => {
                    let interrupt = UrgentInterrupt {
                        interrupted_atoms: false,
                        stage: "post_action_settle",
                    };
                    if !handle_urgent_interrupt(
                        rt.steer.hub(),
                        rt.frame_rx,
                        rt.mem,
                        rt.stagnation,
                        rt.ctx,
                        interrupt,
                    )
                    .await
                    {
                        return false;
                    }
                }
                FrameLoopOutcome::Terminated => return false,
            }
        }
        rt.mem.sync_status();
        true
    }

    async fn initialize_task(
        &self,
        ctx: &mut TaskContext<'_>,
        memory: &mut WorkingMemory,
    ) -> Option<FrameReceiver> {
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
            _ = tokio::time::sleep_until(ctx.deadline) => {
                ctx.fail_and_emit(AtomErrorCode::InternalError, "task exceeded timeout_ms during scan").await;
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
        ctx.active_display_id = scan.profile.display.id.clone();

        let format = self.transport.action_format();
        if let Err(err) =
            memory.ensure_session(self.transport.config().coord_space, format, &scan.profile)
        {
            ctx.fail_and_emit(AtomErrorCode::InternalError, err.to_string())
                .await;
            return None;
        }

        let sub_start = Instant::now();
        let sub_res = tokio::select! {
            biased;
            _ = wait_cancelled(ctx.cancel_rx, ctx.sdk_cancel_rx) => {
                ctx.cancel_and_emit().await;
                return None;
            }
            _ = tokio::time::sleep_until(ctx.deadline) => {
                ctx.fail_and_emit(AtomErrorCode::InternalError, "task exceeded timeout_ms during subscribe_frames").await;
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
        ctx.video = Some(frame_rx.clone());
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

        let goal = if format != omni_cua_model::ActionFormat::Json {
            ctx.req.goal.as_str()
        } else {
            ctx.req.goal.trim()
        };
        memory.append_turn("user", format!("goal: {goal}"));
        if format != omni_cua_model::ActionFormat::Json {
            memory.append_turn(
                "user",
                format!(
                    "active_display: {}",
                    serde_json::json!(scan.profile.display)
                ),
            );
        }
        memory.push_ledger_note(format!("goal: {}", ctx.redact(ctx.req.goal.trim())));
        if let Some(fg) = &scan.profile.foreground {
            memory.append_turn(
                "user",
                format!("foreground_update: {} ({})", fg.app_id, fg.title),
            );
        }
        Some(frame_rx)
    }
}

async fn handle_urgent_interrupt(
    hub: &Mutex<SteerHub>,
    frame_rx: &mut FrameReceiver,
    mem: &mut WorkingMemoryGuard,
    stagnation: &mut StagnationGuard,
    ctx: &mut TaskContext<'_>,
    interrupt: UrgentInterrupt,
) -> bool {
    if ctx.is_cancelled() {
        ctx.cancel_and_emit().await;
        return false;
    }
    apply_urgent_steers(hub, frame_rx, mem, stagnation, ctx, interrupt).await
}
