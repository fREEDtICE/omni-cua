//! All task mutations are conditional on the same run and revision. Slow work
//! observes a watch cursor and must check it again at the commit point.
use super::{id, storage::Store};
use crate::{
    SessionPhase, SteerError, SteerMode, SteerRequest, TaskRequest,
    planner::{Checklist, context::Answer},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Phase {
    Initializing,
    Running,
    Stopping,
    Finalizing,
    Terminated,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub(super) struct Usage {
    pub calls: u64,
    pub tokens: u64,
    pub steps: u32,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Task {
    pub task_id: String,
    pub instruction: String,
    pub goal_id: String,
    pub goal: String,
    pub revision: u64,
    pub amendments: Vec<String>,
    pub subgoals: VecDeque<String>,
    pub accepted: Vec<(String, String)>,
    pub checklist: Checklist,
    pub usage: Usage,
    pub timeout_ms: Option<u64>,
    #[serde(skip)]
    pub initiated: bool,
}

impl Task {
    pub fn new(goal: String, timeout_ms: Option<u64>, initiated: bool) -> Self {
        Self {
            task_id: id(),
            instruction: goal.clone(),
            goal_id: id(),
            goal,
            revision: 1,
            amendments: vec![],
            subgoals: VecDeque::new(),
            accepted: vec![],
            checklist: Checklist::default(),
            usage: Usage::default(),
            timeout_ms,
            initiated,
        }
    }
    pub fn intent(&self) -> String {
        super::storage::digest(self.goal.trim())
    }
    pub fn effective(&self) -> String {
        let mut goal = self.goal.clone();
        for amendment in &self.amendments {
            goal.push_str("\nuser_steer: ");
            goal.push_str(amendment)
        }
        goal
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub run_id: String,
    pub device: String,
    pub version: u64,
    pub(super) task: Task,
    // Keep provenance with the committed checklist across crash recovery.
    #[serde(default)]
    pub(super) restricted_items: std::collections::BTreeSet<u32>,
    pub(super) queue: VecDeque<Task>,
    pub results: Vec<Answer>,
    pub completed_tasks: u32,
    pub steps: u32,
    pub dry_run: bool,
    pub max_steps: Option<u32>,
    pub operations: Vec<String>,
}

pub(super) struct Run {
    pub state: Snapshot,
    pub phase: Phase,
    pub epoch: u64,
    pub next_request: u64,
    pub pending: Option<u64>,
    pub history: Vec<Answer>,
    pub progress: String,
    pub terminal: Option<omni_cua_protocol::SseEvent>,
    pub cancelled: bool,
    pub reset: u64,
    pub steers: Vec<&'static str>,
    pub failure: Option<&'static str>,
    pub signals: watch::Sender<u64>,
    pub cleanup: watch::Sender<Option<bool>>,
    pub permit: Option<u64>,
    started: Instant,
    pub store: Arc<Store>,
}

#[derive(Clone)]
pub(crate) struct Control(pub(super) Arc<Mutex<Run>>);

pub(super) enum Advance {
    Continue,
    Finish(Answer),
}

impl Control {
    pub(super) fn new(
        store: Arc<Store>,
        device: String,
        req: &TaskRequest,
        history: Vec<Answer>,
        resume: Option<Snapshot>,
        initiated: bool,
    ) -> Self {
        let mut state = resume.unwrap_or_else(|| Snapshot {
            run_id: id(),
            device,
            version: 0,
            task: Task::new(
                req.goal.clone(),
                (req.timeout_ms > 0).then_some(req.timeout_ms),
                initiated,
            ),
            restricted_items: Default::default(),
            queue: VecDeque::new(),
            results: vec![],
            completed_tasks: 0,
            steps: 0,
            dry_run: req.dry_run,
            max_steps: (req.max_steps > 0).then_some(req.max_steps),
            operations: vec![],
        });
        state.task.checklist.invalidate();
        Self(Arc::new(Mutex::new(Run {
            state,
            phase: Phase::Initializing,
            epoch: 0,
            next_request: 0,
            pending: None,
            history,
            progress: String::new(),
            terminal: None,
            cancelled: false,
            reset: 0,
            steers: vec![],
            failure: None,
            signals: watch::channel(0).0,
            cleanup: watch::channel(None).0,
            permit: None,
            started: Instant::now(),
            store,
        })))
    }
    pub(super) fn lock(&self) -> MutexGuard<'_, Run> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn stop(&self) {
        let mut run = self.lock();
        if run.open() {
            run.cancelled = true;
            run.stop();
        }
    }
    pub fn prepare_steer(
        &self,
        req: SteerRequest,
        timeout: Option<u64>,
    ) -> Result<impl FnOnce() -> Result<usize, SteerError> + Send + 'static + use<>, SteerError>
    {
        let text = req.instruction.trim().to_string();
        if text.is_empty() {
            return Err(SteerError::EmptyInstruction);
        }
        let (count, checkpoint) = {
            let mut r = self.lock();
            if !r.open() {
                return Err(SteerError::NoActiveTask);
            }
            match req.mode {
                SteerMode::Enqueue => r.state.queue.push_back(Task::new(text, timeout, false)),
                SteerMode::AddSubgoal => r.state.task.subgoals.push_back(text),
                SteerMode::SteerAmend => {
                    r.steers.push("steer_amend");
                    r.state.task.amendments.push(text);
                    r.state.task.revision += 1;
                    r.state.task.checklist.invalidate();
                    let progress = std::mem::take(&mut r.progress);
                    r.interrupt();
                    r.progress = progress;
                }
                SteerMode::PreemptReset => {
                    r.steers.push("preempt_reset");
                    r.history.clear();
                    r.state.queue.clear();
                    r.state.results.clear();
                    r.state.operations.clear();
                    r.state.restricted_items.clear();
                    r.state.task = Task::new(text, timeout, false);
                    r.started = Instant::now();
                    r.reset += 1;
                    r.interrupt();
                }
            }
            (r.state.queue.len(), r.checkpoint())
        };
        let control = self.clone();
        Ok(move || {
            // The store serializes writers and rejects stale versions. In particular
            // a slow steer cannot resurrect a finished or reset run.
            if checkpoint.save().is_err() {
                let mut r = control.lock();
                if r.open() {
                    r.failure = Some("cannot persist control");
                    r.stop()
                }
                return Err(SteerError::NoActiveTask);
            }
            Ok(count)
        })
    }
    pub async fn save(&self) -> Result<(), &'static str> {
        let cp = self.lock().checkpoint();
        tokio::task::spawn_blocking(move || cp.save())
            .await
            .map_err(|_| "checkpoint worker failed")?
    }
}

pub(super) struct Checkpoint(Arc<Store>, Snapshot, bool);
impl Checkpoint {
    fn save(self) -> Result<(), &'static str> {
        if self.0.writable() {
            self.0.save(&self.1, self.2)
        } else {
            Ok(())
        }
    }
}

impl Run {
    pub fn open(&self) -> bool {
        matches!(self.phase, Phase::Initializing | Phase::Running)
    }
    pub fn valid(&self, epoch: u64) -> bool {
        self.open() && epoch == self.epoch && self.remaining() != Some(Duration::ZERO)
    }
    pub fn remaining(&self) -> Option<Duration> {
        self.state.task.timeout_ms.map(|ms| {
            Duration::from_millis(ms.saturating_sub(self.state.task.usage.elapsed_ms))
                .saturating_sub(self.started.elapsed())
        })
    }
    pub fn checkpoint(&mut self) -> Checkpoint {
        self.state.version += 1;
        let mut snapshot = self.state.clone();
        snapshot.task.usage.elapsed_ms = snapshot
            .task
            .usage
            .elapsed_ms
            .saturating_add(self.started.elapsed().as_millis() as u64);
        Checkpoint(self.store.clone(), snapshot, self.open())
    }
    fn interrupt(&mut self) {
        self.epoch += 1;
        self.pending = None;
        self.progress.clear();
        self.signals.send_replace(self.epoch);
    }
    pub fn stop(&mut self) {
        self.phase = Phase::Stopping;
        self.state.queue.clear();
        self.state.task.subgoals.clear();
        self.interrupt();
    }
    pub fn request(&mut self, epoch: u64) -> Result<u64, &'static str> {
        if !self.valid(epoch) || self.pending.is_some() {
            return Err("stale request");
        }
        self.next_request += 1;
        self.pending = Some(self.next_request);
        self.state.task.usage.calls += 1;
        Ok(self.next_request)
    }
    pub fn consume(
        &mut self,
        epoch: u64,
        request: u64,
        checklist: Checklist,
    ) -> Result<(), &'static str> {
        if !self.valid(epoch) || self.pending != Some(request) {
            return Err("expired or consumed decision");
        }
        self.pending = None;
        self.state.task.checklist = checklist;
        Ok(())
    }
    pub fn advance(
        &mut self,
        epoch: u64,
        summary: String,
        completed: bool,
    ) -> Result<Advance, &'static str> {
        if !self.valid(epoch) {
            return Err("stale report");
        }
        let task = &mut self.state.task;
        let instruction = task.effective();
        if completed && let Some(next) = task.subgoals.pop_front() {
            task.accepted.push((instruction, summary));
            task.goal = next;
            task.goal_id = id();
            task.amendments.clear();
            task.revision = 1;
            task.checklist = Checklist::default();
            self.state.restricted_items.clear();
            self.epoch += 1;
            return Ok(Advance::Continue);
        }
        let answer = Answer {
            task_id: task.task_id.clone(),
            instruction: task
                .accepted
                .iter()
                .map(|(i, _)| i.clone())
                .chain([instruction])
                .collect::<Vec<_>>()
                .join("\n"),
            summary,
            completed,
        };
        self.state.results.push(answer.clone());
        if completed {
            self.state.completed_tasks += 1;
            if let Some(task) = self.state.queue.pop_front() {
                self.state.task = task;
                self.state.restricted_items.clear();
                self.state.operations.clear();
                self.started = Instant::now();
                self.epoch += 1;
                return Ok(Advance::Continue);
            }
        }
        self.state.queue.clear();
        self.phase = Phase::Finalizing;
        Ok(Advance::Finish(answer))
    }

    pub fn update_status(&self, status: &mut crate::SessionStatus) {
        status.phase = if self.phase == Phase::Terminated {
            SessionPhase::Idle
        } else {
            SessionPhase::Running
        };
        status.active_goal = self.open().then(|| self.state.task.effective());
        status.pending_queue_len = self.state.queue.len();
        status.completed_tasks = self.state.completed_tasks;
        status.history_entries = self.history.len();
        status.recent_ledger = self
            .history
            .iter()
            .rev()
            .take(4)
            .map(|a| {
                format!(
                    "{} {}",
                    a.task_id,
                    a.summary.chars().take(160).collect::<String>()
                )
            })
            .collect();
        if !self.progress.is_empty() {
            status.recent_ledger.push(self.progress.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::runtime::*;
    use crate::{SteerMode, planner::Checklist};
    use storage::Store;

    fn setup() -> (tempfile::TempDir, Control) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("private")).unwrap();
        let r = control(store);
        (dir, r)
    }
    fn control(store: Arc<Store>) -> Control {
        let req = serde_json::from_value(json!({"goal":"A"})).unwrap();
        Control::new(store, "device".into(), &req, vec![], None, false)
    }
    fn steer(c: &Control, mode: SteerMode, s: &str) {
        c.prepare_steer(
            SteerRequest {
                mode,
                instruction: s.to_owned(),
            },
            None,
        )
        .unwrap()()
        .unwrap();
    }
    mod persistence;
    fn operation(name: &str) -> Operation {
        Operation {
            operation_id: id(),
            device: "device".into(),
            application: None,
            object: storage::digest(name),
            semantic: false,
            intent: String::new(),
            message_only: false,
            at_ms: storage::now(),
            generation: id(),
            baseline: 1,
            submitted: 2,
            executed: 0,
            state: Outcome::Pending,
            business: true,
            confirmations: vec![],
            observations: vec![],
        }
    }

    #[test]
    fn stale_and_consumed_requests_are_single_use_even_before_next_inference() {
        let (_dir, c) = setup();
        let mut run = c.lock();
        let token = run.request(0).unwrap();
        run.consume(0, token, Checklist::default()).unwrap();
        assert!(run.consume(0, token, Checklist::default()).is_err());
        let token = run.request(0).unwrap();
        drop(run);
        steer(&c, SteerMode::SteerAmend, "change");
        assert!(c.lock().consume(0, token, Checklist::default()).is_err());
        c.stop();
        assert!(!c.lock().open());
        assert!(c.lock().advance(1, "late".into(), true).is_err());
        assert_eq!(c.lock().state.completed_tasks, 0);
    }

    mod amendment;

    #[test]
    fn operation_journal_survives_restarts_manual_conflict_and_snapshot_cleanup() {
        let (dir, c) = setup();
        let a = operation("private message");
        let b = operation("other recipient");
        let store = c.lock().store.clone();
        store.register(a.clone()).unwrap();
        store.register(b.clone()).unwrap();
        assert!(store.register(operation("private message")).is_err());
        drop((store, c));
        let path = dir.path().join("private");
        let store = Store::open(&path).unwrap();
        assert!(
            store
                .operations("device")
                .unwrap()
                .iter()
                .all(|o| o.state == Outcome::Unknown)
        );
        assert!(
            store
                .confirm("different", &a.operation_id, Outcome::Confirmed)
                .is_err()
        );
        for _ in 0..2 {
            let op = store
                .confirm("device", &a.operation_id, Outcome::Confirmed)
                .unwrap();
            assert_eq!(op.confirmations.len(), 1);
            assert_eq!(op.state, Outcome::Confirmed);
        }
        assert!(store.register(operation("private message")).is_err());
        store
            .confirm("device", &b.operation_id, Outcome::NotApplied)
            .unwrap();
        let op = store
            .update("device", &b.operation_id, |o| {
                o.executed = 1;
                o.evidence("server".into(), Outcome::Confirmed);
                Ok(())
            })
            .unwrap();
        assert_eq!(op.state, Outcome::Unknown);
        assert_eq!(op.executed, 1);
        drop(store);
        let store = Store::open(&path).unwrap();
        assert!(store.register(operation("other recipient")).is_err());
        assert!(store.register(operation("unrelated")).is_ok());
        let raw = std::fs::read_to_string(path.join("operations.json")).unwrap();
        assert!(!raw.contains("private message"));
        assert!(!raw.contains("other recipient"));
        drop(store);
        std::fs::write(path.join("operations.json"), "corrupt").unwrap();
        assert!(Store::open(&path).is_err());
        let degraded = Store::for_session(&path);
        assert!(!degraded.writable());
        assert!(degraded.register(operation("new")).is_err());
        assert!(degraded.operations("device").is_err());
        assert!(
            degraded
                .preferences(Some((true, Preference::Cancel)))
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(path.join("operations.json")).unwrap(),
            "corrupt"
        );
    }

    #[tokio::test]
    async fn confirmed_crash_restores_order_once_and_unknown_exit_never_resumes() {
        let (dir, c) = setup();
        let store = c.lock().store.clone();
        let path = dir.path().join("private");
        let run = c.lock().state.run_id.clone();
        steer(&c, SteerMode::AddSubgoal, "A2");
        steer(&c, SteerMode::Enqueue, "B");
        steer(&c, SteerMode::Enqueue, "C");
        c.save().await.unwrap();
        store.crash(&run).unwrap();
        drop((store, c));
        let store = Store::open(&path).unwrap();
        let s = store.recoveries("device").unwrap().pop().unwrap();
        assert!(store.recoveries("other").unwrap().is_empty());
        assert!(store.take("device", &run, s.version + 1, false).is_err());
        let s = store.take("device", &run, s.version, false).unwrap();
        assert!(store.take("device", &run, s.version, false).is_err());
        assert_eq!(s.task.goal, "A");
        assert_eq!(s.task.subgoals[0], "A2");
        assert_eq!(s.queue[0].goal, "B");
        assert_eq!(s.queue[1].goal, "C");
        let c = control(store.clone());
        c.save().await.unwrap();
        drop((store, c));
        let store = Store::open(&path).unwrap();
        assert!(store.recoveries("device").unwrap().is_empty());
    }

    #[tokio::test]
    async fn takeover_keeps_waiters_in_order_allows_only_new_initiated_task_and_cancels_current() {
        let (_dir, a) = setup();
        let store = a.lock().store.clone();
        let b = control(store.clone());
        let c = control(store.clone());
        let d = control(store);
        let gate = Gate::for_device(&id());
        let first = gate.acquire(Scope::Device, &a, None).await.unwrap();
        let mut second = std::pin::pin!(gate.acquire(Scope::Device, &b, None));
        let mut third = std::pin::pin!(gate.acquire(Scope::Device, &c, None));
        assert!(futures_util::FutureExt::now_or_never(&mut second).is_none());
        assert!(futures_util::FutureExt::now_or_never(&mut third).is_none());
        gate.input(Input::Movement);
        gate.input(Input::Injected);
        assert!(first.valid());
        let old = gate.permit();
        gate.input(Input::User { app: None });
        assert!(a.lock().cancelled);
        assert!(!first.valid());
        drop(first);
        assert!(futures_util::FutureExt::now_or_never(&mut second).is_none());
        assert!(futures_util::FutureExt::now_or_never(&mut third).is_none());
        assert!(
            futures_util::FutureExt::now_or_never(Box::pin(gate.acquire(
                Scope::Device,
                &d,
                Some(old)
            )))
            .is_none()
        );
        let deliberate = gate
            .acquire(Scope::Device, &d, Some(gate.permit()))
            .await
            .unwrap();
        drop(deliberate);
        assert!(futures_util::FutureExt::now_or_never(&mut second).is_none());
        gate.release();
        assert!(futures_util::FutureExt::now_or_never(&mut third).is_none());
        let second = second.await.unwrap();
        assert!(futures_util::FutureExt::now_or_never(&mut third).is_none());
        drop(second);
        assert!(third.await.unwrap().valid());
    }

    #[tokio::test]
    async fn parallel_apps_do_not_bypass_eligible_exclusive_and_cancel_only_affected_owner() {
        let (_dir, a) = setup();
        let store = a.lock().store.clone();
        let b = control(store.clone());
        let waiting = control(store.clone());
        let late = control(store);
        let gate = Gate::for_device(&id());
        let email = Scope::App("email".into());
        let web = Scope::App("web".into());
        let one = gate.acquire(email.clone(), &a, None).await.unwrap();
        let two = gate.acquire(web, &b, None).await.unwrap();
        assert!(
            futures_util::FutureExt::now_or_never(Box::pin(gate.acquire(
                email.clone(),
                &late,
                None
            )))
            .is_none()
        );
        {
            let mut vision = std::pin::pin!(gate.acquire(Scope::Device, &waiting, None));
            assert!(futures_util::FutureExt::now_or_never(&mut vision).is_none());
            assert!(
                futures_util::FutureExt::now_or_never(Box::pin(gate.acquire(
                    Scope::App("other".into()),
                    &late,
                    None
                )))
                .is_none()
            );
        }
        assert!(
            gate.acquire(Scope::App("other".into()), &late, None)
                .await
                .unwrap()
                .valid()
        );
        gate.input(Input::User {
            app: Some("email".into()),
        });
        assert!(!one.valid());
        assert!(two.valid());
        assert!(a.lock().cancelled);
        assert!(b.lock().open());
        drop(one);
        gate.release();
        let mut next = gate.acquire(email.clone(), &late, None).await.unwrap();
        next.dirty = true;
        drop(next);
        assert!(gate.acquire(email, &late, None).await.is_err());
        assert!(two.valid());
    }

    #[tokio::test]
    async fn disabling_recovery_consumes_old_prompts_but_not_operation_records() {
        let (_dir, c) = setup();
        let store = c.lock().store.clone();
        store.register(operation("pending")).unwrap();
        let d = control(store.clone());
        for r in [&c, &d] {
            r.save().await.unwrap();
            store.crash(&r.lock().state.run_id).unwrap();
        }
        let s = store.recoveries("device").unwrap();
        assert_eq!(s.len(), 2);
        store
            .take("device", &s[0].run_id, s[0].version, true)
            .unwrap();
        assert!(store.recoveries("device").unwrap().is_empty());
        store.preferences(Some((true, Preference::Manual))).unwrap();
        assert!(store.recoveries("device").unwrap().is_empty());
        assert_eq!(store.operations("device").unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cancellation_policy_is_scoped_and_a_retired_grant_cannot_kill_the_next_task() {
        let (_dir, a) = setup();
        let store = a.lock().store.clone();
        let b = control(store.clone());
        let c = control(store);
        let gate = Gate::for_device(&id());
        gate.preferences(Preference::Cancel, false);
        let active = gate
            .acquire(Scope::App("a".into()), &a, None)
            .await
            .unwrap();
        let other = gate
            .acquire(Scope::App("c".into()), &c, None)
            .await
            .unwrap();
        let mut waiting = std::pin::pin!(gate.acquire(Scope::Device, &b, None));
        assert!(futures_util::FutureExt::now_or_never(&mut waiting).is_none());
        steer(&a, SteerMode::Enqueue, "next");
        a.lock().advance(0, "done".into(), true).unwrap();
        gate.input(Input::User {
            app: Some("a".into()),
        });
        assert!(!active.valid());
        assert!(other.valid());
        assert!(a.lock().open());
        assert_eq!(a.lock().state.task.goal, "next");
        assert!(b.lock().cancelled);
        assert!(waiting.await.is_err());
        assert!(c.lock().open());
    }
    #[tokio::test]
    async fn crash_between_delivered_and_queued_tasks_retains_count_and_new_deadline() {
        let (_dir, a) = setup();
        let store = a.lock().store.clone();
        steer(&a, SteerMode::Enqueue, "B");
        steer(&a, SteerMode::Enqueue, "C");
        a.lock().advance(0, "saved A".into(), true).unwrap();
        a.save().await.unwrap();
        store.crash(&a.lock().state.run_id).unwrap();
        let s = store.recoveries("device").unwrap().pop().unwrap();
        assert_eq!(s.completed_tasks, 1);
        assert_eq!(s.results[0].summary, "saved A");
        assert_eq!(s.task.goal, "B");
        assert_eq!(s.queue[0].goal, "C");
        assert_eq!(s.task.usage.calls, 0);
        assert_eq!(s.queue[0].usage.elapsed_ms, 0);
    }
    #[test]
    fn pending_writes_in_distinct_isolated_apps_do_not_conflict() {
        let (_dir, c) = setup();
        let store = c.lock().store.clone();
        let app_op = |app: &str| {
            let mut op = operation("text");
            op.business = false;
            op.application = Scope::App(app.into()).application();
            op
        };
        store.register(app_op("editor")).unwrap();
        store.register(app_op("browser")).unwrap();
        assert!(store.register(app_op("editor")).is_err());
        assert!(store.register(operation("device exclusive")).is_err());
    }

    #[test]
    fn protected_object_must_be_exclusive_even_across_isolated_apps() {
        let (_dir, c) = setup();
        let store = c.lock().store.clone();
        let mut a = operation("shared order");
        a.application = Scope::App("editor".into()).application();
        let mut b = operation("shared order");
        b.application = Scope::App("browser".into()).application();
        store.register(a.clone()).unwrap();
        assert!(store.register(b.clone()).is_err());
        store
            .update("device", &a.operation_id, |o| {
                o.state = Outcome::Unknown;
                Ok(())
            })
            .unwrap();
        assert!(store.register(b).is_err());
    }
}
