//! Managed commands have no address or session arguments. All writes go through
//! the existing turn runner. A call and all its replies occupy one memory entry.
use crate::commands::{self, Observation, Plan};
use crate::frame_wait::{wait_cancelled, wait_disconnected};
use crate::playbook::Correction;
use crate::steer::wait_urgent_steer;
use crate::task_context::TurnPerfAcc;
use crate::turn_runner::{
    StreamHandle, TurnDecision, TurnExecFlags, TurnOutcome, TurnRuntime, handle_action_batch_event,
};
use omni_cua_model::{ModelEvent, ToolCall};
use omni_cua_protocol::{AtomErrorCode, AtomOp, PointerButton, ScanRequest};
use serde::Deserialize;
use serde_json::{Value, json};

const CLICK_FEEDBACK: &str = "click_check: Injection ok is not proof of a hit (injection only). Use the returned image to compare the actual change or error value with the expected result; if it deviates, do not retry this point or blindly append/clear. Confirm focus and partial success, then switch safely to direct input or named keys when allowed. Explicit repeated clicks remain valid.";

fn single_click(atoms: &[AtomOp]) -> bool {
    matches!(
        atoms,
        [
            AtomOp::PointerMove { pointer_id: 0, .. },
            AtomOp::PointerDown {
                button: PointerButton::Left,
                pointer_id: 0,
            },
            AtomOp::PointerUp {
                button: PointerButton::Left,
                pointer_id: 0,
            },
        ] | [
            AtomOp::PointerMove { pointer_id: 0, .. },
            AtomOp::PointerDown {
                button: PointerButton::Left,
                pointer_id: 0,
            },
            AtomOp::Sleep { ms: 30 },
            AtomOp::PointerUp {
                button: PointerButton::Left,
                pointer_id: 0,
            },
        ]
    )
}

#[derive(Default)]
pub(crate) struct Limits {
    reads: u32,
    invalid: u32,
    pub(crate) corrections: u8,
    pub(crate) correction_after: Option<u64>,
}

struct PlanError {
    message: &'static str,
    hint: Option<String>,
    reason: &'static str,
    tool: &'static str,
    index: Option<usize>,
    correctable: bool,
}

impl PlanError {
    fn new(message: &'static str, reason: &'static str) -> Self {
        Self {
            message,
            hint: None,
            reason,
            tool: "unknown",
            index: None,
            correctable: false,
        }
    }

    fn at(mut self, index: usize, tool: &'static str) -> Self {
        self.index = Some(index);
        self.tool = tool;
        self
    }

    fn with_tool(mut self, tool: &'static str) -> Self {
        self.tool = tool;
        self
    }

    fn with_correctable(mut self, correctable: bool) -> Self {
        self.correctable = correctable;
        self
    }

    fn feedback(&self) -> String {
        match &self.hint {
            Some(hint) => format!("{}; {hint}", self.message),
            None => self.message.to_owned(),
        }
    }
}

impl From<&'static str> for PlanError {
    fn from(message: &'static str) -> Self {
        Self::new(message, "invalid_arguments")
    }
}

impl From<commands::CompileError> for PlanError {
    fn from(error: commands::CompileError) -> Self {
        Self {
            message: error.message,
            hint: error.hint,
            reason: error.reason,
            tool: "unknown",
            index: None,
            correctable: false,
        }
    }
}

fn tool_type(name: &str) -> &'static str {
    match name {
        "read_skill" => "read_skill",
        "get_current_screen" => "get_current_screen",
        "report_stagnation" => "report_stagnation",
        "propose_completion" => "propose_completion",
        _ => commands::commands()
            .into_iter()
            .find(|command| command.name == name)
            .map_or("unknown", |command| command.name),
    }
}

struct Group {
    calls: Vec<ToolCall>,
    source: Source,
}

enum Source {
    Native { content: String, reasoning: String },
    Playbook(String),
}

