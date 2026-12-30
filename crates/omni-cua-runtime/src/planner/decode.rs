//! A Planner message has two commit boundaries. Decode the envelope before
//! the checklist transaction, and the selected arguments only after it.
use super::*;
use crate::model_protocol::{Fields, VERSION, object, typed};
use serde_json::json;

const QUERIES: &str = "queries: 1..32 objects. Each requires type. screenshot or foreground_window: no other fields. accessibility: required scope active_window|focused_element, optional role/name strings. history: required task_id string, optional offset (integer >=0, default 0), length (1..4096 characters, default 4096). operation_id: owned operation string.";
const DISPATCH: &str = "agent: vision|ax|hybrid from available agents. objective: nonblank string. success_criteria: nonempty array of nonblank strings. constraints: array of nonblank strings, [] allowed. context: string. irreversible: boolean (default false). limits requires timeout_ms: positive integer, can only tighten the deadline. evidence_refs: valid string IDs, default [], no screenshot refs to AX.";
const REPORT: &str = "status: completed|blocked. Nonblank summary string. blocked requires nonblank reason string. A completed report may omit the entire evidence_refs field only if every criterion is verified with current, delivered evidence. Otherwise report evidence_refs as an array of current IDs covering every verified criterion for completion. Never pass null or an empty list to mean omission. For blocked, include evidence_refs; [] only when no evidence was delivered.";
const ENVELOPE: &str = "Nonblank progress string, tool name and arguments object. Follow decision_format for the checklist. No extra fields.";

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Inspect,
    Dispatch,
    Report,
}

pub(super) struct ToolSpec {
    name: &'static str,
    kind: Kind,
    fields: Fields,
    rule: &'static str,
}

pub(super) const INSPECT: ToolSpec = ToolSpec {
    name: "inspect",
    kind: Kind::Inspect,
    fields: Inspection::FIELDS,
    rule: QUERIES,
};
pub(super) const DISPATCH_TOOL: ToolSpec = ToolSpec {
    name: "dispatch_agent",
    kind: Kind::Dispatch,
    fields: Dispatch::FIELDS,
    rule: DISPATCH,
};
const TOOLS: &[ToolSpec] = &[
    INSPECT,
    DISPATCH_TOOL,
    ToolSpec {
        name: "report_task_result",
        kind: Kind::Report,
        fields: Report::FIELDS,
        rule: REPORT,
    },
];

impl ToolSpec {
    pub(super) fn example(&self, agent: Agent) -> Value {
        let (progress, arguments) = match self.kind {
            Kind::Inspect => (
                "Check the current state",
                json!({"queries":[{"type":"foreground_window"}]}),
            ),
            Kind::Dispatch => (
                "Begin the authorized work",
                json!({"agent":agent,"objective":"Stage objective","success_criteria":["Observable result"],"constraints":[]}),
            ),
            Kind::Report => (
                "Report the obstacle",
                json!({"status":"blocked","summary":"Unable to verify","reason":"Missing observation","evidence_refs":["current_ref"]}),
            ),
        };
        json!({"progress":progress,"tool":self.name,"arguments":arguments})
    }
}

pub(super) fn instructions() -> String {
    let mut lines = vec![format!("{VERSION} {} {ENVELOPE}",Proposal::FIELDS.describe()),
        "Tool examples omit the state-dependent checklist. Use the current decision_format and replace placeholders with real evidence. Optional effects on dispatch/report default to []; each requires operation_id, state (confirmed|not_applied), evidence_refs (correlated business evidence IDs).".into()];
    for spec in TOOLS {
        lines.push(format!(
            "{} arguments {} {}\nExample: {}",
            spec.name,
            spec.fields.describe(),
            spec.rule,
            spec.example(Agent::Vision)
        ));
    }
    lines.join("\n")
}

pub(super) fn proposal(text: &str) -> Result<Proposal, Diagnostic> {
    let value = object(text)?;
    for (field, items) in [
        ("criteria", &value["criteria"]),
        ("criteria_updates", &value["criteria_updates"]),
        ("arguments.effects", &value["arguments"]["effects"]),
    ] {
        if let Some(i) = items
            .as_array()
            .and_then(|a| a.iter().position(|i| !i.is_object()))
        {
            return Err(Diagnostic::new(
                "invalid_type",
                format!("{field}[{i}]"),
                "expected object entry",
            ));
        }
    }
    let limits = &value["arguments"]["limits"];
    if !limits.is_null() && !limits.is_object() {
        return Err(Diagnostic::new(
            "invalid_type",
            "arguments.limits",
            "object with positive timeout_ms",
        ));
    }
    let p: Proposal = typed(value, "", ENVELOPE)?;
    if !p.arguments.is_object() {
        return Err(Diagnostic::rule("arguments", "expected an object"));
    }
    if p.progress.trim().is_empty() {
        return Err(Diagnostic::rule("progress", "nonblank progress string"));
    }
    Ok(p)
}

