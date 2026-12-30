//! One assignment owns its dynamic dialogue. Only bounded stage feedback and
//! original observations cross the boundary back to the Planner.
use super::{
    Driver, Failure, Operation, Outcome, Region, Scope, SetValue, TIMEOUT, Tree, decide::Turn, id,
    observe, storage,
};
use crate::model_protocol::Diagnostic;
use crate::{
    commands::{self, Plan},
    planner::{Agent, Dispatch, context::PlanningContext},
};
use omni_cua_model::ModelTransport;
use omni_cua_protocol::{AtomErrorCode, AtomOp, AtomReceipt, OpenTarget, SseEvent};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::time::timeout;

mod control;
#[cfg(test)]
mod independent;
#[cfg(test)]
pub(super) mod protocol_tests;
mod stream;
mod tools;
use control::{Control, record};

struct Assignment {
    derived: bool,
    dispatch: Dispatch,
    tree: Option<Tree>,
    pairs: Vec<Value>,
    calls: u64,
    records: Vec<Value>,
    sample: observe::Sample,
    positioning: bool,
    post_action: bool,
    started: Instant,
}

impl Driver<'_> {
    pub(super) async fn dispatch(
        &mut self,
        d: Dispatch,
        progress: &str,
        derived: bool,
    ) -> Result<Value, Failure> {
        if self.control.lock().state.dry_run {
            return Ok(json!({"error":"dry_run forbids writes"}));
        }
        if d.irreversible && !self.prerequisite(&d) {
            return Ok(json!({"error":"verified prerequisite evidence required"}));
        }
        let Some(model) = self.session.models.agent(self.node, d.agent) else {
            return Ok(json!({"error":"role unavailable or permission denied"}));
        };
        let scope = if d.agent == Agent::Ax {
            self.node
                .semantics()
                .and_then(|s| s.isolated_app())
                .map_or(Scope::Device, Scope::App)
        } else {
            Scope::Device
        };
        let app = scope.application();
        if self.operations()?.iter().any(|o| o.blocks(app.as_ref())) {
            return Ok(json!({"error":"unresolved operation; inspect before writing"}));
        }
        let new = self.lease.is_none();
        if new {
            self.lease = Some(
                self.session
                    .gate
                    .acquire(scope, &self.control, self.permit)
                    .await?,
            );
        }
        self.valid()?;
        self.grant(d.agent).await?;
        self.trace.mark(
            json!({"event":"assignment_start","role":d.agent,"assignment_id":self.generation}),
        );
        let limit = d
            .limits
            .as_ref()
            .map(|l| Duration::from_millis(l.timeout_ms));
        let mut assignment = Assignment {
            dispatch: d,
            derived,
            tree: None,
            pairs: vec![],
            records: vec![],
            calls: 0,
            sample: Default::default(),
            positioning: false,
            post_action: false,
            started: Instant::now(),
        };
        let mut report = tokio::select! {
            biased;
            _=super::elapsed(limit)=>json!({"status":if assignment.records.is_empty(){"blocked"}else{"partial"},"stop_reason":"timeout","reason":"assignment timeout"}),
            result=async{
                self.validate_grant(&assignment.dispatch,app.as_ref()).await?;
                self.progress(progress)?;
                assignment.run(self,model).await
            }=>match result{
                Ok(value)=>value,
                Err(diagnostic)=>{
                    let reason=diagnostic.message();
                    self.trace.mark(json!({"event":"assignment_error","reason":reason,"diagnostic":diagnostic}));
                    if diagnostic.stage == "runtime" && diagnostic.expected == "action limit reached" {
                        return Err(diagnostic.expected);
                    }
                    json!({"status":"blocked","reason":reason,"diagnostic":diagnostic,"stop_reason":"interrupted"})
                }
            }
        };
        let generation = self.generation.clone();
        self.revoke().await?;
        if new && assignment.calls == 0 {
            self.release().await?;
        }
        let ops = self
            .operations()?
            .into_iter()
            .filter(|o| Some(&o.generation) == generation.as_ref())
            .collect::<Vec<_>>();
        if ops.iter().any(|o| o.state.unresolved()) {
            report["status"] = json!("uncertain")
        }
        report["assignment_id"] = json!(generation);
        report["usage"] = json!({"model_calls":assignment.calls,"elapsed_ms":assignment.started.elapsed().as_millis()});
        report["execution"] = json!(assignment.records);
        report["effects"] = json!(
            ops.iter()
                .map(
                    |o| json!({"operation_id":o.operation_id,"state":o.state,"executed":o.executed})
                )
                .collect::<Vec<_>>()
        );
        if let Some(tree) = assignment.tree
            && let Ok(reference) = self.publish_tree(&tree)
        {
            self.evidence
                .latest
                .push(json!({"source":"accessibility","tree":tree,"evidence_ref":reference}));
        }
        self.trace.mark(json!({"event":"assignment_end","status":report["status"],"stop_reason":report["stop_reason"],"assignment_id":generation,"effects":report["effects"]}));
        Ok(report)
    }
    async fn validate_grant(&mut self, d: &Dispatch, app: Option<&String>) -> Result<(), Failure> {
        if self.assignment_changed().await?
            || !crate::planner::refs_valid(&d.evidence_refs, &self.evidence.delivered)
        {
            return Err("critical observation changed while waiting");
        }
        if self.session.models.agent(self.node, d.agent).is_none()
            || self.operations()?.iter().any(|o| o.blocks(app))
            || !self.lease.as_ref().is_some_and(|l| l.valid())
        {
            return Err("authorization changed");
        }
        if d.agent != Agent::Ax && self.evidence.image.is_none() {
            return Err("fresh screen required");
        }
        self.valid()
    }
    async fn grant(&mut self, role: Agent) -> Result<(), Failure> {
        let generation = id();
        self.generation = Some(generation.clone());
        self.assigned = Some(role);
        if role == Agent::Ax {
            return Ok(());
        }
        let owner = self.reservation.get_or_insert_with(id).clone();
        loop {
            self.valid()?;
            let granted = timeout(TIMEOUT, self.node.grant_managed(&owner, &generation))
                .await
                .map_err(|_| "device grant timeout")?
                .map_err(|_| "device grant failed")?;
            if granted {
                return self.valid();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    pub(super) async fn release(&mut self) -> Result<(), Failure> {
        if let Some(owner) = &self.reservation {
            if !timeout(TIMEOUT, self.node.release_managed(owner))
                .await
                .is_ok_and(|v| v.is_ok())
            {
                if let Some(l) = &mut self.lease {
                    l.dirty = true;
                }
                return Err("device release not confirmed");
            }
            self.reservation = None;
        }
        self.lease = None;
        Ok(())
    }
    pub(super) async fn revoke(&mut self) -> Result<(), Failure> {
        let Some(generation) = self.generation.clone() else {
            if self.lease.as_ref().is_some_and(|l| l.dirty) {
                return Err("device revocation not confirmed");
            }
            return Ok(());
        };
        let role = self.assigned;
        let scope = self
            .lease
            .as_ref()
            .map(|l| l.scope.clone())
            .unwrap_or(Scope::Device);
        // A stop or an amendment may interrupt this await. Rejoin the same
        // revocation on cleanup, including its original timeout.
        let job = self.revocation.get_or_insert_with(|| {
            let node = self.session.node.clone();
            let scope = scope.clone();
            tokio::spawn(async move {
                let stop = async {
                    let ax = async {
                        if role != Some(Agent::Vision) {
                            let Some(s) = node.semantics() else {
                                return false;
                            };
                            return s.revoke(&scope, &generation).await.is_ok();
                        }
                        true
                    };
                    let physical = async {
                        role == Some(Agent::Ax) || node.revoke_managed(&generation).await.is_ok()
                    };
                    let (a, p) = tokio::join!(ax, physical);
                    a && p
                };
                timeout(TIMEOUT, stop).await.unwrap_or(false)
            })
        });
        let stopped = job.await.unwrap_or(false);
        self.revocation = None;
        self.generation = None;
        self.assigned = None;
        if let Some(l) = &mut self.lease {
            l.dirty = !stopped
        }
        if let Some((op, submitted)) = self.pending_op.take() {
            self.session
                .models
                .store
                .update(&self.session.device, &op, |o| {
                    if o.state == Outcome::Pending {
                        o.state = if submitted {
                            Outcome::Unknown
                        } else {
                            Outcome::NotExecuted
                        }
                    }
                    Ok(())
                })?;
        }
        if !stopped {
            return Err("device revocation not confirmed");
        }
        if self.reservation.is_none() {
            self.lease = None
        }
        Ok(())
    }
}
impl Assignment {
    async fn request(
        &mut self,
        driver: &mut Driver<'_>,
        model: &omni_cua_model::OpenAiCompatibleTransport,
        system: &str,
    ) -> Result<omni_cua_model::ModelTurnRequest, Failure> {
        let role = self.dispatch.agent;
        if role != Agent::Vision {
            let mut tree = timeout(
                TIMEOUT,
                observe::tree(driver.node, &model.config().model, Region::ActiveWindow),
            )
            .await
            .map_err(|_| "AX timeout")??;
            if driver.recheck_window().await? || !driver.current_tree(&tree, &model.config().model)
            {
                return Err("unmatched AX window or expired snapshot");
            }
            tree.filter(None, None);
            self.tree = Some(tree);
        }
        let mut images = vec![];
        let mut required = json!({"assignment":self.dispatch,"latest_feedback":self.pairs.last()});
        if let Some(t) = &self.tree {
            required["tree"] = json!(t)
        }
        if role != Agent::Ax {
            if driver.assignment_changed().await? {
                return Err("window changed; inspect again");
            }
            required["foreground_window"] = json!(driver.evidence.window);
            if role == Agent::Hybrid
                && !self
                    .tree
                    .as_ref()
                    .is_some_and(|tree| driver.current_tree(tree, &model.config().model))
            {
                return Err("unmatched visual and AX windows");
            }
            let f = driver.evidence.image.as_ref().ok_or("no current screen")?;
            images.push((driver.evidence.frame_id.clone(), f.image.clone()));
            required["observation"] = driver.evidence.frame_info();
            self.positioning = !driver.evidence.frame_id.is_empty();
        }
        self.sample = observe::Sample::new(&driver.evidence, self.tree.as_ref(), role != Agent::Ax);
        if std::mem::take(&mut self.post_action)
            && driver.progress.observed(&self.sample, driver.threshold)
        {
            required["stagnation_warning"] =
                json!("Equivalent results. Change strategy, observe or report blocked.");
        }
        let mut request = PlanningContext {
            required,
            pairs: &self.pairs,
            history: &[],
            images,
        }
        .build(
            &format!("{system}\nInitial device profile: {}", driver.profile),
            model.context_config(),
        )?;
        driver.prepare(&mut request)?;
        if driver.session.models.agent(driver.node, role).is_none() {
            return Err("permission revoked");
        }
        Ok(request)
    }
    async fn run(
        &mut self,
        driver: &mut Driver<'_>,
        model: std::sync::Arc<omni_cua_model::OpenAiCompatibleTransport>,
    ) -> Result<Value, Diagnostic> {
        let role = self.dispatch.agent;
        let system = tools::instructions(role, tools::target(&driver.live_profile)?)?;
        loop {
            driver.valid()?;
            driver
                .trace
                .mark(json!({"event":"prepare_start","role":role}));
            let request = self.request(driver, &model, &system).await?;
            self.calls += 1;
            {
                let mut r = driver.control.lock();
                if !r.valid(driver.epoch) {
                    return Err("expired assignment".into());
                }
                r.state.task.usage.calls += 1;
            }
            // Free text can quote a restricted reading even without refs.
            // Check the actual receiving model inside its sender task.
            let restricted =
                (self.derived || role != Agent::Vision).then(|| driver.session.node.clone());
            let mut turn = Turn::launch(
                model.clone(),
                request,
                driver.start_trace(Some(role), self.calls == 1),
                restricted,
            );
            let mut frames = stream::Frames::default();
            let mut batch = vec![];
            let mut independent = None;
            let mut boundary = None;
            'stream: while let Some(piece) = turn.piece(driver).await? {
                let mut rest = piece.as_str();
                while !rest.is_empty() {
                    if independent.is_some() {
                        if !stream::json_space_only(rest) {
                            return Err("invalid batch boundary".into());
                        }
                        break;
                    }
                    let Some(raw) = frames.step(&mut rest)? else {
                        break;
                    };
                    if batch.len() >= 256 {
                        return Err("invalid batch boundary".into());
                    }
                    if driver.session.models.clean(&raw) != raw {
                        return Err("sensitive model output refused".into());
                    }
                    let value = record(&raw).inspect_err(|e| {
                        driver.trace.mark(
                            json!({"event":"parse_error","reason":e.message(),"diagnostic":e}),
                        )
                    })?;
                    let kind = control::classify(&value);
                    let op = tools::safe_name(role, &value, kind);
                    driver.trace.mark(json!({"event":"line","op":op}));
                    match kind {
                        Some(Control::Look | Control::End)
                            if value.as_object().is_some_and(|o| o.len() == 1) =>
                        {
                            boundary = Some(value);
                            break 'stream;
                        }
                        Some(kind @ (Control::Report | Control::History | Control::Recall))
                            if batch.is_empty() =>
                        {
                            let parsed =
                                control::parse(kind, value, role, &driver.evidence.frame_id);
                            if kind == Control::Report && parsed.is_err() {
                                driver
                                    .trace
                                    .mark(json!({"event":"stage_report","valid":false}));
                            }
                            independent = Some(parsed?);
                        }
                        _ => {
                            let result =
                                self.traced_execute(driver, &value, batch.len() + 1).await?;
                            let failed = result["ok"] == false;
                            batch.push(json!({"call":value,"result":result}));
                            if failed {
                                // Don't execute the tail in the wrong application.
                                boundary = Some(json!({"op":"look"}));
                                break 'stream;
                            }
                        }
                    }
                }
            }
            if let Some(command) = independent {
                match command {
                    control::Independent::Report(value) => {
                        driver
                            .trace
                            .mark(json!({"event":"stage_report","valid":true}));
                        return Ok(value);
                    }
                    control::Independent::Query(op, query) => {
                        let result = query.resolve(&self.pairs);
                        self.pairs.push(json!({"call":op,"result":result}));
                    }
                }
                continue;
            }
            let end = match boundary {
                Some(v) => v,
                None if !frames.pending().is_empty() => record(frames.pending())?,
                None => return Err("unterminated action".into()),
            };
            let look_only = batch.is_empty();
            if end != json!({"op":"look"}) && (look_only || end != json!({"op":"end"})) {
                return Err("unterminated action".into());
            }
            if look_only {
                driver
                    .progress
                    .enter(&end, &self.sample, driver.threshold)?;
            }
            driver
                .trace
                .mark(json!({"event":"batch_end","calls":batch.len(),"boundary":end["op"]}));
            self.post_action = true;
            self.pairs.push(json!({"batch":batch,"boundary":end}));
            if role != Agent::Ax {
                driver.trace.mark(json!({"event":"observe_start"}));
                driver.sample_after(look_only).await?;
                driver
                    .trace
                    .mark(json!({"event":"observe_end","frame_id":driver.evidence.frame_id}));
            }
        }
    }
}

impl Assignment {
    async fn traced_execute(
        &mut self,
        driver: &mut Driver<'_>,
        value: &Value,
        index: usize,
    ) -> Result<Value, Diagnostic> {
        let batch = driver.trace.turn();
        driver
            .trace
            .mark(json!({"event":"call","batch_id":batch,"call_id":index,"op":tools::safe_name(self.dispatch.agent,value,control::classify(value))}));
        let result = self.execute(driver, value.clone()).await;
        driver.trace.mark(json!({"event":"call_end","batch_id":batch,"call_id":index,
            "error":result.as_ref().err(),"operation_id":result.as_ref().ok().map(|v|&v["operation_id"])}));
        result.map_err(|failure| tools::diagnostic(self.dispatch.agent, value, failure))
    }
    fn checked_ax_write<'a>(
        &'a self,
        driver: &Driver<'_>,
        command: &'a Value,
        generation: &'a str,
        operation_id: &'a str,
    ) -> Result<SetValue<'a>, Failure> {
        let (node, value) = tools::ax_fields(command)?;
        let t = self.tree.as_ref().ok_or("missing tree")?;
        if t.truncated
            || t.nodes.iter().filter(|n| n.node_ref == node).count() != 1
            || !t
                .nodes
                .iter()
                .any(|n| n.node_ref == node && n.enabled && n.writable && !n.sensitive)
            || driver
                .lease
                .as_ref()
                .is_some_and(|l| matches!(&l.scope,Scope::App(app) if app!=&t.application))
        {
            return Err("ambiguous or read-only AX node");
        }
        Ok(SetValue {
            application: &t.application,
            window: &t.window,
            version: t.version,
            node_ref: node,
            value,
            generation,
            operation_id,
        })
    }
    async fn execute(
        &mut self,
        driver: &mut Driver<'_>,
        mut command: Value,
    ) -> Result<Value, Failure> {
        let op = command
            .as_object_mut()
            .and_then(|o| o.remove("op"))
            .ok_or("invalid command")?;
        let op = op.as_str().ok_or("invalid op")?;
        let role = self.dispatch.agent;
        let generation = driver.generation.clone().ok_or("no assignment")?;
        let operation_id = id();
        let baseline = driver
            .frames
            .as_ref()
            .and_then(|rx| rx.borrow().as_ref().map(|p| p.frame_seq))
            .ok_or("no observation")?;

        driver.valid()?;
        if driver.session.models.agent(driver.node, role).is_none() {
            return Err("permission revoked");
        }
        let (atoms, ax) = match tools::resolve(role, op)? {
            tools::Handler::SetValue => (
                vec![],
                Some(self.checked_ax_write(driver, &command, &generation, &operation_id)?),
            ),
            tools::Handler::Physical(name) => {
                let Plan::Batch { atoms, scan } = commands::compile(name, command.clone())?.0
                else {
                    return Err("invalid action");
                };
                if let Some(scan) = scan {
                    driver.progress.enter(
                        &json!(["scan", command]),
                        &self.sample,
                        driver.threshold,
                    )?;
                    return timeout(TIMEOUT, driver.node.scan(scan))
                        .await
                        .map_err(|_| "scan timeout")?
                        .map(|s| json!(s.profile.installed_apps))
                        .map_err(|_| "scan failed");
                }
                driver
                    .trace
                    .mark(json!({"event":"compiled","atoms":atoms.len()}));
                tools::check_target(tools::target(&driver.live_profile)?, &atoms)?;
                commands::validate_execution(&atoms)?;
                (atoms, None)
            }
        };
        let strategy = match &ax {
            Some(cmd) => {
                json!({"app":cmd.application,"window":cmd.window,"node":cmd.node_ref,"value":cmd.value})
            }
            None => json!(atoms),
        };
        if ax.is_none() && tools::coordinate(&atoms) && !self.positioning {
            return Err("stale observation; inspect again before coordinate input");
        }
        driver
            .progress
            .enter(&strategy, &self.sample, driver.threshold)?;
        driver.trace.mark(json!({"event":"precondition_check"}));
        let (business, message_only) = driver.protected_target(&self.dispatch, &atoms, baseline)?;
        let intent = driver.control.lock().state.task.intent();
        let operation = Operation {
            operation_id: operation_id.clone(),
            device: driver.session.device.clone(),
            application: driver.lease.as_ref().and_then(|l| l.scope.application()),
            semantic: ax.is_some(),
            intent,
            message_only,
            object: storage::digest(business.as_deref().unwrap_or(&strategy.to_string())),
            at_ms: storage::now(),
            generation: generation.clone(),
            baseline,
            submitted: atoms.len().max(1),
            executed: 0,
            state: Outcome::Pending,
            business: business.is_some(),
            confirmations: vec![],
            observations: vec![],
        };
        let step = driver.register(operation).await?;
        driver.trace.mark(json!({"event":"registered","step":step,"operation_id":operation_id,"baseline":baseline}));
        if ax.is_none() {
            driver.planned(&atoms, step, &operation_id).await?;
        }
        driver
            .before_input(role, ax.is_none(), baseline, business.is_some())
            .await?;
        let start = Instant::now();
        driver.cancel_summary();
        driver.evidence.invalidate(baseline);
        if let Some((_, sent)) = &mut driver.pending_op {
            *sent = true;
        }
        let receipts = submit(driver, ax, &generation, &operation_id, &atoms).await?;
        let (ok, count, missing) =
            driver.apply_receipts(&operation_id, &atoms, receipts.as_deref())?;
        if tools::moves_view(&atoms) {
            self.positioning = false;
        }
        driver.trace.mark(
            json!({"event":"operation_end","operation_id":operation_id,"ok":ok,"executed":count}),
        );
        driver.pending_op = None;
        if let Some(last) = driver
            .frames
            .as_ref()
            .and_then(|rx| rx.borrow().as_ref().map(|p| p.frame_seq))
        {
            driver.evidence.after = Some(last.max(baseline));
        }
        self.tree = None;
        let record = json!({"operation_id":operation_id,"command":op,"executed":count,"ok":ok,"error_code":missing.then_some(AtomErrorCode::AppNotFound),"channel":if receipts.is_none(){"semantic"}else{"physical"}});
        self.records.push(record.clone());
        if let Some(receipts) = receipts {
            driver
                .send(SseEvent::ActionExecuted {
                    step,
                    receipts,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    foreground_app: None,
                })
                .await?;
        }
        if !missing && (!ok || business.is_some()) {
            return Err("business verification required");
        }
        Ok(record)
    }
}

