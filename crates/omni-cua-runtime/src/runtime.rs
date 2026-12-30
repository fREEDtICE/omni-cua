//! v2 task controller. The legacy wire contract remains independent of the
//! private planner/assignment protocols selected by the trusted role file.
mod access;
mod agent;
mod control;
mod decide;
mod device;
mod effects;
mod models;
mod observe;
mod storage;
mod trace;
pub use access::{Input, Preference, Scope};
use decide::{ax_reading, call_source, filter_history};
pub use device::{BusinessObject, EvidenceFact, Node, Region, SemanticDevice, SetValue, Tree};
#[cfg(target_os = "macos")]
pub(crate) use storage::desktop_identity;
pub use storage::{Operation, Outcome};
pub type InputHandler = std::sync::Arc<dyn Fn(Input) + Send + Sync>;

use crate::{
    ContextMode, DeviceNode, FrameReceiver, SessionPhase, SessionStatus, SteerError, SteerRequest,
    SteerResponse, TaskRequest, planner::context::Answer,
};
use access::{Gate, Lease};
pub(crate) use control::Control;
use control::{Phase, Snapshot};
use models::Models;
use observe::Evidence;
use omni_cua_protocol::{AtomErrorCode, DeployMode, SseEvent, StreamConfig};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn id() -> String {
    use std::hash::{BuildHasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(
        "{:016x}{serial:016x}",
        RandomState::new().hash_one((std::process::id(), storage::now(), serial))
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    Shared,
    Restricted,
}

pub(crate) struct Session {
    models: Models,
    node: Arc<dyn DeviceNode>,
    gate: Arc<Gate>,
    device: String,
    active: Mutex<Option<Control>>,
    initial_profile: std::sync::OnceLock<Value>,
    takeover: bool,
    idle: bool,
}

impl Session {
    pub fn configured(
        node: Arc<dyn DeviceNode>,
        path: &std::path::Path,
    ) -> Result<Self, &'static str> {
        let models = Models::load(path)?;
        let device = node.device_key();
        let gate = Gate::for_device(&device);
        if models.store.writable() {
            let (_, pref) = models.store.preferences(None)?;
            gate.preferences(pref, node.idle_detection());
        }
        let observer = gate.clone();
        let takeover = node.subscribe_input(Arc::new(move |event| observer.input(event)));
        Ok(Self {
            models,
            gate,
            device,
            active: Mutex::default(),
            initial_profile: Default::default(),
            takeover,
            idle: node.idle_detection(),
            node,
        })
    }
    pub async fn stop(&self) -> Result<(), crate::DeviceNodeError> {
        let Some(c) = self.current() else {
            return Ok(());
        };
        let mut done = c.lock().cleanup.subscribe();
        c.stop();
        if timeout(
            TIMEOUT + Duration::from_secs(1),
            done.wait_for(|v| v.is_some()),
        )
        .await
        .is_ok_and(|r| r.is_ok_and(|ok| *ok == Some(true)))
        {
            Ok(())
        } else {
            Err(crate::DeviceNodeError::ScanFailed(
                "device stop not confirmed".into(),
            ))
        }
    }
    pub fn status(&self, status: &mut SessionStatus) {
        if let Some(c) = lock(&self.active).as_ref() {
            c.lock().update_status(status);
        }
        if self.device.is_empty() {
            status
                .recent_ledger
                .push("Stable device identity unavailable; read only".into());
        }
        if !self.models.store.writable() {
            status
                .recent_ledger
                .push("Operation records unavailable; read only, recovery disabled".to_owned());
        }
        if !self.takeover {
            status
                .recent_ledger
                .push("Automatic takeover unavailable; use stop".to_owned())
        }
    }
    pub fn current(&self) -> Option<Control> {
        lock(&self.active).clone()
    }
    pub fn steer(
        &self,
        req: SteerRequest,
        session_id: &str,
        timeout: Option<u64>,
    ) -> Result<SteerResponse, SteerError> {
        self.prepare_steer(req, session_id, timeout)?()
    }
    pub fn prepare_steer(
        &self,
        mut req: SteerRequest,
        session_id: &str,
        timeout: Option<u64>,
    ) -> Result<
        impl FnOnce() -> Result<SteerResponse, SteerError> + Send + 'static + use<>,
        SteerError,
    > {
        let mode = req.mode;
        req.instruction = self.models.clean(&req.instruction);
        let persist = self
            .current()
            .ok_or(SteerError::NoActiveTask)?
            .prepare_steer(req, timeout)?;
        let session_id = session_id.to_owned();
        Ok(move || {
            Ok(SteerResponse {
                accepted: true,
                session_id,
                mode,
                phase: SessionPhase::Running,
                pending_queue_len: persist()?,
            })
        })
    }
    pub fn begin(
        &self,
        req: &mut TaskRequest,
        resume: Option<Snapshot>,
        initiated: bool,
    ) -> Control {
        req.goal = self.models.clean(&req.goal);
        let mut active = lock(&self.active);
        let history = if req.context_mode == ContextMode::Fresh || resume.is_some() {
            vec![]
        } else {
            active
                .as_ref()
                .map(|c| c.lock().history.clone())
                .unwrap_or_default()
        };
        let c = Control::new(
            self.models.store.clone(),
            self.device.clone(),
            req,
            history,
            resume,
            initiated,
        );
        c.lock().permit = initiated.then(|| self.gate.permit());
        *active = Some(c.clone());
        c
    }
}

pub(crate) struct Invocation<'a> {
    pub session_id: &'a str,
    pub deploy: DeployMode,
    pub request: TaskRequest,
    pub control: Control,
    pub sse: mpsc::Sender<SseEvent>,
    pub cancel: watch::Receiver<bool>,
}

