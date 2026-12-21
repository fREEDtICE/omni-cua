//! Mid-task deterministic steering & interruption control plane (`Wave 7B`).
//!
//! Physically separates urgent interrupting commands (`SteerAmend`, `PreemptReset`) from
//! non-disruptive deferred commands (`AddSubgoal`, `Enqueue`) so non-disruptive requests
//! never abort an in-flight model stream or interrupt an executing atom batch.

use crate::device_node::FrameReceiver;
use crate::session_memory::{SessionPhase, WorkingMemoryGuard};
use crate::stagnation::StagnationGuard;
use crate::task_context::{TaskContext, emit_frame_delta};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::sync::watch;

/// Deterministic mid-task steering & interruption mode for interactive long sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerMode {
    /// Immediately abort in-flight model stream & emergency-stop held keys/pointers (`<50ms`),
    /// preserve conversation history (L2 Prefix KV Cache), append `user_steer`, reset stagnation,
    /// and replan in the same task stream.
    #[default]
    SteerAmend,
    /// Immediately abort in-flight model stream & emergency-stop held keys/pointers (`<50ms`),
    /// clear prior conversation entries/images/queues while keeping immutable `SealedPrefix`,
    /// refresh the latest frame, and pivot to the new goal in place.
    PreemptReset,
    /// Non-disruptive: let the current model turn and in-flight atom batch finish cleanly, then
    /// append the instruction as a co-active subgoal in the same session memory.
    AddSubgoal,
    /// Non-disruptive: let the active task complete cleanly and queue the new goal to run
    /// sequentially on the same session (`Continue` memory inheritance).
    Enqueue,
}

impl SteerMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SteerAmend => "steer_amend",
            Self::PreemptReset => "preempt_reset",
            Self::AddSubgoal => "add_subgoal",
            Self::Enqueue => "enqueue",
        }
    }
}

/// Request payload for `SessionBrain::steer` / `POST /v1/sessions/{id}/steer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerRequest {
    pub instruction: String,
    #[serde(default)]
    pub mode: SteerMode,
}

/// Acknowledgement payload returned by `SessionBrain::steer` / `POST /v1/sessions/{id}/steer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerResponse {
    pub accepted: bool,
    pub session_id: String,
    pub mode: SteerMode,
    pub phase: SessionPhase,
    pub pending_queue_len: usize,
}

/// Structured errors returned when rejecting an invalid or out-of-state steer request.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SteerError {
    #[error("steer instruction must not be empty")]
    EmptyInstruction,
    #[error("session has no active running task to steer; submit a task via /tasks instead")]
    NoActiveTask,
    #[error("session is permanently closed")]
    SessionClosed,
}

#[derive(Debug, Clone)]
pub(crate) struct UrgentSteerCommand {
    pub(crate) instruction: String,
    pub(crate) mode: SteerMode,
}

/// Synchronized dual-channel steer mailbox held inside `SessionBrain`.
///
/// Locked only in short synchronous critical sections — NEVER held across `.await`.
#[derive(Debug)]
pub(crate) struct SteerHub {
    active: bool,
    closed: bool,
    urgent_gen: u64,
    urgent_tx: watch::Sender<u64>,
    urgent_queue: VecDeque<UrgentSteerCommand>,
    deferred_subgoals: VecDeque<String>,
    pending_queue: VecDeque<String>,
}

impl SteerHub {
    pub(crate) fn new() -> Self {
        let (urgent_tx, _) = watch::channel(0u64);
        Self {
            active: false,
            closed: false,
            urgent_gen: 0,
            urgent_tx,
            urgent_queue: VecDeque::new(),
            deferred_subgoals: VecDeque::new(),
            pending_queue: VecDeque::new(),
        }
    }

    pub(crate) fn mark_closed(&mut self) {
        self.closed = true;
        self.active = false;
        self.urgent_queue.clear();
        self.deferred_subgoals.clear();
        self.pending_queue.clear();
    }

    pub(crate) fn deactivate(&mut self) {
        self.active = false;
        self.urgent_queue.clear();
        self.deferred_subgoals.clear();
        self.pending_queue.clear();
    }

