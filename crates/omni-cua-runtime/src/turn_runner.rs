//! Single-turn model streaming, execute-while-streaming atom batch execution, and
//! steer/subgoal/queue turn finalization helpers extracted from `SessionBrain`.

use crate::device_node::FrameReceiver;
use crate::frame_wait::{snapshot_latest_frame_seq, wait_cancelled, wait_disconnected};
use crate::playbook::Correction;
use crate::session_memory::WorkingMemoryGuard;
use crate::stagnation::StagnationGuard;
use crate::steer::{ActiveSteerGuard, DoneRelayOutcome, resolve_done_or_relay, wait_urgent_steer};
use crate::task_context::{
    PixelInterrupt, TaskContext, TurnPerfAcc, append_scan_feedback, emit_dry_run_receipts,
    handle_batch_result, is_read_only_atom, prepare_turn_request,
};
use omni_cua_capture::EncodedFrameImage;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_model::{ActionFormat, ModelEvent, ModelTransport};
use omni_cua_protocol::{AtomErrorCode, AtomOp, FramePacket, OpenTarget, SseEvent};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

pub(crate) type StreamHandle =
    tokio::task::JoinHandle<Result<(), omni_cua_model::ModelTransportError>>;

#[derive(Default)]
pub(crate) struct TurnExecFlags {
    pub(crate) actions_executed: bool,
    /// Successful device commands in this response, independent of task steps and atom count.
    pub(crate) playbook_executed: u32,
    pub(crate) observe: bool,
    pub(crate) decision: Option<TurnDecision>,
    pub(crate) has_os_open: bool,
    pub(crate) opened_app_id: Option<Option<String>>,
    pub(crate) has_mutating_op: bool,
}

pub(crate) enum TurnDecision {
    Complete(Option<String>),
    Stagnated(String),
    Correct(Correction),
}

pub(crate) enum TurnOutcome {
    Continue(TurnExecFlags),
    RelayContinue,
    UrgentSteer {
        interrupted_atoms: bool,
        stage: &'static str,
    },
    Terminated,
}

enum ModelRecvOutcome {
    Event(ModelEvent),
    StreamClosed,
    UrgentSteer,
    Terminated,
}

enum BatchExecOutcome {
    Succeeded,
    RecoverableFailure,
    UrgentSteer,
    Terminated,
}

/// Bundles mutable per-loop references for clean single-turn execution without argument sprawl.
pub(crate) struct TurnRuntime<'a, 'b> {
    pub(crate) frame_rx: &'a mut FrameReceiver,
    pub(crate) mem: &'a mut WorkingMemoryGuard,
    pub(crate) steer: &'a mut ActiveSteerGuard,
    pub(crate) stagnation: &'a mut StagnationGuard,
    pub(crate) ctx: &'a mut TaskContext<'b>,
}

impl TurnRuntime<'_, '_> {
    // Pin the exact bytes before reporting a frame number. The device image
    // ring may advance while other read-only calls in the group run.
    pub(crate) async fn newer_screen(
        &mut self,
        delivered: Option<u64>,
    ) -> Result<Option<(FramePacket, EncodedFrameImage)>, TurnOutcome> {
        if self.frame_rx.has_changed().is_err() {
            self.ctx.video_disconnected().await;
            return Err(TurnOutcome::Terminated);
        }
        let latest = self.frame_rx.borrow().clone();
        let Some(frame) = latest.filter(|f| Some(f.frame_seq) > delivered) else {
            return Ok(None);
        };
        let device = self.ctx.device;
        let image = crate::tool_dispatch::query(self, async {
            Ok(device.latest_frame_image(frame.frame_seq).await)
        })
        .await?;
        let Some(image) = image.filter(|img| !img.bytes.is_empty()) else {
            self.ctx
                .fail_and_emit(AtomErrorCode::InternalError, "missing latest screen image")
                .await;
            return Err(TurnOutcome::Terminated);
        };
        Ok(Some((frame, image)))
    }