struct Driver<'a> {
    trace: trace::Trace,
    session: &'a Session,
    node: &'a dyn DeviceNode,
    control: Control,
    sse: mpsc::Sender<SseEvent>,
    frames: Option<FrameReceiver>,
    epoch: u64,
    reset: u64,
    evidence: Evidence,
    profile: Value,
    live_profile: Value,
    lease: Option<Lease>,
    reservation: Option<String>,
    generation: Option<String>,
    assigned: Option<crate::planner::Agent>,
    pending_op: Option<(String, bool)>,
    revocation: Option<tokio::task::JoinHandle<bool>>,
    summary: Option<tokio::task::JoinHandle<Option<Tree>>>,
    permit: Option<u64>,
    feedback: Value,
    pairs: Vec<Value>,
    feedback_source: Source,
    intervention: bool,
    interrupted_ops: Vec<String>,
    errors: usize,
    repeats: usize,
    previous: Option<String>,
    threshold: usize,
    progress: observe::Progress,
    started: Instant,
}

enum Step {
    Next,
    Goal,
    End(Answer),
}
type Failure = &'static str;
const TIMEOUT: Duration = Duration::from_secs(3);
const CANCEL: Failure = "task cancelled";
const LIMIT: Failure = "task deadline exceeded";
const DISCONNECTED: Failure = "device disconnected";

async fn elapsed(d: Option<Duration>) {
    if let Some(d) = d {
        tokio::time::sleep(d).await
    } else {
        std::future::pending::<()>().await
    }
}