    pub(crate) fn submit(&mut self, req: SteerRequest) -> Result<usize, SteerError> {
        let instruction = req.instruction.trim();
        if instruction.is_empty() {
            return Err(SteerError::EmptyInstruction);
        }
        if self.closed {
            return Err(SteerError::SessionClosed);
        }
        if !self.active {
            return Err(SteerError::NoActiveTask);
        }
        let owned = instruction.to_string();
        match req.mode {
            SteerMode::SteerAmend => {
                self.urgent_queue.push_back(UrgentSteerCommand {
                    instruction: owned,
                    mode: SteerMode::SteerAmend,
                });
                self.urgent_gen = self.urgent_gen.wrapping_add(1);
                let _ = self.urgent_tx.send(self.urgent_gen);
            }
            SteerMode::PreemptReset => {
                // Linearize PreemptReset atomically at submission time so pre-preempt queued/
                // deferred items are wiped immediately while post-preempt commands are preserved.
                self.urgent_queue.clear();
                self.deferred_subgoals.clear();
                self.pending_queue.clear();
                self.urgent_queue.push_back(UrgentSteerCommand {
                    instruction: owned,
                    mode: SteerMode::PreemptReset,
                });
                self.urgent_gen = self.urgent_gen.wrapping_add(1);
                let _ = self.urgent_tx.send(self.urgent_gen);
            }
            SteerMode::AddSubgoal => {
                self.deferred_subgoals.push_back(owned);
            }
            SteerMode::Enqueue => {
                self.pending_queue.push_back(owned);
            }
        }
        Ok(self.pending_queue.len())
    }

    pub(crate) fn has_urgent(&self) -> bool {
        !self.urgent_queue.is_empty()
    }

    pub(crate) fn drain_urgent(&mut self) -> Vec<UrgentSteerCommand> {
        self.urgent_queue.drain(..).collect()
    }

    pub(crate) fn drain_subgoals(&mut self) -> Vec<String> {
        self.deferred_subgoals.drain(..).collect()
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.pending_queue.len()
    }

    /// Single-lock atomic transition at `ModelEvent::Done`: claims the highest-priority pending
    /// work (`urgent` > `subgoals` > `enqueued`), or atomically sets `active = false` so no
    /// concurrent `steer()` can be accepted and then silently dropped during `finish_terminal()`.
    pub(crate) fn claim_done_transition(&mut self) -> DoneMailboxAction {
        if !self.urgent_queue.is_empty() {
            return DoneMailboxAction::HasUrgent;
        }
        if !self.deferred_subgoals.is_empty() {
            return DoneMailboxAction::Subgoals(self.deferred_subgoals.drain(..).collect());
        }
        if let Some(next_goal) = self.pending_queue.pop_front() {
            return DoneMailboxAction::Enqueued {
                next_goal,
                remaining: self.pending_queue.len(),
            };
        }
        self.active = false;
        DoneMailboxAction::DeactivatedEmpty
    }
}

pub(crate) enum DoneMailboxAction {
    HasUrgent,
    Subgoals(Vec<String>),
    Enqueued { next_goal: String, remaining: usize },
    DeactivatedEmpty,
}

/// Synchronously closes the steer mailbox before terminal `.await` cleanup so concurrent
/// `steer()` calls deterministically receive `Err(SteerError::NoActiveTask)`.
pub(crate) fn deactivate_steer_hub(hub: &Mutex<SteerHub>) {
    match hub.lock() {
        Ok(mut guard) => guard.deactivate(),
        Err(poisoned) => poisoned.into_inner().deactivate(),
    }
}

/// RAII guard activating `SteerHub` for the lifetime of a `run_task` invocation and clearing
/// any stale queued/deferred steer items on drop (including early cancellation or panic).
pub(crate) struct ActiveSteerGuard {
    hub: Arc<Mutex<SteerHub>>,
    pub(crate) urgent_rx: watch::Receiver<u64>,
}

impl ActiveSteerGuard {
    pub(crate) fn activate(hub: Arc<Mutex<SteerHub>>) -> Self {
        let urgent_rx = match hub.lock() {
            Ok(mut guard) => {
                if !guard.closed {
                    guard.active = true;
                }
                guard.urgent_queue.clear();
                guard.deferred_subgoals.clear();
                guard.pending_queue.clear();
                guard.urgent_tx.subscribe()
            }
            Err(poisoned) => {
                let guard = poisoned.into_inner();
                guard.urgent_tx.subscribe()
            }
        };
        Self { hub, urgent_rx }
    }

    pub(crate) fn hub(&self) -> &Mutex<SteerHub> {
        &self.hub
    }

    pub(crate) fn split_mut(&mut self) -> (&mut watch::Receiver<u64>, &Mutex<SteerHub>) {
        (&mut self.urgent_rx, &self.hub)
    }
}

impl Drop for ActiveSteerGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.hub.lock() {
            guard.active = false;
            guard.urgent_queue.clear();
            guard.deferred_subgoals.clear();
            guard.pending_queue.clear();
        }
    }
}

