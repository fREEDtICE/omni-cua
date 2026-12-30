use super::{Driver, Failure, Operation, Outcome, Step, TIMEOUT, control::Advance, observe};
use crate::model_protocol::Diagnostic;
use crate::planner::{self, Effect, ResultStatus, Tool, context::PlanningContext};
use omni_cua_model::{ModelEvent, ModelTransport, ModelTurnRequest, OpenAiCompatibleTransport};
use omni_cua_protocol::SseEvent;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinSet, time::timeout};

/// Dropping the receiving turn aborts its HTTP stream. A sender disappearing
/// doesn't seal a decision; the transport must also validate the finish reason.
pub(super) struct Turn {
    first: bool,
    rx: mpsc::Receiver<ModelEvent>,
    worker: JoinSet<Result<(), omni_cua_model::ModelTransportError>>,
}
impl Turn {
    pub fn start(
        model: Arc<OpenAiCompatibleTransport>,
        request: ModelTurnRequest,
        sink: Option<super::trace::Sink>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(16);
        let mut worker = JoinSet::new();
        worker.spawn(async move {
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
        Ok(Step::Next)
    }

    pub(super) async fn refresh(&mut self) -> Result<(), Failure> {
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
            if self.recheck_window().await? {
                // Even the newest cached frame was sampled before the
                // change was detected. Wait for a later source sample.
                return Ok(());
            }
            self.trace.mark(json!({"event":"refresh","frame_seq":screen.packet.frame_seq,
                "same_pixels":self.evidence.image.as_ref().map(|f| f.fingerprint==screen.fingerprint)}));
            self.evidence.set_frame(screen);
            self.evidence.summary = None;
            self.cancel_summary();
        } else if self.summary.as_ref().is_some_and(|s| s.is_finished())
            && let Some(summary) = self.summary.take()
            && !self.recheck_window().await?
        {
            self.evidence.summary = summary.await.ok().flatten();
        }
        Ok(())
    }
    pub(super) async fn recheck_window(&mut self) -> Result<bool, Failure> {
        let profile = timeout(TIMEOUT, self.node.scan(Default::default()))
            .await
            .map_err(|_| "focus check timed out")?
            .map_err(|_| "focus unavailable")?
            .profile;
        let profile = self.session.models.redacted(profile)?;
        let window = profile.foreground.map(|w| (w.app_id, w.title));
        let moved = window != self.evidence.window
            || json!(profile.display) != self.live_profile["display"];
        let revoked = self.evidence.delivered.iter().any(|r| r.starts_with("ax_"))
            && !self.node.semantics().is_some_and(|s| {
                s.can_share_with_model(&self.session.models.planner.config().model)
            });
        if moved || revoked {
            self.trace
                .mark(json!({"event":"window_changed","revoked":revoked}));
            let cached = self
                .frames
                .as_ref()
                .and_then(|rx| rx.borrow().as_ref().map(|p| p.frame_seq));
            self.evidence.expire_window(cached);
            self.cancel_summary();
            self.pairs.clear();
            self.feedback =
                json!({"error":"window, mapping or permissions changed; inspect again"});
            self.live_profile["display"] = json!(profile.display);
            self.evidence.window = window;
        }
        Ok(moved || revoked)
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
            json!({"roles":tree.nodes.iter().map(|n|(&n.role,n.writable && !n.sensitive)).collect::<std::collections::BTreeSet<_>>()})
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
        let required = json!({"task":task,"device_profile":self.live_profile,"operation_journal_available":models.store.writable(),"dry_run":dry_run,"agents":agents,"decision_format":format,"foreground_window":profile,"accessibility":ax,
            "operations":ops,"observation":self.evidence.frame_info(),"tool_result":self.feedback,"evidence":self.evidence.latest,
            "valid_refs":self.evidence.delivered});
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

    fn settle(&mut self, effects: &[Effect]) -> Result<(), Diagnostic> {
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
            changes.push(fact);
        }
        for (reference, fact) in changes {
            self.session
                .models
                .store
                .update(&self.session.device, &fact.operation_id, |o| {
                    if o.object != super::storage::digest(&fact.object) {
                        return Err("operation target changed");
                    }
                    o.evidence(reference.clone(), fact.conclusion);
                    Ok(())
                })?;
        }
        Ok(())
    }
    async fn infer(
        &mut self,
    ) -> Result<(String, Result<planner::PlannerToolCall, Diagnostic>), Failure> {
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
        let model = self.session.models.planner.clone();
        let limit = model.request_timeout();
        let token = self.control.lock().request(self.epoch)?;
        self.control.save().await?;
        self.valid()?;
        let first = self.pairs.is_empty() && self.errors == 0;
        let mut turn = Turn::start(model, request, self.start_trace(None, first));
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
        self.control.lock().consume(self.epoch, token, checklist)?;
        self.control.save().await?;
        Ok((clean, result))
    }
    pub(super) async fn decision(&mut self) -> Result<Step, Failure> {
        self.refresh().await?;
        if self.evidence.window.is_some()
            || self
                .evidence
                .delivered
                .iter()
                .any(|r| r.starts_with("ax_") || r.starts_with("window_"))
        {
            self.recheck_window().await?;
        }
        let (text, result) = self.infer().await?;
        let call = match result {
            Ok(call) => call,
            Err(e) => return self.correct(e),
        };
        self.valid()?;
        if !matches!(&call.tool, Tool::Inspect(_)) && self.recheck_window().await? {
            return Ok(Step::Next);
        }
        let effects = match &call.tool {
            Tool::Dispatch(d) => d.effects.as_slice(),
            Tool::Report(r) => &r.effects,
            _ => &[],
        };
        if let Err(e) = self.settle(effects) {
            return self.correct(e);
        }
        let call_json: Value = serde_json::from_str(&text).map_err(|_| "invalid Planner JSON")?;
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
                self.dispatch(d, &call.progress).await?
            }
            Tool::Report(r) => {
                let ok = r.status == ResultStatus::Completed;
                if ok {
                    if self.unresolved()? {
                        return self.correct("unresolved operation conflicts with report");
                    }
                    // A periodic keyframe can arrive during inference without
                    // changing the observations that supported this report.
                    let pixels = self.evidence.image.as_ref().map(|f| f.fingerprint);
                    let window = self.evidence.window.clone();
                    let display = self.live_profile["display"].clone();
                    self.refresh().await?;
                    if pixels != self.evidence.image.as_ref().map(|f| f.fingerprint)
                        || window != self.evidence.window
                        || display != self.live_profile["display"]
                    {
                        self.feedback =
                            json!({"error":"new observation available; recheck conditions"});
                        return Ok(Step::Next);
                    }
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
        self.feedback = feedback;
        if self.repeats == self.threshold {
            self.feedback = json!({"feedback":self.feedback,"warning":"no new progress; try a different strategy"})
        }
        self.pairs
            .push(json!({"call":call_json,"return":self.feedback}));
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
