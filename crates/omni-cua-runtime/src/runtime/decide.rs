use super::{
    Driver, Failure, Operation, Outcome, Source, Step, TIMEOUT, control::Advance, observe,
};
use crate::model_protocol::Diagnostic;
use crate::planner::{self, Effect, ResultStatus, Tool, context::PlanningContext};
use omni_cua_model::{ModelEvent, ModelTransport, ModelTurnRequest, OpenAiCompatibleTransport};
use omni_cua_protocol::SseEvent;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinSet, time::timeout};

#[derive(PartialEq, Eq)]
enum Change {
    Stable,
    Revoked,
    Moved,
}

// Classification follows the Runtime's Reading::Tree result, never the
// spelling of a model query. Error slots and all other readings are public.
pub(super) fn ax_reading(result: &Value) -> bool {
    result["source"] == "accessibility"
}

// Only a fixed capability vocabulary belongs in the initial summary.
// Custom role text stays inside permission-checked inspection results.
fn capability(role: &str) -> &str {
    match role {
        "button" | "link" | "textbox" | "checkbox" | "combobox" | "listbox" | "slider"
        | "radio" | "switch" | "menuitem" | "tab" | "text" | "window" => role,
        _ => "other",
    }
}

fn readings(result: &Value) -> Option<&Vec<Value>> {
    result.as_array().or_else(|| result["feedback"].as_array())
}

pub(super) fn call_source(call: &Value, result: &Value) -> Source {
    match call["tool"].as_str() {
        Some("dispatch_agent")
            if matches!(call["arguments"]["agent"].as_str(), Some("ax" | "hybrid")) =>
        {
            Source::Restricted
        }
        Some("inspect") if readings(result).is_some_and(|r| r.iter().any(ax_reading)) => {
            Source::Restricted
        }
        _ => Source::Shared,
    }
}

fn error_feedback() -> Value {
    json!({"error":"window, mapping or permissions changed; inspect again"})
}

fn filter_pair(mut pair: Value) -> Option<Value> {
    let derived = pair["derived"] == true;
    if !derived && call_source(&pair["call"], &pair["return"]) == Source::Shared {
        return Some(pair);
    }
    let results = readings(&pair["return"])?;
    let queries = pair["call"]["arguments"]["queries"].as_array()?;
    if queries.len() != results.len() {
        return None;
    }
    let (queries, results): (Vec<_>, Vec<_>) = queries
        .iter()
        .zip(results)
        .filter(|(_, result)| !ax_reading(result))
        .map(|(query, result)| (query.clone(), result.clone()))
        .unzip();
    if queries.is_empty() {
        return None;
    }
    if derived {
        // Reconstruct the public projection from trusted readings. Free text,
        // query filters and checklist updates can all quote a previous tree.
        let safe: Vec<_> = results
            .iter()
            .map(|r| json!({"type":r["source"]}))
            .collect();
        pair = json!({"call":{"tool":"inspect","arguments":{"queries":safe}},"return":results});
        return Some(pair);
    }
    pair["call"]["arguments"]["queries"] = Value::Array(queries);
    let output = &mut pair["return"];
    if output.is_array() {
        *output = Value::Array(results);
    } else {
        output["feedback"] = Value::Array(results);
    }
    Some(pair)
}

pub(super) fn filter_history(
    allowed: bool,
    pairs: &mut Vec<Value>,
    feedback: &mut Value,
    source: &mut Source,
) {
    if allowed {
        return;
    }
    // The latest feedback and its recorded copy must agree after filtering.
    let last = pairs.pop().and_then(filter_pair);
    if *source == Source::Restricted {
        *feedback = last
            .as_ref()
            .map(|p| p["return"].clone())
            .unwrap_or_else(error_feedback);
        *source = Source::Shared;
    }
    *pairs = std::mem::take(pairs)
        .into_iter()
        .filter_map(filter_pair)
        .chain(last)
        .collect();
}