/// Cancellation-safe, lost-wakeup-free waiter that resolves ONLY when an urgent interrupting
/// steer (`SteerAmend` / `PreemptReset`) is queued. Never wakes on `AddSubgoal` or `Enqueue`.
pub(crate) async fn wait_urgent_steer(rx: &mut watch::Receiver<u64>, hub: &Mutex<SteerHub>) {
    loop {
        let has_urgent = match hub.lock() {
            Ok(guard) => guard.has_urgent(),
            Err(poisoned) => poisoned.into_inner().has_urgent(),
        };
        if has_urgent {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Context describing where an urgent steer interrupted execution.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UrgentInterrupt {
    pub(crate) interrupted_atoms: bool,
    pub(crate) stage: &'static str,
}

/// Applies all coalesced urgent steer commands (`SteerAmend` / `PreemptReset`), guaranteeing
/// `<50ms` `emergency_stop()`, `SealedPrefix` immutability, stagnation reset, double secret
/// redaction in status/ledger, and immediate current-frame visibility on stationary desktops.
pub(crate) async fn apply_urgent_steers(
    hub: &Mutex<SteerHub>,
    frame_rx: &mut FrameReceiver,
    mem: &mut WorkingMemoryGuard,
    stagnation: &mut StagnationGuard,
    ctx: &mut TaskContext<'_>,
    interrupt: UrgentInterrupt,
) -> bool {
    let UrgentInterrupt {
        interrupted_atoms,
        stage,
    } = interrupt;
    let cmds = match hub.lock() {
        Ok(mut guard) => guard.drain_urgent(),
        Err(poisoned) => poisoned.into_inner().drain_urgent(),
    };
    if cmds.is_empty() {
        return true;
    }

    // Belt-and-suspenders `<50ms` emergency stop before replanning so held keys never leak across
    // urgent steer or preempt transitions.
    let _ = ctx.device.emergency_stop().await;

    // If any command in the coalesced batch is `PreemptReset`, discard everything before the
    // last `PreemptReset` and apply from that reset forward.
    let last_preempt_idx = cmds.iter().rposition(|c| c.mode == SteerMode::PreemptReset);
    let mut need_current_frame = false;

    if let Some(preempt_idx) = last_preempt_idx {
        let current_pending = match hub.lock() {
            Ok(guard) => guard.pending_len(),
            Err(poisoned) => poisoned.into_inner().pending_len(),
        };
        let reset_cmd = &cmds[preempt_idx];
        mem.working_mut().reset_for_preempt();
        let safe_goal = ctx.redact(&reset_cmd.instruction);
        mem.working_mut()
            .append_turn("user", format!("goal: {}", reset_cmd.instruction));
        mem.working_mut()
            .push_ledger_note(format!("preempt_goal: {safe_goal}"));
        mem.set_active_goal(&safe_goal);
        mem.set_pending_queue_len(current_pending);
        ctx.trace(
            "steer_applied",
            json!({
                "mode": SteerMode::PreemptReset.as_str(),
                "stage": stage,
                "interrupted_atoms": interrupted_atoms,
            }),
        );
        need_current_frame = true;

        for amend in &cmds[(preempt_idx + 1)..] {
            apply_single_amend(amend, mem, ctx, false, stage);
        }
    } else {
        if interrupted_atoms {
            mem.working_mut().append_turn(
                "user",
                "action_interrupted: emergency_stop due to user_steer",
            );
            mem.working_mut()
                .push_ledger_note("action_interrupted: emergency_stop (steer_amend)");
        }
        for (idx, amend) in cmds.iter().enumerate() {
            apply_single_amend(amend, mem, ctx, interrupted_atoms && idx == 0, stage);
        }
    }

    stagnation.reset();
    if !refresh_frame_after_steer(frame_rx, mem, ctx, need_current_frame).await {
        return false;
    }
    mem.sync_status();
    true
}

fn apply_single_amend(
    cmd: &UrgentSteerCommand,
    mem: &mut WorkingMemoryGuard,
    ctx: &TaskContext<'_>,
    interrupted_atoms: bool,
    stage: &'static str,
) {
    let safe_inst = ctx.redact(&cmd.instruction);
    mem.working_mut().append_turn(
        "user",
        format!(
            "user_steer: {} (prioritize this updated user instruction over any conflicting prior goal)",
            cmd.instruction
        ),
    );
    mem.working_mut()
        .push_ledger_note(format!("steer: {safe_inst}"));
    mem.set_active_goal(&safe_inst);
    ctx.trace(
        "steer_applied",
        json!({
            "mode": SteerMode::SteerAmend.as_str(),
            "stage": stage,
            "interrupted_atoms": interrupted_atoms,
        }),
    );
}

/// Applies all non-disruptive `AddSubgoal` commands cleanly at a turn boundary without aborting
/// any in-flight model stream or atom batch. Returns the number of subgoals appended.
pub(crate) fn apply_deferred_subgoals(
    hub: &Mutex<SteerHub>,
    mem: &mut WorkingMemoryGuard,
    stagnation: &mut StagnationGuard,
    ctx: &TaskContext<'_>,
) -> usize {
    let subgoals = match hub.lock() {
        Ok(mut guard) => guard.drain_subgoals(),
        Err(poisoned) => poisoned.into_inner().drain_subgoals(),
    };
    if subgoals.is_empty() {
        return 0;
    }
    record_subgoals_into_memory(&subgoals, mem, stagnation, ctx);
    subgoals.len()
}

fn record_subgoals_into_memory(
    subgoals: &[String],
    mem: &mut WorkingMemoryGuard,
    stagnation: &mut StagnationGuard,
    ctx: &TaskContext<'_>,
) {
    for subgoal in subgoals {
        let safe_sub = ctx.redact(subgoal);
        mem.working_mut().append_turn(
            "user",
            format!(
                "user_subgoal: {subgoal} (co-active parallel subgoal; complete alongside the active goal without discarding prior progress)"
            ),
        );
        mem.working_mut()
            .push_ledger_note(format!("subgoal: {safe_sub}"));
        ctx.trace(
            "steer_applied",
            json!({
                "mode": SteerMode::AddSubgoal.as_str(),
                "stage": "turn_boundary",
            }),
        );
    }
    stagnation.reset();
    mem.sync_status();
}

/// Outcome of checking steer/subgoal/queue channels right before emitting `TaskCompleted`.
pub(crate) enum DoneRelayOutcome {
    UrgentSteer,
    ContinueLoop,
    EmitCompleted,
    Terminated,
}

/// Atomically decides whether urgent steers, deferred `AddSubgoal`s, or `Enqueue`d follow-up
/// goals keep the interactive session running, or commits terminal deactivation (`active = false`)
/// under a single lock so no accepted steer can be dropped during `finish_terminal()`.
pub(crate) async fn resolve_done_or_relay(
    hub: &Mutex<SteerHub>,
    done_summary: Option<&str>,
    frame_rx: &mut FrameReceiver,
    mem: &mut WorkingMemoryGuard,
    stagnation: &mut StagnationGuard,
    ctx: &mut TaskContext<'_>,
) -> DoneRelayOutcome {
    let action = match hub.lock() {
        Ok(mut guard) => guard.claim_done_transition(),
        Err(poisoned) => poisoned.into_inner().claim_done_transition(),
    };
    match action {
        DoneMailboxAction::HasUrgent => DoneRelayOutcome::UrgentSteer,
        DoneMailboxAction::DeactivatedEmpty => DoneRelayOutcome::EmitCompleted,
        DoneMailboxAction::Subgoals(subgoals) => {
            if let Some(summary) = done_summary {
                let clean = ctx.redact(summary);
                mem.working_mut()
                    .append_turn("user", format!("subtask_completed: {clean}"));
            }
            record_subgoals_into_memory(&subgoals, mem, stagnation, ctx);
            if !refresh_frame_after_steer(frame_rx, mem, ctx, false).await {
                return DoneRelayOutcome::Terminated;
            }
            mem.sync_status();
            DoneRelayOutcome::ContinueLoop
        }
        DoneMailboxAction::Enqueued {
            next_goal,
            remaining,
        } => {
            let safe_summary = ctx.redact(done_summary.unwrap_or("model reported completion"));
            mem.working_mut()
                .record_task_outcome("completed", &safe_summary);
            let safe_next = ctx.redact(&next_goal);
            mem.working_mut()
                .append_turn("user", format!("goal: {next_goal}"));
            mem.working_mut()
                .push_ledger_note(format!("queued_goal: {safe_next}"));
            mem.set_active_goal(&safe_next);
            mem.set_pending_queue_len(remaining);
            stagnation.reset();
            ctx.trace(
                "steer_applied",
                json!({
                    "mode": SteerMode::Enqueue.as_str(),
                    "stage": "task_relay",
                    "pending_queue_len": remaining,
                }),
            );
            if !refresh_frame_after_steer(frame_rx, mem, ctx, false).await {
                return DoneRelayOutcome::Terminated;
            }
            mem.sync_status();
            DoneRelayOutcome::ContinueLoop
        }
    }
}

pub(crate) fn has_pending_urgent(hub: &Mutex<SteerHub>) -> bool {
    match hub.lock() {
        Ok(guard) => guard.has_urgent(),
        Err(poisoned) => poisoned.into_inner().has_urgent(),
    }
}

async fn refresh_frame_after_steer(
    frame_rx: &mut FrameReceiver,
    mem: &mut WorkingMemoryGuard,
    ctx: &mut TaskContext<'_>,
    require_current_frame: bool,
) -> bool {
    let latest = frame_rx.borrow_and_update().clone();
    if let Some(frame) = latest
        && (require_current_frame || frame.frame_seq > ctx.last_frame_seq)
    {
        ctx.last_frame_seq = ctx.last_frame_seq.max(frame.frame_seq);
        ctx.last_frame_size = (frame.width.max(1), frame.height.max(1));
        return emit_frame_delta(ctx, mem.working_mut(), &frame).await;
    }
    true
}