    pub(crate) async fn deliver_screen(
        &mut self,
        (frame, image): (FramePacket, EncodedFrameImage),
    ) -> Result<(), TurnOutcome> {
        let reset_streak = self.stagnation.consecutive_stagnant() > 0
            && !self
                .ctx
                .repeated_pixels(self.steer, self.mem.working_mut(), &frame, &image)
                .await
                .map_err(|interrupt| match interrupt {
                    PixelInterrupt::UrgentSteer => TurnOutcome::UrgentSteer {
                        interrupted_atoms: false,
                        stage: "screen_comparison",
                    },
                    PixelInterrupt::Terminated => TurnOutcome::Terminated,
                })?;
        if !crate::task_context::emit_frame_with_image(
            self.ctx,
            self.mem.working_mut(),
            &frame,
            Some(image),
            None,
        )
        .await
        {
            return Err(TurnOutcome::Terminated);
        }
        self.ctx.completion.observation_status = Some("screen_query");
        if frame.frame_seq > self.ctx.last_frame_seq {
            self.ctx.last_frame_seq = frame.frame_seq;
            if reset_streak {
                self.stagnation.reset();
            }
        }
        self.mem.sync_status();
        Ok(())
    }
}

fn start_model_stream(
    transport: Arc<dyn ModelTransport>,
    request: Arc<omni_cua_model::ModelTurnRequest>,
    ctx: &TaskContext<'_>,
) -> (StreamHandle, mpsc::Receiver<ModelEvent>) {
    let (tx, rx) = mpsc::channel(32);
    let dir = ctx.diagnostics.as_ref().map(|d| d.turn(ctx.turn_count));
    let handle = tokio::spawn(omni_cua_model::diagnostics::TaskTrace::scope(
        dir,
        async move { transport.stream_turn(&request, tx).await },
    ));
    (handle, rx)
}

pub(crate) async fn run_single_turn(
    transport: &Arc<dyn ModelTransport>,
    rt: &mut TurnRuntime<'_, '_>,
    max_steps: u32,
) -> TurnOutcome {
    if rt.frame_rx.has_changed().is_err() {
        rt.ctx.video_disconnected().await;
        return TurnOutcome::Terminated;
    }
    let Some((turn_req, sent_snapshot)) = prepare_turn_request(
        rt.mem,
        rt.ctx,
        transport.config().coord_space,
        transport.action_format() != ActionFormat::Json,
    )
    .await
    else {
        return TurnOutcome::Terminated;
    };

    let correction_after = rt.ctx.tools.correction_after.take();
    rt.ctx.turn_count = rt.ctx.turn_count.saturating_add(1);
    let turn = rt.ctx.turn_count;
    let mut turn_perf = TurnPerfAcc::start(turn);
    let proposal = rt.ctx.completion.snapshot(&turn_req);
    let snapshot = Arc::new(turn_req);
    let (mut stream_handle, mut ev_rx) =
        start_model_stream(Arc::clone(transport), Arc::clone(&snapshot), rt.ctx);
    rt.ctx.model_abort = Some(stream_handle.abort_handle());

    let mut flags = TurnExecFlags::default();

    loop {
        let ev = match recv_model_event(&mut ev_rx, rt, &mut stream_handle, &mut flags).await {
            ModelRecvOutcome::Event(ev) => ev,
            ModelRecvOutcome::StreamClosed => break,
            ModelRecvOutcome::UrgentSteer => {
                turn_perf.flush(rt.ctx);
                return TurnOutcome::UrgentSteer {
                    interrupted_atoms: false,
                    stage: "model_stream",
                };
            }
            ModelRecvOutcome::Terminated => {
                turn_perf.flush(rt.ctx);
                return TurnOutcome::Terminated;
            }
        };
        // The first decision seals this turn. Drain usage and transport errors,
        // but never plan another operation or replace the decision.
        if flags.decision.is_some() && !matches!(ev, ModelEvent::Usage { .. }) {
            rt.ctx
                .trace("ignored_after_decision", serde_json::json!({"turn":turn}));
            continue;
        }
        match ev {
            ModelEvent::ActionBatch { atoms, raw_macro } => {
                turn_perf.note_action_batch();
                if let Some(outcome) = handle_action_batch_event(
                    atoms,
                    raw_macro,
                    max_steps,
                    &mut flags,
                    rt,
                    &mut stream_handle,
                )
                .await
                {
                    turn_perf.flush(rt.ctx);
                    return outcome;
                }
            }
            ModelEvent::AssistantDelta(_)
            | ModelEvent::ToolCalls { .. }
            | ModelEvent::CommandLine(_) => {
                if let Err(outcome) = crate::tool_dispatch::dispatch(
                    ev,
                    max_steps,
                    &mut flags,
                    rt,
                    &mut stream_handle,
                    &mut turn_perf,
                    &proposal,
                )
                .await
                {
                    stream_handle.abort();
                    turn_perf.flush(rt.ctx);
                    return outcome;
                }
                if flags.observe {
                    ev_rx.close();
                    stream_handle.abort();
                }
            }
            ModelEvent::Usage {
                prompt_tokens,
                prompt_cache_hit_tokens,
                completion_tokens,
                reasoning_tokens,
                ttft_ms,
            } => {
                rt.mem
                    .working_mut()
                    .note_upstream_usage(prompt_tokens, sent_snapshot);
                rt.mem.sync_status();
                turn_perf.note_usage(
                    prompt_tokens,
                    prompt_cache_hit_tokens,
                    completion_tokens,
                    reasoning_tokens,
                    ttft_ms,
                );
                if !rt
                    .ctx
                    .emit(SseEvent::UsageUpdate {
                        prompt_tokens,
                        prompt_cache_hit_tokens,
                        completion_tokens,
                        ttft_ms,
                    })
                    .await
                {
                    stream_handle.abort();
                    turn_perf.flush(rt.ctx);
                    return TurnOutcome::Terminated;
                }
            }
            ModelEvent::Stagnated { reason } => {
                flags.decision = Some(TurnDecision::Stagnated(reason));
            }
            ModelEvent::Done { summary } => {
                flags.decision = Some(TurnDecision::Complete(summary));
            }
        }
        turn_perf.done = matches!(
            flags.decision,
            Some(TurnDecision::Complete(_) | TurnDecision::Stagnated(_))
        );
    }

    turn_perf.flush(rt.ctx);
    if rt.ctx.terminated {
        return TurnOutcome::Terminated;
    }
    finish_correction(rt, &flags, correction_after, sent_snapshot.max_seq);
    finalize_turn(flags, proposal, rt, transport.as_ref(), snapshot).await
}