impl Session {
    pub async fn execute(&self, inv: Invocation<'_>) {
        let Invocation {
            session_id,
            deploy,
            request,
            control,
            sse,
            mut cancel,
        } = inv;
        let permit = control.lock().permit;
        let mut driver = Driver {
            trace: trace::Trace::open(&control, &self.models),
            session: self,
            node: self.node.as_ref(),
            control,
            sse,
            frames: None,
            epoch: 0,
            reset: 0,
            evidence: Evidence::default(),
            profile: Value::Null,
            live_profile: Value::Null,
            lease: None,
            reservation: None,
            generation: None,
            assigned: None,
            pending_op: None,
            revocation: None,
            summary: None,
            permit,
            feedback: Value::Null,
            pairs: vec![],
            feedback_source: Source::Shared,
            intervention: false,
            interrupted_ops: vec![],
            errors: 0,
            repeats: 0,
            previous: None,
            progress: Default::default(),
            threshold: request.max_stagnant_steps.max(1) as usize,
            started: Instant::now(),
        };
        let result = std::panic::AssertUnwindSafe(driver.drive(
            session_id,
            deploy,
            request.stream_config,
            &mut cancel,
        ));
        use futures_util::FutureExt;
        let outcome = match result.catch_unwind().await {
            Ok(done) => done,
            Err(_) => {
                let run = driver.control.lock().state.run_id.clone();
                let _ = self.models.store.crash(&run);
                Err("runtime interrupted")
            }
        };
        if let Err(reason) = &outcome {
            driver
                .trace
                .mark(json!({"event":"run_stopped","reason":reason}));
        }
        driver.finish(outcome).await;
    }

    pub fn restore(&self, run: &str, version: u64, disable: bool) -> Result<Snapshot, Failure> {
        self.models.store.take(&self.device, run, version, disable)
    }
    pub fn admin(&self) -> Administration<'_> {
        Administration(self)
    }
}

/// In-process only. The local account owning the private journal is the authority.
/// These controls are never exposed to models or a remote HTTP caller.
pub struct Administration<'a>(&'a Session);
impl std::fmt::Debug for Administration<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Administration")
    }
}
impl Administration<'_> {
    pub fn operations(&self) -> Result<Vec<Operation>, Failure> {
        self.0.models.store.operations(&self.0.device)
    }
    pub fn confirm(&self, id: &str, outcome: Outcome) -> Result<Operation, Failure> {
        self.0.models.store.confirm(&self.0.device, id, outcome)
    }
    pub fn preferences(&self, recovery: bool, policy: Preference) -> Result<(), Failure> {
        self.0.models.store.preferences(Some((recovery, policy)))?;
        self.0.gate.preferences(policy, self.0.idle);
        Ok(())
    }
    pub fn hand_back(&self) {
        self.0.gate.release()
    }
    pub fn recoveries(&self) -> Result<Value, Failure> {
        Ok(json!(self.0.models.store.recoveries(&self.0.device)?))
    }
    pub fn discard(&self, run: &str, version: u64, disable: bool) -> Result<(), Failure> {
        self.0
            .models
            .store
            .take(&self.0.device, run, version, disable)
            .map(|_| ())
    }
    pub fn results(&self) -> Value {
        self.0
            .current()
            .map_or(Value::Null, |c| json!(c.lock().state.results))
    }
    pub fn terminal(&self) -> Option<SseEvent> {
        self.0.current().and_then(|c| c.lock().terminal.clone())
    }
}