/// Dropping the receiving turn aborts its HTTP stream. A sender disappearing
/// doesn't seal a decision; the transport must also validate the finish reason.
pub(super) struct Turn {
    first: bool,
    rx: mpsc::Receiver<ModelEvent>,
    worker: JoinSet<Result<(), omni_cua_model::ModelTransportError>>,
}
impl Turn {
    pub(super) fn launch(
        model: Arc<OpenAiCompatibleTransport>,
        request: ModelTurnRequest,
        sink: Option<super::trace::Sink>,
        restricted: Option<Arc<dyn crate::DeviceNode>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(16);
        let mut worker = JoinSet::new();
        worker.spawn(async move {
            if let Some(node) = restricted
                && !node
                    .semantics()
                    .is_some_and(|s| s.can_share_with_model(&model.config().model))
            {
                return Err(omni_cua_model::ModelTransportError::StreamAborted(
                    "sharing authorization withdrawn".into(),
                ));
            }
            let stream = model.stream_assistant(&request, tx);
            if let Some(sink) = sink {
                omni_cua_model::diagnostics::Capture::scope(
                    sink.private,
                    move |e| sink.wire(e),
                    stream,
                )
                .await
            } else {
                stream.await
            }
        });
        Self {
            first: true,
            rx,
            worker,
        }
    }
    pub async fn piece(&mut self, driver: &Driver<'_>) -> Result<Option<String>, Failure> {
        while let Some(event) = self.rx.recv().await {
            match event {
                ModelEvent::AssistantDelta(text) => {
                    if self.first && !text.trim().is_empty() {
                        self.first = false;
                        driver.trace.mark(json!({"event":"first_content"}));
                    }
                    return Ok(Some(text));
                }
                ModelEvent::Usage {
                    prompt_tokens,
                    prompt_cache_hit_tokens,
                    completion_tokens,
                    ttft_ms,
                    ..
                } => {
                    {
                        let mut run = driver.control.lock();
                        if !run.valid(driver.epoch) {
                            return Err("stale usage");
                        }
                        let usage = &mut run.state.task.usage;
                        usage.tokens = usage
                            .tokens
                            .saturating_add(prompt_tokens)
                            .saturating_add(completion_tokens);
                    }
                    driver
                        .send(SseEvent::UsageUpdate {
                            prompt_tokens,
                            prompt_cache_hit_tokens,
                            completion_tokens,
                            ttft_ms,
                        })
                        .await?;
                }
                _ => return Err("unexpected assistant event"),
            }
        }
        match self.worker.join_next().await {
            Some(Ok(Ok(()))) => Ok(None),
            _ => Err("incomplete model response"),
        }
    }
}