fn finish_correction(
    rt: &mut TurnRuntime<'_, '_>,
    flags: &TurnExecFlags,
    correction_after: Option<u64>,
    sent_seq: u64,
) {
    // Keep every committed command and receipt since the first rejected turn
    // until the correction succeeds, even if a second correction is needed.
    if matches!(flags.decision, Some(TurnDecision::Correct(_))) {
        rt.ctx.tools.correction_after = correction_after.or(Some(sent_seq));
    } else if correction_after.is_some() {
        rt.mem
            .working_mut()
            .archive
            .note("resumed", rt.ctx.total_steps);
    }
}

pub(crate) async fn handle_action_batch_event(
    atoms: Vec<AtomOp>,
    raw_macro: Option<String>,
    max_steps: u32,
    flags: &mut TurnExecFlags,
    rt: &mut TurnRuntime<'_, '_>,
    stream_handle: &mut StreamHandle,
) -> Option<TurnOutcome> {
    if rt.frame_rx.has_changed().is_err() {
        stream_handle.abort();
        rt.ctx.video_disconnected().await;
        return Some(TurnOutcome::Terminated);
    }
    if rt.ctx.completion.evidence.read_only {
        stream_handle.abort();
        rt.ctx
            .fail_and_emit(
                AtomErrorCode::InternalError,
                "verification needs read-only evidence",
            )
            .await;
        return Some(TurnOutcome::Terminated);
    }
    if rt.ctx.total_steps >= max_steps {
        stream_handle.abort();
        rt.ctx
            .fail_and_emit(
                AtomErrorCode::InternalError,
                format!("reached max_steps ({max_steps}) without completion"),
            )
            .await;
        return Some(TurnOutcome::Terminated);
    }
    flags.actions_executed = true;
    let batch_open_hint = atoms.iter().rev().find_map(|op| match op {
        AtomOp::OsOpen {
            target: OpenTarget::AppId(id),
        } => Some(Some(id.clone())),
        AtomOp::OsOpen {
            target: OpenTarget::Url(_),
        } => Some(None),
        _ => None,
    });
    if batch_open_hint.is_some() {
        flags.has_os_open = true;
    }
    if atoms.iter().any(|op| !is_read_only_atom(op)) {
        flags.has_mutating_op = true;
    }
    rt.ctx.total_steps = rt.ctx.total_steps.saturating_add(1);
    if !rt
        .ctx
        .emit(SseEvent::ActionPlanned {
            step: rt.ctx.total_steps,
            atoms: atoms.clone(),
            raw_macro: raw_macro.clone(),
        })
        .await
    {
        stream_handle.abort();
        return Some(TurnOutcome::Terminated);
    }
    match execute_planned_batch(atoms, raw_macro, rt, stream_handle).await {
        BatchExecOutcome::Succeeded => {
            if let Some(hint) = batch_open_hint {
                flags.opened_app_id = Some(hint);
            }
            rt.mem.sync_status();
            None
        }
        BatchExecOutcome::RecoverableFailure => {
            rt.ctx.completion.failed_open = true;
            rt.mem.sync_status();
            None
        }
        BatchExecOutcome::UrgentSteer => Some(TurnOutcome::UrgentSteer {
            interrupted_atoms: true,
            stage: "atom_exec",
        }),
        BatchExecOutcome::Terminated => Some(TurnOutcome::Terminated),
    }
}