impl Group {
    fn plans(
        &self,
        rt: &TurnRuntime<'_, '_>,
        image: Option<u64>,
    ) -> Result<Vec<Operation>, PlanError> {
        let plans = self
            .calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                prepare(call, rt, image).map_err(|error| error.at(index, tool_type(&call.name)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if plans.len() > 1
            && plans.iter().any(|p| {
                matches!(
                    p,
                    Operation::Stagnated(_)
                        | Operation::Complete(_)
                        | Operation::Command(Plan::Batch { scan: None, .. })
                )
            })
        {
            return Err(PlanError::new(
                "issue one action batch or one completion request per turn",
                "invalid_group",
            )
            .with_tool("group"));
        }
        Ok(plans)
    }

    async fn reject(
        &self,
        error: PlanError,
        rt: &mut TurnRuntime<'_, '_>,
        flags: &mut TurnExecFlags,
    ) -> Result<(), TurnOutcome> {
        let reason = if let Source::Playbook(line) = &self.source {
            if error.correctable {
                flags.decision = Some(TurnDecision::Correct(Correction::invalid(line)));
                return Ok(());
            }
            error.message
        } else {
            rt.ctx.tools.invalid += 1;
            let attempt = rt.ctx.tools.invalid;
            let terminal = attempt > 3;
            trace_rejection(rt, error.tool, error.reason, terminal);
            if !terminal {
                flags.actions_executed = true;
                let feedback = error.feedback();
                let failed = error.index;
                let results = self
                    .calls
                    .iter()
                    .enumerate()
                    .map(|(index, _)| {
                        let message = if failed.is_some_and(|failed| failed != index) {
                            "not executed; another call in this group was rejected".to_owned()
                        } else {
                            feedback.clone()
                        };
                        json!({"ok":false,"executed":false,"error":message})
                    })
                    .collect();
                self.record(rt, results);
                return Ok(());
            }
            "invalid tool call budget exhausted"
        };
        rt.ctx
            .fail_and_emit(AtomErrorCode::InternalError, reason)
            .await;
        Err(TurnOutcome::Terminated)
    }

    fn record(&self, rt: &mut TurnRuntime<'_, '_>, results: Vec<Value>) {
        let (content, reasoning) = match &self.source {
            Source::Native { content, reasoning } => (content, reasoning),
            Source::Playbook(line) => {
                let memory = rt.mem.working_mut();
                if let Some(result) = results.first() {
                    memory.archive.command(line, result);
                }
                memory.append_turn("assistant", format!("{line}\n"));
                memory.append_turn("user", format!("command_result: {}", json!(results)));
                rt.mem.sync_status();
                return;
            }
        };
        let calls = self
            .calls
            .iter()
            .map(|call| {
                json!({"type":"function","id":call.id,
        "function":{"name":call.name,"arguments":call.arguments}})
            })
            .collect::<Vec<_>>();
        let mut assistant = json!({"role":"assistant","content":content,"tool_calls":calls});
        if !reasoning.is_empty() {
            assistant["reasoning_content"] = json!(reasoning);
        }
        let mut group = vec![assistant];
        for (call, result) in self.calls.iter().zip(results) {
            group.push(json!({"role":"tool","tool_call_id":call.id,"content":result.to_string()}));
        }
        rt.mem
            .working_mut()
            .append_turn("tool_group", json!(group).to_string());
        rt.mem.sync_status();
    }
}

fn trace_rejection(
    rt: &TurnRuntime<'_, '_>,
    tool: &'static str,
    reason: &'static str,
    terminal: bool,
) {
    let turn = rt.ctx.turn_count;
    if let Some(trace) = &rt.ctx.diagnostics {
        trace.record(
            turn,
            &json!({"event":"tool_rejection","tool":tool,"reason":reason,"terminal":terminal}),
            &rt.ctx.exact_secrets,
        );
    }
    rt.ctx.trace(
        "tool_rejection",
        json!({"turn":turn,"tool":tool,"reason":reason,"terminal":terminal}),
    );
}

enum Operation {
    Screen,
    Local(Value),
    Command(Plan),
    Complete(Claim),
    Stagnated(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    summary: String,
    frame_seq: u64,
}

fn prepare(
    call: &ToolCall,
    rt: &TurnRuntime<'_, '_>,
    image: Option<u64>,
) -> Result<Operation, PlanError> {
    let mut args: Value = commands::arguments(&call.arguments)?;
    let fields = args.as_object().ok_or("expected object")?;
    match call.name.as_str() {
        "read_skill" if fields.len() == 1 => {
            let text = args["name"]
                .as_str()
                .and_then(commands::read_skill)
                .ok_or("unknown skill")?;
            Ok(Operation::Local(json!({"skill":text})))
        }
        "get_current_screen" if fields.is_empty() => Ok(Operation::Screen),
        "report_stagnation" if fields.len() == 1 => {
            let reason = args["reason"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or("missing stagnation reason")?;
            Ok(Operation::Stagnated(reason.into()))
        }
        "propose_completion" => {
            let claim: Claim =
                serde_json::from_value(args).map_err(|_| "invalid completion proposal")?;
            if claim.summary.trim().is_empty() || Some(claim.frame_seq) != image {
                return Err(
                    "completion requires the latest delivered image reference and summary".into(),
                );
            }
            Ok(Operation::Complete(claim))
        }
        _ => {
            if call.name == "draw_path" && args["duration_ms"] == 0 {
                return Err("use a paced gesture".into());
            }
            if call.name == "draw_path" && args.get("circle").is_some() {
                if args.get("viewport").is_some() {
                    return Err("viewport is supplied by the current image".into());
                }
                let size = rt
                    .ctx
                    .completion
                    .request_size(&rt.ctx.active_display_id, true)
                    .ok_or("missing valid viewport for gesture")?;
                args["viewport"] = json!(size);
            }
            // Only syntax/argument errors qualify. Never convert a rejected
            // open target, missing viewport or execution safeguard into a retry.
            let plan = commands::compile_detailed(&call.name, args)
                .map_err(|error| {
                    PlanError::from(error).with_correctable(matches!(
                        call.name.as_str(),
                        "press_key" | "key_combo" | "drag"
                    ))
                })?
                .0;
            if let Plan::Batch { atoms, scan: None } = &plan {
                commands::validate_execution(atoms)
                    .map_err(|message| PlanError::new(message, "invalid_execution"))?;
                if image.is_none()
                    && atoms.iter().any(|op| {
                        matches!(
                            op,
                            omni_cua_protocol::AtomOp::PointerMove { .. }
                                | omni_cua_protocol::AtomOp::PointerDown { .. }
                                | omni_cua_protocol::AtomOp::Wheel { .. }
                        )
                    })
                {
                    return Err("no delivered screenshot for pointer action".into());
                }
            }
            Ok(Operation::Command(plan))
        }
    }
}

async fn read(rt: &mut TurnRuntime<'_, '_>, op: Operation) -> Result<Value, TurnOutcome> {
    let device = rt.ctx.device;
    let work = async {
        let result = match op {
            Operation::Local(v) => Ok(v),
            Operation::Command(Plan::Observe(Observation::ListDisplays {})) => {
                device.list_displays().await.map(|d| json!({"displays":d}))
            }
            Operation::Command(Plan::Observe(Observation::GetForegroundApp {})) => device
                .scan(ScanRequest::default())
                .await
                .map(|s| json!({"foreground":s.profile.foreground})),
            Operation::Command(Plan::Observe(Observation::LocateAppDisplay { app_id })) => device
                .locate_app_display(Some(&app_id))
                .await
                .map(|id| json!({"display_id":id})),
            Operation::Command(Plan::Batch {
                scan: Some(req), ..
            }) => device.scan(req).await.map(|s| json!(s)),
            _ => return Err(AtomErrorCode::InternalError),
        };
        match result {
            Ok(data) => Ok(json!({"ok":true,"data":data})),
            Err(e) => {
                let code = crate::task_context::map_device_error(&e).0;
                match code {
                    AtomErrorCode::PermissionDenied
                    | AtomErrorCode::UnsupportedOnPlatform
                    | AtomErrorCode::AppNotFound => Ok(json!({"ok":false,"error":code})),
                    _ => Err(code),
                }
            }
        }
    };
    query(rt, work).await
}

pub(crate) async fn query<T>(
    rt: &mut TurnRuntime<'_, '_>,
    work: impl Future<Output = Result<T, AtomErrorCode>>,
) -> Result<T, TurnOutcome> {
    let (urgent, hub) = rt.steer.split_mut();
    tokio::select! {
        biased;
        _=wait_cancelled(rt.ctx.cancel_rx,rt.ctx.sdk_cancel_rx)=>{
            rt.ctx.cancel_and_emit().await; Err(TurnOutcome::Terminated)
        }
        _=wait_disconnected(rt.frame_rx)=>{
            rt.ctx.video_disconnected().await; Err(TurnOutcome::Terminated)
        }
        _=tokio::time::sleep_until(rt.ctx.deadline)=>{
            rt.ctx.fail_and_emit(AtomErrorCode::InternalError,"task exceeded timeout_ms during query").await;
            Err(TurnOutcome::Terminated)
        }
        _=wait_urgent_steer(urgent,hub)=>Err(TurnOutcome::UrgentSteer{interrupted_atoms:false,stage:"tool_query"}),
        value=work=>match value{
            Ok(data)=>Ok(data),
            Err(code)=>{
                if code==AtomErrorCode::Cancelled{rt.ctx.cancel_and_emit().await;}
                else{rt.ctx.fail_and_emit(code,"device query failed").await;}
                Err(TurnOutcome::Terminated)
            }
        }
    }
}

pub(crate) async fn dispatch(
    event: ModelEvent,
    max_steps: u32,
    flags: &mut TurnExecFlags,
    rt: &mut TurnRuntime<'_, '_>,
    stream: &mut StreamHandle,
    perf: &mut TurnPerfAcc,
    proposal: &crate::completion::Proposal,
) -> Result<(), TurnOutcome> {
    if let ModelEvent::CommandLine(line) = &event
        && let Some(op) = crate::archive::Read::parse(line)
    {
        return recall(rt, flags, line, op, proposal).await;
    }
    if flags.actions_executed && matches!(&event,ModelEvent::CommandLine(line) if line=="#look") {
        flags.observe = true;
        return Ok(());
    }
    let group = match event {
        ModelEvent::CommandLine(line) => {
            let Ok(call) = crate::playbook::command(&line, proposal) else {
                flags.decision = Some(TurnDecision::Correct(Correction::invalid(&line)));
                return Ok(());
            };
            Group {
                calls: vec![call],
                source: Source::Playbook(line),
            }
        }
        ModelEvent::ToolCalls {
            calls,
            content,
            reasoning,
        } => Group {
            calls,
            source: Source::Native { content, reasoning },
        },
        _ => {
            rt.ctx
                .fail_and_emit(AtomErrorCode::InternalError, "expected a command")
                .await;
            return Err(TurnOutcome::Terminated);
        }
    };
    let playbook = matches!(group.source, Source::Playbook(_));
    let operations = match group.plans(rt, proposal.image) {
        Ok(ops) => ops,
        Err(error) => return group.reject(error, rt, flags).await,
    };
    let update = if operations.iter().any(|op| matches!(op, Operation::Screen)) {
        rt.newer_screen(proposal.image).await?
    } else {
        None
    };
    let reused = update.as_ref().is_none_or(|(frame, img)| {
        rt.ctx
            .reusable_image(rt.mem.working_mut(), frame, img)
            .is_some()
    });
    let mut results = Vec::new();
    for op in operations {
        match op {
            Operation::Stagnated(reason) => {
                group.record(rt, vec![json!({"ok":true,"status":"stagnated"})]);
                flags.decision = Some(TurnDecision::Stagnated(reason));
                return Ok(());
            }
            Operation::Complete(claim) => {
                if !playbook {
                    group.record(
                        rt,
                        vec![json!({"ok":true,"status":"submitted","frame_seq":claim.frame_seq})],
                    );
                }
                flags.decision = Some(TurnDecision::Complete(Some(claim.summary)));
                return Ok(());
            }
            Operation::Command(Plan::Batch { atoms, scan: None }) => {
                perf.note_action_batch();
                let click = single_click(&atoms);
                let feedback = execute_action_batch(
                    atoms,
                    group.calls[0].name.clone(),
                    max_steps,
                    flags,
                    rt,
                    stream,
                )
                .await?;
                results.push(batch_result(feedback, click, playbook, flags, rt));
            }
            query => {
                flags.observe = playbook;
                rt.ctx.tools.reads += 1;
                if rt.ctx.tools.reads > 32 {
                    rt.ctx
                        .fail_and_emit(
                            AtomErrorCode::InternalError,
                            "read-only tool budget exhausted",
                        )
                        .await;
                    return Err(TurnOutcome::Terminated);
                }
                flags.actions_executed = true;
                let result = if matches!(query, Operation::Screen) {
                    let display = &rt.ctx.active_display_id;
                    let screen = match &update {
                        Some((frame, _)) => Some((frame.frame_seq, (frame.width, frame.height))),
                        None => proposal.image.zip(rt.ctx.completion.frame_size(display)),
                    };
                    match screen {
                        Some((seq, size)) => {
                            json!({"ok":true,"data":{"frame_seq":seq,"display_id":display,
                            "reused":reused,"size":size}})
                        }
                        None => json!({"ok":false,"error":"no delivered image"}),
                    }
                } else {
                    read(rt, query).await?
                };
                if let Some(call) = group.calls.get(results.len()) {
                    rt.ctx.completion.evidence.queried(call, &result);
                }
                results.push(result);
            }
        }
    }
    group.record(rt, results);
    if let Some(screen) = update {
        rt.deliver_screen(screen).await?;
    }
    Ok(())
}

async fn execute_action_batch(
    atoms: Vec<AtomOp>,
    name: String,
    max_steps: u32,
    flags: &mut TurnExecFlags,
    rt: &mut TurnRuntime<'_, '_>,
    stream: &mut StreamHandle,
) -> Result<Vec<String>, TurnOutcome> {
    rt.mem.working_mut().tool_feedback = Some(Vec::new());
    let outcome = handle_action_batch_event(atoms, Some(name), max_steps, flags, rt, stream).await;
    let feedback = rt
        .mem
        .working_mut()
        .tool_feedback
        .take()
        .unwrap_or_default();
    if let Some(outcome) = outcome {
        return Err(outcome);
    }
    Ok(feedback)
}

fn batch_result(
    mut feedback: Vec<String>,
    click: bool,
    playbook: bool,
    flags: &mut TurnExecFlags,
    rt: &TurnRuntime<'_, '_>,
) -> Value {
    let ok = !feedback.iter().any(|s| s.starts_with("action_error"));
    if ok && click && !playbook && !rt.ctx.req.dry_run {
        feedback.push(CLICK_FEEDBACK.to_owned());
    }
    if playbook && ok && !rt.ctx.req.dry_run {
        flags.playbook_executed += 1;
    }
    flags.observe = playbook && (!ok || flags.has_os_open);
    json!({"ok":ok,"step":rt.ctx.total_steps,"dry_run":rt.ctx.req.dry_run,"feedback":feedback})
}

async fn recall(
    rt: &mut TurnRuntime<'_, '_>,
    flags: &mut TurnExecFlags,
    line: &str,
    op: crate::archive::Read,
    proposal: &crate::completion::Proposal,
) -> Result<(), TurnOutcome> {
    flags.observe = true;
    if flags.actions_executed {
        return Ok(());
    }
    rt.ctx.tools.reads += 1;
    if rt.ctx.tools.reads > 32 {
        rt.ctx
            .fail_and_emit(
                AtomErrorCode::InternalError,
                "read-only tool budget exhausted",
            )
            .await;
        return Err(TurnOutcome::Terminated);
    }
    let pending = rt.mem.working_mut().archive.read(op);
    let result = query(rt, async { Ok(pending.await) }).await?;
    let memory = rt.mem.working_mut();
    memory.append_turn("assistant", format!("{line}\n"));
    let reply = crate::archive::reply(
        result,
        proposal,
        &rt.ctx.completion,
        rt.ctx.context_config.max_context_images,
    );
    memory.recall_pair = reply.len() == 2;
    for message in reply {
        let key = memory.append_turn("user", message.content);
        if let Some(image) = message.image {
            memory.turn_images.insert(key, image);
        }
    }
    flags.actions_executed = true;
    rt.mem.sync_status();
    Ok(())
}