pub(super) fn tool(
    name: &str,
    args: Value,
    delivered: &BTreeSet<String>,
    checklist: &Checklist,
) -> Result<Tool, Diagnostic> {
    let spec = TOOLS.iter().find(|s| s.name == name).ok_or_else(|| {
        Diagnostic::new("unknown_tool", "tool", "choose one advertised Planner tool")
    })?;
    let invalid = |field| Diagnostic::rule(field, spec.rule);
    match spec.kind {
        Kind::Inspect => {
            let q: Inspection = typed(args, "arguments", spec.rule)?;
            if !(1..=32).contains(&q.queries.len()) {
                return Err(invalid("arguments.queries"));
            }
            Ok(Tool::Inspect(q))
        }
        Kind::Dispatch => {
            let d: Dispatch = typed(args, "arguments", spec.rule)?;
            if d.objective.trim().is_empty() {
                return Err(invalid("arguments.objective"));
            }
            if d.success_criteria.is_empty() {
                return Err(invalid("arguments.success_criteria"));
            }
            for (key, items) in [
                ("success_criteria", &d.success_criteria),
                ("constraints", &d.constraints),
            ] {
                if let Some(i) = items.iter().position(|s| s.trim().is_empty()) {
                    return Err(Diagnostic::rule(
                        format!("arguments.{key}[{i}]"),
                        "nonblank string",
                    ));
                }
            }
            if d.limits.as_ref().is_some_and(|l| l.timeout_ms == 0) {
                return Err(invalid("arguments.limits.timeout_ms"));
            }
            if !refs_valid(&d.evidence_refs, delivered)
                || d.agent == Agent::Ax && d.evidence_refs.iter().any(|r| r.starts_with("frame_"))
            {
                return Err(invalid("arguments.evidence_refs"));
            }
            Ok(Tool::Dispatch(d))
        }
        Kind::Report => {
            // Only omission permits derivation. Explicit null and [] still go
            // through the same typed decoder and reference checks as before.
            let mut args = args;
            if args["status"] == "completed" && args.get("evidence_refs").is_none() {
                args["evidence_refs"] = json!(completed_refs(&checklist.items, delivered)?);
            }
            let r: Report = typed(args, "arguments", spec.rule)?;
            if r.summary.trim().is_empty() {
                return Err(invalid("arguments.summary"));
            }
            if r.evidence_refs.is_empty()
                && (r.status == ResultStatus::Completed || !delivered.is_empty())
                || !refs_valid(&r.evidence_refs, delivered)
            {
                return Err(invalid("arguments.evidence_refs"));
            }
            match r.status {
                ResultStatus::Blocked
                    if r.reason.as_deref().is_none_or(|s| s.trim().is_empty()) =>
                {
                    return Err(Diagnostic::new("required", "arguments.reason", REPORT));
                }
                ResultStatus::Completed
                    if checklist.items.values().any(|c| {
                        c.status != Status::Verified
                            || c.evidence_refs
                                .iter()
                                .any(|id| !r.evidence_refs.contains(id))
                    }) =>
                {
                    return Err(Diagnostic::rule(
                        "arguments.evidence_refs",
                        "not all criteria verified and covered",
                    ));
                }
                _ => {}
            }
            Ok(Tool::Report(r))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(spec: &ToolSpec) -> Value {
        let mut v = spec.example(Agent::Vision);
        v["criteria"] = json!([{"id":1,"description":"check"}]);
        v
    }
    fn run(v: &Value) -> Result<PlannerToolCall, Diagnostic> {
        Checklist::default().decide(&v.to_string(), &BTreeSet::from(["current_ref".into()]))
    }
    fn rejected(v: &Value, path: &str) {
        let e = run(v).err().expect("accepted invalid call");
        assert_eq!(e.field, path, "{v} {e:?}");
        assert!(!e.message().contains("PRIVATE_MARKER"));
        assert!(
            !serde_json::to_string(&e)
                .unwrap()
                .contains("PRIVATE_MARKER")
        );
    }

    #[test]
    fn all_planner_examples_round_trip_and_required_fields_are_visible() {
        for spec in TOOLS {
            let sample = complete(spec);
            run(&sample).unwrap();
            for field in Proposal::FIELDS.required {
                let mut v = sample.clone();
                v.as_object_mut().unwrap().remove(*field);
                rejected(&v, field);
            }
            for field in spec.fields.required {
                let mut v = sample.clone();
                v["arguments"].as_object_mut().unwrap().remove(*field);
                rejected(&v, &format!("arguments.{field}"));
            }
            for field in ["description", "id"] {
                let mut v = sample.clone();
                v["criteria"][0].as_object_mut().unwrap().remove(field);
                rejected(&v, &format!("criteria[0].{field}"));
            }
            let mut v = sample.clone();
            v["arguments"]["PRIVATE_MARKER"] = json!("PRIVATE_MARKER");
            rejected(&v, "arguments");
            v = sample;
            v.as_object_mut().unwrap().remove("criteria");
            rejected(&v, "criteria");
        }
    }

    #[test]
    fn limits_references_and_report_conditions_preserve_authority() {
        for n in [0, 1, 32, 33] {
            let mut v = complete(&INSPECT);
            v["arguments"]["queries"] = json!(vec![json!({"type":"foreground_window"}); n]);
            if (1..=32).contains(&n) {
                run(&v).unwrap();
            } else {
                rejected(&v, "arguments.queries");
            }
        }
        for role in ["vision", "ax", "hybrid"] {
            let mut v = complete(&DISPATCH_TOOL);
            v["arguments"]["agent"] = json!(role);
            v["arguments"]["limits"] = json!({"timeout_ms":1});
            run(&v).unwrap();
            for limits in [
                json!({}),
                json!({"timeout_ms":0}),
                json!({"timeout_ms":-1}),
                json!({"timeout_ms":"PRIVATE_MARKER"}),
            ] {
                v["arguments"]["limits"] = limits;
                rejected(&v, "arguments.limits.timeout_ms");
            }
        }
        for (key, value, field) in [
            ("agent", json!("PRIVATE_MARKER"), "agent"),
            ("objective", json!(" "), "objective"),
            ("constraints", json!([""]), "constraints[0]"),
            ("success_criteria", json!([]), "success_criteria"),
            ("limits", json!({"steps":1}), "limits"),
            ("evidence_refs", json!(["PRIVATE_MARKER"]), "evidence_refs"),
        ] {
            let mut v = complete(&DISPATCH_TOOL);
            v["arguments"][key] = value;
            rejected(&v, &format!("arguments.{field}"));
        }
        let mut v = complete(&TOOLS[2]);
        let mut missing_refs = v.clone();
        missing_refs["arguments"]
            .as_object_mut()
            .unwrap()
            .remove("evidence_refs");
        rejected(&missing_refs, "arguments.evidence_refs");
        v["arguments"].as_object_mut().unwrap().remove("reason");
        rejected(&v, "arguments.reason");
        v["arguments"]["status"] = json!("completed");
        v["criteria"][0]["status"] = json!("verified");
        rejected(&v, "criteria[0].evidence_refs");
        v["criteria"][0]["evidence_refs"] = json!(["current_ref"]);
        run(&v).unwrap();
        v["arguments"]["status"] = json!("partial");
        rejected(&v, "arguments.status");
    }

    #[test]
    fn effects_and_nested_duplicates_cannot_hide_ambiguous_input() {
        for key in ["operation_id", "state", "evidence_refs"] {
            let mut v = complete(&DISPATCH_TOOL);
            v["arguments"]["effects"] = json!([{"operation_id":"id","state":"not_applied","evidence_refs":["current_ref"]}]);
            v["arguments"]["effects"][0]
                .as_object_mut()
                .unwrap()
                .remove(key);
            rejected(&v, &format!("arguments.effects[0].{key}"));
        }
        let err = proposal(r#"{"arguments":{"a":"PRIVATE_MARKER","a":"b"}}"#)
            .err()
            .unwrap();
        assert_eq!(err.code, "invalid_object");
        assert!(!err.message().contains("PRIVATE_MARKER"));
    }
}