async fn recv_model_event(
    ev_rx: &mut mpsc::Receiver<ModelEvent>,
    rt: &mut TurnRuntime<'_, '_>,
    stream_handle: &mut StreamHandle,
    flags: &mut TurnExecFlags,
) -> ModelRecvOutcome {
    if flags.observe {
        // The producer has been cancelled. Keep usage already delivered to
        // the bounded channel, but never await or execute a stale record.
        while let Ok(event) = ev_rx.try_recv() {
            if matches!(event, ModelEvent::Usage { .. }) {
                return ModelRecvOutcome::Event(event);
            }
        }
        return ModelRecvOutcome::StreamClosed;
    }
    let ctx = &mut *rt.ctx;
    let (urgent_rx, steer_hub) = rt.steer.split_mut();
    // Dropping the last event sender does not guarantee the transport has
    // returned. Keep the join under the same cancellation and video guards.
    let next = async {
        if let Some(event) = ev_rx.recv().await {
            return Ok(ModelRecvOutcome::Event(event));
        }
        match (&mut *stream_handle).await {
            Ok(Ok(())) => Ok(ModelRecvOutcome::StreamClosed),
            Ok(Err(omni_cua_model::ModelTransportError::MissingPlaybookNewline))
                if matches!(flags.decision, None | Some(TurnDecision::Correct(_))) =>
            {
                flags
                    .decision
                    .get_or_insert(TurnDecision::Correct(Correction::MissingLf));
                Ok(ModelRecvOutcome::StreamClosed)
            }
            Ok(Err(err)) => Err(err.to_string()),
            Err(err) => Err(format!("model stream task failed: {err}")),
        }
    };
    tokio::select! {
        biased;
        _ = wait_cancelled(ctx.cancel_rx, ctx.sdk_cancel_rx) => {
            stream_handle.abort();
            ctx.cancel_and_emit().await;
            ModelRecvOutcome::Terminated
        }
        _ = wait_disconnected(rt.frame_rx) => {
            stream_handle.abort();
            ctx.video_disconnected().await;
            ModelRecvOutcome::Terminated
        }
        _ = tokio::time::sleep_until(ctx.deadline) => {
            stream_handle.abort();
            ctx.fail_and_emit(
                AtomErrorCode::InternalError,
                "task exceeded timeout_ms during model stream",
            )
            .await;
            ModelRecvOutcome::Terminated
        }
        _ = wait_urgent_steer(urgent_rx, steer_hub) => {
            stream_handle.abort();
            ModelRecvOutcome::UrgentSteer
        }
        outcome = next => match outcome {
            Ok(event) => event,
            Err(reason) => {
                ctx.fail_and_emit(AtomErrorCode::InternalError, reason).await;
                ModelRecvOutcome::Terminated
            }
        },
    }
}