pub(super) fn is_launch(atoms: &[AtomOp]) -> bool {
    matches!(
        atoms,
        [AtomOp::OsOpen {
            target: OpenTarget::AppId(_)
        }]
    )
}

async fn submit(
    driver: &Driver<'_>,
    ax: Option<SetValue<'_>>,
    generation: &str,
    operation_id: &str,
    atoms: &[AtomOp],
) -> Result<Option<Vec<AtomReceipt>>, Failure> {
    driver
        .trace
        .mark(json!({"event":"device_submit","operation_id":operation_id}));
    let result = send_to_device(driver, ax, generation, operation_id, atoms).await;
    let tag = if result.is_ok() {
        "device_receipt"
    } else {
        "device_error"
    };
    driver
        .trace
        .mark(json!({"event":tag,"operation_id":operation_id}));
    result
}

async fn send_to_device(
    driver: &Driver<'_>,
    ax: Option<SetValue<'_>>,
    generation: &str,
    operation_id: &str,
    atoms: &[AtomOp],
) -> Result<Option<Vec<AtomReceipt>>, Failure> {
    if let Some(ax) = ax {
        let backend = driver.node.semantics().ok_or("AX unavailable")?;
        timeout(TIMEOUT, backend.set_value(ax))
            .await
            .map_err(|_| "AX timeout")?
            .map_err(|_| "uncertain AX execution")?;
        return Ok(None);
    }
    let start = Instant::now();
    let mut receipts = match timeout(
        Duration::from_secs(35),
        driver
            .node
            .execute_managed(generation, operation_id, atoms.to_vec()),
    )
    .await
    .map_err(|_| "write timeout")?
    {
        Ok(receipts) => receipts,
        Err(crate::DeviceNodeError::ActionFailed(omni_cua_action::ActionExecError::Driver {
            code: AtomErrorCode::AppNotFound,
            ..
        })) if is_launch(atoms) => vec![AtomReceipt {
            index: 0,
            op: "os_open".into(),
            ok: false,
            elapsed_ms: start.elapsed().as_millis() as u64,
            error_code: Some(AtomErrorCode::AppNotFound),
            error_message: None,
            clipboard_text: None,
        }],
        Err(_) => return Err("uncertain device execution"),
    };
    for (i, r) in receipts.iter_mut().enumerate() {
        if atoms.get(i).is_none_or(|a| a.op_name() != r.op) || i != r.index {
            return Err("invalid physical receipt");
        }
        r.error_message = None;
        r.clipboard_text = None;
    }
    Ok(Some(receipts))
}
impl Driver<'_> {
    async fn planned(
        &self,
        atoms: &[AtomOp],
        step: u32,
        operation_id: &str,
    ) -> Result<(), Failure> {
        let mut safe = atoms.to_vec();
        for a in &mut safe {
            match a {
                AtomOp::TextInput { text } => *text = "[REDACTED]".into(),
                AtomOp::OsOpen {
                    target: omni_cua_protocol::OpenTarget::Url(url),
                } => *url = "[REDACTED]".into(),
                _ => {}
            }
        }
        self.send(SseEvent::ActionPlanned {
            step,
            atoms: safe,
            raw_macro: Some(operation_id.to_string()),
        })
        .await
    }
}
