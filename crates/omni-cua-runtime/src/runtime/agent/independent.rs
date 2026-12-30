//! Field validation for standalone history, recall and report instructions.
//! A complete object is validated immediately, while the caller applies it
//! only after the upstream turn ends normally.
use super::super::Failure;
use crate::planner::Agent;
use serde_json::{Value, json};

pub(super) enum Independent {
    Report(Value),
    History,
    Recall(Value),
}

pub(super) fn parse(mut value: Value, role: Agent, frame_id: &str) -> Result<Independent, Failure> {
    let op = value
        .as_object_mut()
        .and_then(|o| o.remove("op"))
        .ok_or("invalid op")?;
    match op.as_str() {
        Some("report") => Ok(Independent::Report(report(value, role, frame_id)?)),
        Some("history") => {
            if value != json!({}) {
                return Err("invalid history query");
            }
            Ok(Independent::History)
        }
        Some("recall")
            if value
                .as_object()
                .is_some_and(|m| m.len() == 1 && m.contains_key("id")) =>
        {
            Ok(Independent::Recall(value))
        }
        Some("recall") => Err("invalid recall query"),
        _ => Err("invalid history query"),
    }
}

fn report(value: Value, role: Agent, frame_id: &str) -> Result<Value, Failure> {
    let Some(map) = value.as_object() else {
        return Err("invalid report fields");
    };
    if map.keys().any(|key| {
        !matches!(
            key.as_str(),
            "status" | "summary" | "reason" | "evidence_refs"
        )
    }) {
        return Err("invalid report fields");
    }
    let Some(status) = map.get("status").and_then(Value::as_str) else {
        return Err("invalid report status");
    };
    if !matches!(
        status,
        "completed" | "blocked" | "uncertain" | "partial" | "unsupported"
    ) {
        return Err("invalid report status");
    }
    let Some(summary) = map.get("summary").and_then(Value::as_str) else {
        return Err("invalid report summary");
    };
    if summary.trim().is_empty() {
        return Err("invalid report summary");
    }
    if map
        .get("reason")
        .is_some_and(|reason| !reason.is_null() && !reason.is_string())
    {
        return Err("invalid report reason");
    }
    if let Some(refs) = map.get("evidence_refs") {
        let Some(refs) = refs.as_array() else {
            return Err("invalid report evidence_refs");
        };
        for id in refs {
            let Some(id) = id.as_str() else {
                return Err("invalid report evidence_refs");
            };
            if role == Agent::Ax || id.is_empty() || id != frame_id {
                return Err("invalid report evidence_refs");
            }
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_requires_non_empty_summary_for_every_status_without_reason() {
        for status in [
            "completed",
            "partial",
            "unsupported",
            "uncertain",
            "blocked",
        ] {
            let value = json!({"status":status,"summary":"进展"});
            assert_eq!(
                report(value.clone(), Agent::Vision, "frame").unwrap(),
                value
            );
            assert_eq!(
                report(
                    json!({"status":status,"reason":"已给原因"}),
                    Agent::Vision,
                    "frame"
                )
                .unwrap_err(),
                "invalid report summary"
            );
            assert_eq!(
                report(
                    json!({"status":status,"summary":" \t","reason":"已给原因"}),
                    Agent::Vision,
                    "frame"
                )
                .unwrap_err(),
                "invalid report summary"
            );
        }
    }

    #[test]
    fn report_preserves_evidence_validation_and_optional_reason() {
        assert!(
            report(
                json!({"status":"partial","summary":"进展","reason":"补充","evidence_refs":["frame"]}),
                Agent::Vision,
                "frame"
            )
            .is_ok()
        );
        assert_eq!(
            report(
                json!({"status":"completed","summary":"完成","evidence_refs":["other"]}),
                Agent::Vision,
                "frame"
            )
            .unwrap_err(),
            "invalid report evidence_refs"
        );
        assert_eq!(
            report(
                json!({"status":"completed","summary":"完成","evidence_refs":["frame"]}),
                Agent::Ax,
                "frame"
            )
            .unwrap_err(),
            "invalid report evidence_refs"
        );
    }

    #[test]
    fn report_reports_fixed_field_diagnostics_without_leaking_values() {
        for (value, expected) in [
            (json!({"summary":"secret-summary"}), "invalid report status"),
            (
                json!({"status":"secret-status","summary":"进展"}),
                "invalid report status",
            ),
            (
                json!({"status":"completed","summary":" \t","reason":"secret-reason"}),
                "invalid report summary",
            ),
            (
                json!({"status":"completed","summary":"进展","evidence_refs":["secret-ref"]}),
                "invalid report evidence_refs",
            ),
            (
                json!({"status":"completed","summary":"进展","extra":"secret-extra"}),
                "invalid report fields",
            ),
        ] {
            let error = report(value, Agent::Vision, "frame").unwrap_err();
            assert_eq!(error, expected);
            assert!(!error.contains("secret"));
        }
    }

    #[test]
    fn independent_validation_rejects_extra_fields_and_keeps_recall_semantics() {
        assert!(parse(json!({"op":"history","extra":true}), Agent::Vision, "frame").is_err());
        for bad in [
            json!({"op":"recall"}),
            json!({"op":"recall","extra":true}),
            json!({"op":"recall","other":0}),
            json!({"op":"recall","id":0,"extra":true}),
        ] {
            assert_eq!(
                parse(bad, Agent::Vision, "frame").err(),
                Some("invalid recall query")
            );
        }
        assert!(matches!(
            parse(json!({"op":"recall","id":"bad"}), Agent::Vision, "frame"),
            Ok(Independent::Recall(value)) if value == json!({"id":"bad"})
        ));
        assert!(matches!(
            parse(json!({"op":"history"}), Agent::Vision, "frame"),
            Ok(Independent::History)
        ));
    }
}