async fn finalize_turn(
    mut flags: TurnExecFlags,
    proposal: crate::completion::Proposal,
    rt: &mut TurnRuntime<'_, '_>,
    transport: &dyn ModelTransport,
    snapshot: Arc<omni_cua_model::ModelTurnRequest>,
) -> TurnOutcome {
    let decision = flags.decision.take();
    if let Some(TurnDecision::Correct(issue)) = decision {
        if transport.action_format() != ActionFormat::Playbook {
            rt.ctx
                .fail_and_emit(AtomErrorCode::InternalError, "unexpected playbook command")
                .await;
            return TurnOutcome::Terminated;
        }
        return issue.request(rt, flags, proposal.image).await;
    }
    if decision.is_some() && flags.has_mutating_op && !rt.ctx.req.dry_run {
        rt.ctx.trace(
            "completion_deferred",
            serde_json::json!({"goal_revision":proposal.revision,"step":rt.ctx.total_steps}),
        );
        return TurnOutcome::Continue(flags);
    }
    if let Some(TurnDecision::Stagnated(reason)) = decision {
        {
            let mut hub = rt.steer.hub().lock().unwrap_or_else(|p| p.into_inner());
            if hub.has_urgent() {
                return TurnOutcome::UrgentSteer {
                    interrupted_atoms: false,
                    stage: "stagnation",
                };
            }
            hub.deactivate();
        }
        if rt.ctx.is_cancelled() {
            rt.ctx.cancel_and_emit().await;
            return TurnOutcome::Terminated;
        }
        if rt.frame_rx.has_changed().is_err() {
            rt.ctx.video_disconnected().await;
            return TurnOutcome::Terminated;
        }
        if tokio::time::Instant::now() >= rt.ctx.deadline {
            rt.ctx
                .fail_and_emit(AtomErrorCode::InternalError, "task exceeded timeout_ms")
                .await;
            return TurnOutcome::Terminated;
        }
        rt.ctx
            .finish_terminal(SseEvent::TaskStagnated {
                reason,
                total_steps: rt.ctx.total_steps,
                total_elapsed_ms: rt.ctx.elapsed_ms(),
            })
            .await;
        return TurnOutcome::Terminated;
    }
    if let Some(TurnDecision::Complete(mut summary)) = decision {
        let verdict = if transport.action_format() != ActionFormat::Json
            && !rt.ctx.req.dry_run
            && rt.ctx.completion.needs_visual_check()
        {
            let shared = (transport.action_format() == ActionFormat::Playbook)
                .then(|| Arc::unwrap_or_clone(snapshot));
            match crate::verification::verify(transport, rt, &proposal, shared).await {
                Ok(crate::verification::Decision::Verified(answer)) => {
                    summary = Some(answer);
                    Ok(())
                }
                Ok(crate::verification::Decision::Reconsider) => return TurnOutcome::RelayContinue,
                Err(reason) => Err(reason),
            }
        } else {
            crate::completion::readback(rt.ctx, rt.steer, rt.frame_rx).await
        };
        // A JSON claim has no independent review. Check its current observation
        // before the mailbox transition so a new frame can be reconsidered once.
        let current = rt.frame_rx.borrow().as_ref().map(|frame| frame.frame_seq);
        let verdict = verdict.and_then(|()| {
            rt.ctx
                .completion
                .validate(&proposal, &rt.ctx.active_display_id, current)
        });
        // Only a claim rejected before review may refresh. A stale review
        // must never reopen the actor without a valid verification decision.
        if verdict == Err(crate::completion::STALE_OBSERVATION)
            && !rt.ctx.req.dry_run
            && !rt.ctx.completion.evidence.attempted
            && rt.ctx.total_steps < rt.ctx.req.max_steps.max(1)
        {
            let update = match rt.newer_screen(proposal.image).await {
                Ok(update) => update,
                Err(outcome) => return outcome,
            };
            if let Some((frame, image)) = update
                && rt.ctx.completion.reserve_refresh(&rt.ctx.active_display_id)
            {
                rt.mem.working_mut().append_turn("user",
                    "completion_deferred: screen changed. Check the new image before deciding again.");
                return match rt.deliver_screen((frame, image)).await {
                    Ok(()) => TurnOutcome::RelayContinue,
                    Err(outcome) => outcome,
                };
            }
        }
        match resolve_done_or_relay(
            rt.steer.hub(),
            (proposal, verdict),
            summary.as_deref(),
            rt.frame_rx,
            rt.mem,
            rt.stagnation,
            rt.ctx,
        )
        .await
        {
            DoneRelayOutcome::UrgentSteer => {
                return TurnOutcome::UrgentSteer {
                    interrupted_atoms: false,
                    stage: "turn_done",
                };
            }
            DoneRelayOutcome::ContinueLoop => return TurnOutcome::RelayContinue,
            DoneRelayOutcome::Terminated => return TurnOutcome::Terminated,
            DoneRelayOutcome::EmitCompleted => {
                rt.ctx
                    .finish_terminal(SseEvent::TaskCompleted {
                        reason: "model reported completion".to_string(),
                        summary,
                        total_steps: rt.ctx.total_steps,
                        total_elapsed_ms: rt.ctx.elapsed_ms(),
                    })
                    .await;
                return TurnOutcome::Terminated;
            }
        }
    }
    TurnOutcome::Continue(flags)
}