impl Driver<'_> {
    pub(super) fn operations(&self) -> Result<Vec<Operation>, Failure> {
        if !self.session.models.store.writable() {
            return Ok(vec![]);
        }
        self.session.models.store.operations(&self.session.device)
    }
    pub(super) fn valid(&self) -> Result<(), Failure> {
        if self.sse.is_closed() {
            return Err(super::CANCEL);
        }
        if !self.control.lock().valid(self.epoch) {
            return Err("stale task");
        }
        Ok(())
    }
    fn correct(&mut self, issue: impl Into<Diagnostic>) -> Result<Step, Failure> {
        let diagnostic = issue.into();
        let reason = diagnostic.message();
        self.trace
            .mark(json!({"event":"planner_rejection","reason":reason,"diagnostic":diagnostic}));
        self.trace.trigger = Some("planner_correction");
        self.errors += 1;
        if self.errors > 2 {
            return Err("Planner protocol failure after two corrections");
        }
        self.feedback = json!({"error":reason,"diagnostic":diagnostic,"correction":self.errors});
        self.feedback_source = Source::Shared;
        Ok(Step::Next)
    }

    // Refresh can already consume and clear revoked evidence. A later
    // stable check cannot reauthorize an assignment made from that data.
    pub(super) async fn assignment_changed(&mut self) -> Result<bool, Failure> {
        Ok(self.refresh_evidence().await? != Change::Stable || self.recheck_window().await?)
    }
    // An unchanged periodic keyframe preserves a judgment. A change of
    // authority invalidates it independently of the display and pixel data.
    async fn report_is_current(&mut self) -> Result<bool, Failure> {
        let pixels = self.evidence.image.as_ref().map(|f| f.fingerprint);
        let change = self.refresh_evidence().await?;
        let revoked = self.filter_for_planner();
        Ok(change == Change::Stable
            && !revoked
            && pixels == self.evidence.image.as_ref().map(|f| f.fingerprint))
    }
    async fn refresh_evidence(&mut self) -> Result<Change, Failure> {
        let frames = self.frames.as_ref().ok_or("missing capture")?;
        let seq = frames.borrow().as_ref().map(|f| f.frame_seq);
        if seq > self.evidence.image.as_ref().map(|f| f.packet.frame_seq)
            && seq > self.evidence.after
        {
            let screen = timeout(
                TIMEOUT,
                observe::screen(self.node, frames, self.evidence.after),
            )
            .await
            .map_err(|_| "capture timed out")??;
            let change = self.check_context().await?;
            if change == Change::Moved {
                // The cached image predates the focus change.
                return Ok(change);
            }
            self.trace.mark(json!({"event":"refresh","frame_seq":screen.packet.frame_seq,
                "same_pixels":self.evidence.image.as_ref().map(|f| f.fingerprint==screen.fingerprint)}));
            self.evidence.set_frame(screen);
            self.evidence.summary = None;
            self.cancel_summary();
            return Ok(change);
        }
        if self.summary.as_ref().is_some_and(|s| s.is_finished())
            && let Some(summary) = self.summary.take()
        {
            let change = self.check_context().await?;
            if change == Change::Stable {
                self.evidence.summary = summary.await.ok().flatten();
            }
            return Ok(change);
        }
        Ok(Change::Stable)
    }
    pub(super) async fn recheck_window(&mut self) -> Result<bool, Failure> {
        Ok(self.check_context().await? != Change::Stable)
    }
    async fn check_context(&mut self) -> Result<Change, Failure> {
        let profile = timeout(TIMEOUT, self.node.scan(Default::default()))
            .await
            .map_err(|_| "focus check timed out")?
            .map_err(|_| "focus unavailable")?
            .profile;
        let profile = self.session.models.redacted(profile)?;
        let window = profile.foreground.map(|w| (w.app_id, w.title));
        let moved = window != self.evidence.window
            || json!(profile.display) != self.live_profile["display"];
        let revoked = self.filter_for_planner();
        if moved || revoked {
            self.trace
                .mark(json!({"event":"window_changed","revoked":revoked}));
            if moved {
                let cached = self
                    .frames
                    .as_ref()
                    .and_then(|rx| rx.borrow().as_ref().map(|p| p.frame_seq));
                self.evidence.expire_window(cached);
                self.cancel_summary();
                // The new mapping invalidates all evidence IDs. Historical
                // pairs remain visible subject to the permission check above.
                self.feedback = error_feedback();
                self.feedback_source = Source::Shared;
            }
            self.live_profile["display"] = json!(profile.display);
            self.evidence.window = window;
        }
        Ok(if moved {
            Change::Moved
        } else if revoked {
            Change::Revoked
        } else {
            Change::Stable
        })
    }
    pub(super) fn prepare(&self, req: &mut ModelTurnRequest) -> Result<(), Failure> {
        let models = &self.session.models;
        for m in &mut req.messages {
            let safe = models.clean(&m.content);
            if safe == "[REDACTED]" && m.content != safe {
                return Err("unsafe model input");
            }
            m.content = safe;
        }
        Ok(())
    }
    fn context(&mut self) -> Result<ModelTurnRequest, Failure> {
        let models = &self.session.models;
        let profile = self.evidence.window.clone();
        let ax = if let Some(tree) = &self.evidence.summary
            && self.current_tree(tree, &models.planner.config().model)
        {
            json!({"roles":tree.nodes.iter().map(|n|(capability(&n.role),n.writable && !n.sensitive)).collect::<std::collections::BTreeSet<_>>()})
        } else if self.node.semantics().is_some() {
            json!("pending")
        } else {
            json!("unavailable")
        };
        let mut ops = vec![];
        let current = self.control.lock().state.operations.clone();
        let intent = self.control.lock().state.task.intent();
        self.evidence
            .delivered
            .retain(|id| !id.starts_with("confirmation_"));
        for o in self.operations()? {
            let relevant = current.contains(&o.operation_id) || o.intent == intent && o.business;
            if relevant
                && let Some((_, _, result)) = o.confirmations.last()
                && o.state == *result
            {
                self.evidence
                    .delivered
                    .insert(format!("confirmation_{}", o.operation_id));
            }
            if o.state.unresolved() || relevant {
                ops.push(json!({"operation_id":o.operation_id,"state":o.state,"executed":o.executed,"submitted":o.submitted,
                "manual_evidence":o.confirmations.last().filter(|(_,_,result)|relevant && o.state==*result).map(|_|format!("confirmation_{}",o.operation_id))}))
            }
        }
        let (task, history, dry_run) = {
            let r = self.control.lock();
            (r.state.task.clone(), r.history.clone(), r.state.dry_run)
        };
        let agents = models.available(self.node);
        let example_agent = agents.first().copied().filter(|_| !dry_run);
        let format = task.checklist.decision_format(example_agent);
        let feedback = self.planner_feedback();
        let mut required = json!({"task":task,"device_profile":self.live_profile,"operation_journal_available":models.store.writable(),"dry_run":dry_run,"agents":agents,"decision_format":format,"foreground_window":profile,"accessibility":ax,
            "operations":ops,"observation":self.evidence.frame_info(),"tool_result":feedback,"evidence":self.evidence.latest,
            "valid_refs":self.evidence.delivered});
        if !task.amendments.is_empty() {
            required["user_steer"] = json!(task.amendments);
        }
        if !self.interrupted_ops.is_empty() {
            required["action_interrupted"] = json!(self.interrupted_ops);
        }
        let images = self
            .evidence
            .image
            .as_ref()
            .map(|f| (self.evidence.frame_id.clone(), f.image.clone()))
            .into_iter()
            .collect();
        PlanningContext {
            required,
            history: &history,
            pairs: &self.pairs,
            images,
        }
        .build(
            &format!(
                "{}\nInitial device profile: {}",
                planner::instructions(),
                self.profile
            ),
            models.planner.context_config(),
        )
    }

    // Bind the effects to the evidence actually delivered for this decision.
    // The final refresh may rotate the frame ID even for identical pixels.
    fn correlate(
        &self,
        effects: &[Effect],
    ) -> Result<Vec<(String, super::EvidenceFact)>, Diagnostic> {
        let mut changes = vec![];
        for (i, effect) in effects.iter().enumerate() {
            let fact = effect
                .evidence_refs
                .iter()
                .filter_map(|r| self.evidence.facts.get(r).map(|f| (r, f)))
                .find(|(_, f)| {
                    f.operation_id == effect.operation_id
                        && matches!(
                            (effect.state.as_str(), f.conclusion),
                            ("confirmed", Outcome::Confirmed)
                                | ("not_applied", Outcome::NotApplied)
                        )
                })
                .ok_or_else(||Diagnostic::rule(format!("arguments.effects[{i}].{}",if matches!(effect.state.as_str(),"confirmed"|"not_applied") {"evidence_refs"} else {"state"}),"effects require confirmed or not_applied with correlated business evidence"))?;
            if !planner::refs_valid(&effect.evidence_refs, &self.evidence.delivered) {
                return Err(Diagnostic::rule(
                    format!("arguments.effects[{i}].evidence_refs"),
                    "effect evidence expired",
                ));
            }
            changes.push((fact.0.clone(), fact.1.clone()));
        }
        Ok(changes)
    }
    fn settle(&mut self, changes: Vec<(String, super::EvidenceFact)>) -> Result<(), Failure> {
        for (reference, fact) in changes {
            self.session
                .models
                .store
                .update(&self.session.device, &fact.operation_id, |o| {
                    if o.object != super::storage::digest(&fact.object) {
                        return Err("operation target changed");
                    }
                    o.evidence(reference, fact.conclusion);
                    Ok(())
                })?;
        }
        Ok(())
    }
    fn planner_request(&mut self) -> Result<ModelTurnRequest, Failure> {
        {
            let mut run = self.control.lock();
            if !run.valid(self.epoch) {
                return Err("stale observation");
            }
            run.state.task.checklist.expire(&self.evidence.delivered);
        }
        self.trace
            .mark(json!({"event":"prepare_start","role":"planner"}));
        let mut request = self.context()?;
        self.prepare(&mut request)?;
        Ok(request)
    }
    async fn infer(
        &mut self,
    ) -> Result<(String, Result<planner::PlannerToolCall, Diagnostic>, bool), Failure> {
        if !self.control.lock().valid(self.epoch) {
            return Err("stale observation");
        }
        self.filter_for_planner();
        let mut request = self.planner_request()?;
        let model = self.session.models.planner.clone();
        let limit = model.request_timeout();
        let token = self.control.lock().request(self.epoch)?;
        self.control.save().await?;
        self.valid()?;
        // Saving the checkpoint can yield after context construction. Never
        // hand off a stale request if the receiver lost access during that gap.
        if self.filter_for_planner() {
            request = self.planner_request()?;
        }
        self.valid()?;
        let restricted = self
            .has_restricted_state()
            .then(|| self.session.node.clone());
        let first = self.pairs.is_empty() && self.errors == 0;
        self.intervention = false;
        let derived = self.has_restricted_history();
        let mut turn = Turn::launch(model, request, self.start_trace(None, first), restricted);
        let mut output = String::new();
        timeout(limit, async {
            while let Some(delta) = turn.piece(self).await? {
                output.push_str(&delta)
            }
            Ok::<_, Failure>(())
        })
        .await
        .map_err(|_| "Planner request timeout")??;
        let mut checklist = self.control.lock().state.task.checklist.clone();
        let clean = self.session.models.clean(&output);
        self.trace.mark(json!({"event":"validation_start"}));
        let result = checklist.decide(&clean, &self.evidence.delivered);
        self.trace
            .mark(json!({"event":"planner_validation","valid":result.is_ok()}));
        self.valid()?;
        {
            let mut run = self.control.lock();
            let additions: Vec<_> = checklist
                .items
                .keys()
                .filter(|id| derived && !run.state.task.checklist.items.contains_key(id))
                .copied()
                .collect();
            run.consume(self.epoch, token, checklist)?;
            run.state.restricted_items.extend(additions);
        }
        self.control.save().await?;
        Ok((clean, result, derived))
    }
    pub(super) async fn decision(&mut self) -> Result<Step, Failure> {
        self.refresh_evidence().await?;
        if self.evidence.window.is_some()
            || self
                .evidence
                .delivered
                .iter()
                .any(|r| r.starts_with("ax_") || r.starts_with("window_"))
        {
            self.recheck_window().await?;
        }
        let (text, result, derived) = self.infer().await?;
        let call = match result {
            Ok(call) => call,
            Err(e) => return self.correct(e),
        };
        self.valid()?;
        if (derived || !matches!(&call.tool, Tool::Inspect(_))) && self.recheck_window().await? {
            return Ok(Step::Next);
        }
        let effects = match &call.tool {
            Tool::Dispatch(d) => d.effects.as_slice(),
            Tool::Report(r) => &r.effects,
            _ => &[],
        };
        let changes = match self.correlate(effects) {
            Ok(changes) => changes,
            Err(e) => return self.correct(e),
        };
        if matches!(&call.tool, Tool::Report(r) if r.status == ResultStatus::Completed)
            && !self.report_is_current().await?
        {
            self.feedback = json!({"error":"new observation available; recheck conditions"});
            self.feedback_source = Source::Shared;
            return Ok(Step::Next);
        }
        self.valid()?;
        if let Err(e) = self.settle(changes) {
            return self.correct(e);
        }
        let mut call_json: Value =
            serde_json::from_str(&text).map_err(|_| "invalid Planner JSON")?;
        // Record the actual parsed role and queries, including alternate
        // Serde representations, before classifying any historical results.
        match &call.tool {
            Tool::Dispatch(d) => {
                let mut arguments = json!(d);
                if !d.effects.is_empty() {
                    arguments["effects"] = json!(d.effects);
                }
                call_json["arguments"] = arguments;
            }
            Tool::Inspect(q) => {
                call_json["arguments"] = json!({"queries":q.queries,"operation_id":q.operation_id});
            }
            Tool::Report(_) => {}
        }
        let strategy = format!(
            "{}:{}:{:?}",
            call_json["tool"],
            call_json["arguments"],
            self.evidence.image.as_ref().map(|f| f.fingerprint)
        );
        if self.previous.as_ref() == Some(&strategy) {
            self.repeats += 1;
            if self.repeats > self.threshold {
                return self.correct(
                    "repeated strategy without new evidence; change strategy or report blocked",
                );
            }
        } else {
            self.repeats = 0
        }
        self.previous = Some(strategy);
        self.trace
            .mark(json!({"event":"planner_tool","tool":call_json["tool"]}));
        let planner_turn = self.trace.turn();
        let feedback = match call.tool {
            Tool::Inspect(q) => {
                self.trace.trigger = Some("inspection_result");
                if q.operation_id
                    .as_ref()
                    .is_some_and(|id| !self.control.lock().state.operations.contains(id))
                    && !self.operations()?.iter().any(|o| {
                        Some(&o.operation_id) == q.operation_id.as_ref() && o.state.unresolved()
                    })
                {
                    return self.correct(Diagnostic::rule(
                        "arguments.operation_id",
                        "unknown operation_id",
                    ));
                }
                self.progress(&call.progress)?;
                self.inspect(q.queries, q.operation_id.as_deref()).await?
            }
            Tool::Dispatch(d) => {
                self.trace.trigger = Some("assignment_result");
                self.dispatch(d, &call.progress, derived).await?
            }
            Tool::Report(r) => {
                let ok = r.status == ResultStatus::Completed;
                if ok && self.unresolved()? {
                    return self.correct("unresolved operation conflicts with report");
                }
                self.valid()?;
                self.progress(&call.progress)?;
                let mut summary = self.session.models.clean(&r.summary);
                if let Some(reason) = r.reason.filter(|s| !ok && !summary.contains(s)) {
                    summary.push('\n');
                    summary.push_str(&self.session.models.clean(&reason))
                }
                let mut run = self.control.lock();
                let advance = run.advance(self.epoch, summary, ok)?;
                self.trace
                    .mark(json!({"event":"report_accepted","completed":ok}));
                return Ok(match advance {
                    Advance::Finish(a) => Step::End(a),
                    Advance::Continue => Step::Goal,
                });
            }
        };
        self.trace.mark(
            json!({"event":"tool_result","planner_turn":planner_turn,"status":feedback["status"]}),
        );
        self.errors = 0;
        self.feedback_source = if derived {
            Source::Restricted
        } else {
            call_source(&call_json, &feedback)
        };
        self.feedback = feedback;
        if self.repeats == self.threshold {
            self.feedback = json!({"feedback":self.feedback,"warning":"no new progress; try a different strategy"})
        }
        let mut pair = json!({"call":call_json,"return":self.feedback});
        if derived {
            pair["derived"] = json!(true);
        }
        self.pairs.push(pair);
        Ok(Step::Next)
    }

    pub(super) fn progress(&self, text: &str) -> Result<(), Failure> {
        let mut r = self.control.lock();
        if !r.valid(self.epoch) {
            return Err("expired progress");
        }
        r.progress = text.chars().take(256).collect();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Source;
    use super::filter_history;
    use serde_json::{Value, json};

    fn dispatch(agent: &str) -> Value {
        json!({"call":{"tool":"dispatch_agent","arguments":{"agent":agent}},
            "return":{"status":"completed","summary":"AX_PRIVATE_16"}})
    }
    fn ax_feedback() -> Value {
        json!({"status":"completed","summary":"AX_PRIVATE_16"})
    }

    #[test]
    fn plain_text_ax_dispatch_is_filtered_on_first_unauthorized_handoff() {
        let shared = json!({"call":{"tool":"inspect","arguments":{"queries":[{"type":"screenshot"}]}},
            "return":[{"source":"screenshot","evidence_ref":"frame_1"}]});
        let (mut pairs, mut feedback, mut source) = (
            vec![shared.clone(), dispatch("ax")],
            ax_feedback(),
            Source::Restricted,
        );
        filter_history(false, &mut pairs, &mut feedback, &mut source);
        assert_eq!(pairs, vec![shared.clone()]);
        assert!(feedback["error"].is_string() && !feedback.to_string().contains("AX_PRIVATE_16"));
        assert_eq!(source, Source::Shared);
        filter_history(false, &mut pairs, &mut feedback, &mut source);
        assert_eq!(pairs, vec![shared]);
        let (mut pairs, mut feedback, mut source) =
            (vec![dispatch("hybrid")], ax_feedback(), Source::Restricted);
        filter_history(true, &mut pairs, &mut feedback, &mut source);
        assert_eq!(
            (pairs.len(), feedback["summary"].as_str(), source),
            (1, Some("AX_PRIVATE_16"), Source::Restricted)
        );
    }

    #[test]
    fn mixed_inspect_keeps_shareable_part_and_uses_controlled_call_identity() {
        let mixed = json!({"call":{"tool":"inspect","arguments":{"queries":[{"type":"screenshot"},{"type":"accessibility"}]}},
            "return":[{"source":"screenshot","evidence_ref":"frame_1"},{"source":"accessibility","note":"AX_PRIVATE_16"}]});
        let (mut pairs, mut feedback, mut source) = (
            vec![mixed],
            json!([
            {"source":"screenshot","evidence_ref":"frame_1"},{"source":"accessibility","note":"AX_PRIVATE_16"}]),
            Source::Restricted,
        );
        filter_history(false, &mut pairs, &mut feedback, &mut source);
        assert_eq!(pairs.len(), 1);
        assert_eq!(
            pairs[0]["call"]["arguments"]["queries"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(pairs[0]["return"].as_array().unwrap().len(), 1);
        assert!(
            pairs[0].to_string().contains("frame_1")
                && !pairs[0].to_string().contains("AX_PRIVATE_16")
        );
        assert!(
            feedback.to_string().contains("frame_1")
                && !feedback.to_string().contains("AX_PRIVATE_16")
        );
        assert_eq!(source, Source::Shared);
    }
}