impl Driver<'_> {
    async fn drive(
        &mut self,
        session_id: &str,
        deploy: DeployMode,
        config: StreamConfig,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<Answer, Failure> {
        let mut signals = self.control.lock().signals.subscribe();
        loop {
            signals.borrow_and_update();
            let (duration, epoch, open) = {
                let run = self.control.lock();
                (run.remaining(), run.epoch, run.open())
            };
            if !open || *cancel.borrow() || self.sse.is_closed() {
                return Err(CANCEL);
            }
            if self.epoch != epoch {
                self.interrupted().await?;
                continue;
            }
            let frames = self.frames.clone();
            let sse = self.sse.clone();
            let step = tokio::select! {
                biased;
                _=crate::frame_wait::wait_single_cancel(cancel)=>return Err(CANCEL),
                _=sse.closed()=>return Err(CANCEL),
                _=signals.changed()=>{self.trace.mark(json!({"event":"control_changed"}));continue},
                _=elapsed(duration)=>return Err(LIMIT),
                _=async{if let Some(rx)=frames{crate::wait_disconnected(&rx).await}else{std::future::pending().await}}=>return Err(DISCONNECTED),
                result=async{
                    if self.frames.is_none(){self.init(session_id,deploy,&config).await}
                    else{self.decision().await}
                }=>result
            };
            match step {
                Ok(Step::Next) => {}
                Ok(Step::Goal) => {
                    self.deliver().await?;
                    self.release().await?;
                    self.reset_goal();
                    self.epoch = epoch + 1;
                    if !self.control.lock().state.task.initiated {
                        self.permit = None
                    }
                }
                Ok(Step::End(answer)) => {
                    self.deliver().await?;
                    return Ok(answer);
                }
                Err(_) if self.control.lock().epoch != epoch => continue,
                Err(e) => return Err(e),
            }
        }
    }

    async fn deliver(&mut self) -> Result<(), Failure> {
        self.control.save().await?;
        let mut r = self.control.lock();
        if let Some(answer) = r.state.results.last().cloned()
            && !r.history.iter().any(|a| a.task_id == answer.task_id)
        {
            r.history.push(answer);
        }
        Ok(())
    }
    async fn init(
        &mut self,
        session_id: &str,
        deploy: DeployMode,
        config: &StreamConfig,
    ) -> Result<Step, Failure> {
        self.control.save().await?;
        let node = self.node;
        let (rx, scan) = timeout(TIMEOUT, async {
            tokio::join!(
                node.subscribe_frames(config.clone()),
                node.scan(Default::default())
            )
        })
        .await
        .map_err(|_| "device startup timeout")?;
        let rx = rx.map_err(|_| "capture unavailable")?;
        let profile = self
            .session
            .models
            .redacted(scan.map_err(|_| "scan unavailable")?.profile)?;
        self.live_profile = json!({"os":profile.os,"display":profile.display,"default_browser":profile.default_browser});
        self.profile = self
            .session
            .initial_profile
            .get_or_init(|| self.live_profile.clone())
            .clone();
        self.evidence.window = profile
            .foreground
            .as_ref()
            .map(|w| (w.app_id.clone(), w.title.clone()));
        self.send(SseEvent::SessionReady {
            session_id: session_id.into(),
            device_profile: profile,
            deploy_mode: deploy,
        })
        .await?;
        let frame = timeout(TIMEOUT, observe::screen(node, &rx, None));
        let planner = &self.session.models.planner;
        use omni_cua_model::ModelTransport;
        let source = self.session.node.clone();
        let model = planner.config().model.clone();
        let mut ax = Box::pin(async move {
            timeout(
                TIMEOUT,
                observe::tree(source.as_ref(), &model, Region::ActiveWindow),
            )
            .await
            .ok()?
            .ok()
        });
        tokio::pin!(frame);
        let initial = tokio::select! {
            biased;
            result=&mut ax=>{self.evidence.summary=result;frame.await}
            result=&mut frame=>{self.summary=Some(tokio::spawn(ax));result}
        }
        .map_err(|_| "no valid first screenshot")??;
        let p = &initial.packet;
        self.send(SseEvent::FrameDelta {
            frame_seq: p.frame_seq,
            ts_ms: p.ts_ms,
            is_keyframe: p.is_keyframe,
            changed_ratio: p.changed_ratio,
            dirty_rects: p.dirty_rects.clone(),
        })
        .await?;
        self.trace
            .mark(json!({"event":"first_frame","frame_seq":initial.packet.frame_seq}));
        self.evidence.set_frame(initial);
        let mut r = self.control.lock();
        if !r.valid(self.epoch) {
            return Err("startup interrupted");
        }
        r.phase = Phase::Running;
        self.frames = Some(rx.clone());
        Ok(Step::Next)
    }

    async fn send(&self, event: SseEvent) -> Result<(), Failure> {
        let event = self.session.models.redacted(event)?;
        self.trace.sse(&event);
        timeout(TIMEOUT, self.sse.send(event))
            .await
            .map_err(|_| "event client stalled")?
            .map_err(|_| CANCEL)
    }
    fn cancel_summary(&mut self) {
        if let Some(job) = self.summary.take() {
            job.abort()
        }
    }
    fn reset_stagnation(&mut self) {
        self.cancel_summary();
        self.errors = 0;
        self.previous = None;
        self.repeats = 0;
        self.progress = Default::default();
    }
    fn reset_evidence(&mut self) {
        let mut ev = Evidence {
            counter: self.evidence.counter,
            window: self.evidence.window.take(),
            after: self.evidence.after,
            ..Default::default()
        };
        if let Some(frame) = self.evidence.image.take() {
            if self.evidence.frame_id.is_empty() {
                ev.image = Some(frame);
                ev.after = self.evidence.after;
            } else {
                ev.set_frame(frame)
            }
        }
        self.evidence = ev;
    }
    fn reset_goal(&mut self) {
        self.feedback = Value::Null;
        self.feedback_source = Source::Shared;
        self.intervention = false;
        self.interrupted_ops.clear();
        self.reset_stagnation();
        self.pairs.clear();
        self.reset_evidence();
    }
    fn amend_goal(&mut self) {
        self.reset_stagnation();
        self.reset_evidence();
    }
    fn has_restricted_history(&self) -> bool {
        !self.control.lock().state.restricted_items.is_empty()
            || self.feedback_source == Source::Restricted
            || self.pairs.iter().any(|pair| {
                pair["derived"] == true
                    || pair.get("call").is_some_and(|call| {
                        call_source(call, &pair["return"]) == Source::Restricted
                    })
            })
    }
    fn has_restricted_state(&self) -> bool {
        self.has_restricted_history()
            || self.evidence.delivered.iter().any(|r| r.starts_with("ax_"))
            || self.evidence.summary.is_some()
            || self.evidence.latest.iter().any(ax_reading)
    }
    fn ax_sharing_allowed(&self) -> bool {
        use omni_cua_model::ModelTransport;
        self.node.semantics().is_some_and(|semantics| {
            semantics.can_share_with_model(&self.session.models.planner.config().model)
        })
    }
    fn filter_for_planner(&mut self) -> bool {
        // Losing the semantic provider also withdraws access to prior results.
        if self.ax_sharing_allowed() || !self.has_restricted_state() {
            return false;
        }
        // The Planner may quote a prior reading while adding a condition.
        // Retain its ID, never its text or verdict after permission is lost.
        {
            let mut run = self.control.lock();
            for id in std::mem::take(&mut run.state.restricted_items) {
                if let Some(item) = run.state.task.checklist.items.get_mut(&id) {
                    item.description =
                        "Reassess restricted condition under current permissions".into();
                    item.status = crate::planner::Status::Unknown;
                    item.evidence_refs.clear();
                }
            }
        }
        filter_history(
            false,
            &mut self.pairs,
            &mut self.feedback,
            &mut self.feedback_source,
        );
        self.cancel_summary();
        self.evidence
            .delivered
            .retain(|reference| !reference.starts_with("ax_"));
        self.evidence.latest.retain(|value| !ax_reading(value));
        self.evidence.summary = None;
        self.evidence.ax_version = None;
        true
    }
    // The interruption itself is public even if no earlier result can be shared.
    fn planner_feedback(&self) -> Value {
        if !self.intervention {
            return self.feedback.clone();
        }
        const REASON: &str = "user intervention; recheck current evidence";
        match self.feedback.clone() {
            Value::Object(mut object) => {
                object.insert("reason".into(), json!(REASON));
                object.insert("interrupted".into(), json!(true));
                Value::Object(object)
            }
            Value::Null => json!({"reason": REASON, "interrupted": true}),
            other => json!({"reason": REASON, "interrupted": true, "previous": other}),
        }
    }
    // watch coalesces wakeups. Preserve the order of accepted controls
    // independently of how many times the task was scheduled.
    fn trace_steers(&self) {
        let steers = std::mem::take(&mut self.control.lock().steers);
        for trigger in steers {
            self.trace
                .mark(json!({"event":"steer_applied","trigger":trigger}));
        }
    }
    async fn interrupted(&mut self) -> Result<(), Failure> {
        let pending = self.pending_op.as_ref().map(|(id, _)| id.clone());
        self.revoke().await?;
        let (epoch, reset) = {
            let r = self.control.lock();
            (r.epoch, r.reset)
        };
        let retain = reset == self.reset;
        self.reset = reset;
        if !retain {
            self.release().await?;
        }
        if retain {
            self.amend_goal();
            if let Some(id) = pending {
                self.interrupted_ops.push(id);
            }
        } else {
            self.reset_goal();
        }
        self.intervention = true;
        self.trace_steers();
        self.epoch = epoch;
        if !retain {
            self.permit = None
        }
        Ok(())
    }

    async fn finish(&mut self, result: Result<Answer, Failure>) {
        {
            let mut r = self.control.lock();
            if r.open() {
                r.cancelled = result.as_ref().err() == Some(&CANCEL);
                r.stop()
            }
        }
        self.cancel_summary();
        let cleanup = match self.revoke().await {
            Ok(()) => self.release().await,
            Err(e) => Err(e),
        };
        self.control
            .lock()
            .cleanup
            .send_replace(Some(cleanup.is_ok()));
        self.lease = None;
        self.control.lock().phase = Phase::Finalizing;
        self.trace_steers();
        let saved = self.control.save().await;
        let warning = cleanup.and(saved).err();
        let unresolved = self.unresolved().unwrap_or(true);
        let terminal = {
            let mut r = self.control.lock();
            let total_steps = r.state.steps;
            let total_elapsed_ms = self.started.elapsed().as_millis() as u64;
            let mut suffix = warning.map(|e| format!("; {e}")).unwrap_or_default();
            if unresolved {
                suffix.push_str("; operation outcome unknown, verify before retrying");
            }
            if r.state.dry_run {
                suffix.push_str("; dry_run");
            }
            let event = if r.cancelled {
                SseEvent::TaskCancelled {
                    reason: format!("{CANCEL}{suffix}"),
                    total_steps,
                    total_elapsed_ms,
                }
            } else {
                match result {
                    Ok(answer) if !answer.completed => SseEvent::TaskStagnated {
                        reason: format!("{}{suffix}", answer.summary),
                        total_steps,
                        total_elapsed_ms,
                    },
                    Ok(answer) if warning.is_none() && !unresolved => SseEvent::TaskCompleted {
                        reason: format!("all goals verified{suffix}"),
                        summary: Some(answer.summary),
                        total_steps,
                        total_elapsed_ms,
                    },
                    other => {
                        let failure = r.failure.or(other.err());
                        let error_code = if failure == Some(DISCONNECTED) {
                            AtomErrorCode::DeviceDisconnected
                        } else {
                            AtomErrorCode::InternalError
                        };
                        SseEvent::TaskFailed {
                            reason: format!("{}{suffix}", failure.unwrap_or("cleanup failed")),
                            error_code: Some(error_code),
                            total_steps,
                            total_elapsed_ms,
                        }
                    }
                }
            };
            r.terminal = Some(event.clone());
            r.phase = Phase::Terminated;
            event
        };
        // Cleanup and the durable in-process result precede delivery. Never
        // turn a full channel into silent EOF or hold a device slot waiting
        // on a client. Only the single committed terminal can be pending.
        self.trace.sse(&terminal);
        if let Err(mpsc::error::TrySendError::Full(event)) = self.sse.try_send(terminal) {
            let tx = self.sse.clone();
            tokio::spawn(async move {
                let _ = tx.send(event).await;
            });
        }
    }
}