async fn execute_planned_batch(
    atoms: Vec<AtomOp>,
    raw_macro: Option<String>,
    rt: &mut TurnRuntime<'_, '_>,
    stream_handle: &mut StreamHandle,
) -> BatchExecOutcome {
    let ctx = &mut *rt.ctx;
    let memory = rt.mem.working_mut();
    let steer = &mut *rt.steer;
    if ctx.req.dry_run {
        if !emit_dry_run_receipts(&atoms, memory, ctx).await {
            stream_handle.abort();
            return BatchExecOutcome::Terminated;
        }
        return BatchExecOutcome::Succeeded;
    }

    ctx.completion.begin_batch(&atoms);
    let exec_start = Instant::now();
    let (urgent_rx, steer_hub) = steer.split_mut();
    let cancellation = (ctx.cancel_rx.clone(), ctx.sdk_cancel_rx.clone());
    let exec_result = tokio::select! {
        biased;
        _ = wait_cancelled(ctx.cancel_rx, ctx.sdk_cancel_rx) => {
            stream_handle.abort();
            ctx.cancel_and_emit().await;
            return BatchExecOutcome::Terminated;
        }
        _ = wait_disconnected(rt.frame_rx) => {
            stream_handle.abort();
            ctx.video_disconnected().await;
            return BatchExecOutcome::Terminated;
        }
        _ = tokio::time::sleep_until(ctx.deadline) => {
            stream_handle.abort();
            ctx.fail_and_emit(
                AtomErrorCode::InternalError,
                "task exceeded timeout_ms during atom execution",
            )
            .await;
            return BatchExecOutcome::Terminated;
        }
        _ = wait_urgent_steer(urgent_rx, steer_hub) => {
            stream_handle.abort();
            ctx.completion.interrupted(&atoms);
            return BatchExecOutcome::UrgentSteer;
        }
        res = ctx.dispatch.execute(ctx.device, atoms.clone(), cancellation, || true) => res,
    };

    if let Some(reason) = omni_fail_point_return!(
        "runtime::session::after_action_before_receipt",
        "simulated failure after action before receipt"
    ) {
        stream_handle.abort();
        ctx.fail_and_emit(AtomErrorCode::InternalError, reason)
            .await;
        return BatchExecOutcome::Terminated;
    }

    let exec_ok = exec_result.is_ok();
    if atoms.iter().any(|op| !is_read_only_atom(op)) {
        // The acknowledgement is the start of the quiet window. An image that
        // arrived during execution may already contain the final result.
        snapshot_latest_frame_seq(rt.frame_rx, &mut ctx.last_frame_seq);
        if exec_ok {
            ctx.completion.record_visual_input(
                &atoms,
                ctx.last_frame_seq,
                memory.tool_feedback.is_some(),
            );
        }
    }
    let exec_elapsed = u64::try_from(exec_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    ctx.trace_action_batch(&atoms, exec_elapsed, exec_ok);
    if !handle_batch_result(
        exec_result,
        &atoms,
        raw_macro.as_deref(),
        exec_elapsed,
        memory,
        ctx,
    )
    .await
    {
        stream_handle.abort();
        return BatchExecOutcome::Terminated;
    }
    if exec_ok {
        ctx.completion.acknowledge(&atoms);
        if !append_scan_feedback(&atoms, memory, ctx).await {
            stream_handle.abort();
            return BatchExecOutcome::Terminated;
        }
        BatchExecOutcome::Succeeded
    } else {
        BatchExecOutcome::RecoverableFailure
    }
}
