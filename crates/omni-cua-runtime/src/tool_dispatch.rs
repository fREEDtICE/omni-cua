//! Managed commands have no address or session arguments. All writes go through
//! the existing turn runner. A call and all its replies occupy one memory entry.
use crate::commands::{self, Observation, Plan};
use crate::frame_wait::{wait_cancelled, wait_disconnected};
use crate::steer::wait_urgent_steer;
use crate::task_context::TurnPerfAcc;
use crate::turn_runner::{
    StreamHandle, TurnDecision, TurnExecFlags, TurnOutcome, TurnRuntime, handle_action_batch_event,
};
use omni_cua_model::ToolCall;
use omni_cua_protocol::{AtomErrorCode, ScanRequest};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default)]
pub(crate) struct Limits {
    reads: u32,
    invalid: u32,
}

pub(crate) struct Group {
    pub calls: Vec<ToolCall>,
    pub content: String,
    pub reasoning: String,
}

impl Group {
    fn record(&self, rt: &mut TurnRuntime<'_, '_>, results: Vec<Value>) {
        let calls = self
            .calls
            .iter()
            .map(|call| {
                json!({"type":"function","id":call.id,
        "function":{"name":call.name,"arguments":call.arguments}})
            })
            .collect::<Vec<_>>();
        let mut assistant = json!({"role":"assistant","content":self.content,"tool_calls":calls});
        if !self.reasoning.is_empty() {
            assistant["reasoning_content"] = json!(self.reasoning);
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
) -> Result<Operation, &'static str> {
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
                return Err("completion requires the latest delivered image reference and summary");
            }
            Ok(Operation::Complete(claim))
        }
        _ => {
            if call.name == "draw_path" && args["duration_ms"] == 0 {
                return Err("use a paced gesture");
            }
            if call.name == "draw_path" && args.get("circle").is_some() {
                if args.get("viewport").is_some() {
                    return Err("viewport is supplied by the current image");
                }
                let size = rt
                    .ctx
                    .completion
                    .request_size(&rt.ctx.active_display_id, true)
                    .ok_or("missing valid viewport for gesture")?;
                args["viewport"] = json!(size);
            }
            let plan = commands::compile(&call.name, args)?.0;
            if let Plan::Batch { atoms, scan: None } = &plan {
                commands::validate_execution(atoms)?;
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
                    return Err("no delivered screenshot for pointer action");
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
    group: Group,
    max_steps: u32,
    flags: &mut TurnExecFlags,
    rt: &mut TurnRuntime<'_, '_>,
    stream: &mut StreamHandle,
    perf: &mut TurnPerfAcc,
    proposal: &crate::completion::Proposal,
) -> Result<(), TurnOutcome> {
    let plans = group
        .calls
        .iter()
        .map(|call| prepare(call, rt, proposal.image))
        .collect::<Result<Vec<_>, _>>()
        .and_then(|plans| {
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
                return Err("issue one action batch or one completion request per turn");
            }
            Ok(plans)
        });
    let operations = match plans {
        Ok(ops) => ops,
        Err(message) => {
            rt.ctx.tools.invalid += 1;
            if rt.ctx.tools.invalid > 3 {
                rt.ctx
                    .fail_and_emit(
                        AtomErrorCode::InternalError,
                        "invalid tool call budget exhausted",
                    )
                    .await;
                return Err(TurnOutcome::Terminated);
            }
            flags.actions_executed = true;
            group.record(
                rt,
                vec![json!({"ok":false,"executed":false,"error":message}); group.calls.len()],
            );
            return Ok(());
        }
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
                group.record(
                    rt,
                    vec![json!({"ok":true,"status":"submitted","frame_seq":claim.frame_seq})],
                );
                flags.decision = Some(TurnDecision::Complete(Some(claim.summary)));
                return Ok(());
            }
            Operation::Command(Plan::Batch { atoms, scan: None }) => {
                perf.note_action_batch();
                rt.mem.working_mut().tool_feedback = Some(Vec::new());
                let outcome = handle_action_batch_event(
                    atoms,
                    Some(group.calls[0].name.clone()),
                    max_steps,
                    flags,
                    rt,
                    stream,
                )
                .await;
                let feedback = rt
                    .mem
                    .working_mut()
                    .tool_feedback
                    .take()
                    .unwrap_or_default();
                if let Some(outcome) = outcome {
                    return Err(outcome);
                }
                let ok = !feedback.iter().any(|s| s.starts_with("action_error"));
                results.push(json!({"ok":ok,"step":rt.ctx.total_steps,"dry_run":rt.ctx.req.dry_run,"feedback":feedback}));
            }
            query => {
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
