//! Typed diagnostics for single-object controls.
use super::control::{Control, Independent, Query, parse, report};
use super::{Agent, json};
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
            report(value.clone(), Agent::Vision, "frame").ok(),
            Some(value)
        );
        assert_eq!(
            report(
                json!({"status":status,"reason":"已给原因"}),
                Agent::Vision,
                "frame"
            )
            .unwrap_err()
            .field,
            "summary"
        );
        assert_eq!(
            report(
                json!({"status":status,"summary":" \t","reason":"已给原因"}),
                Agent::Vision,
                "frame"
            )
            .unwrap_err()
            .field,
            "summary"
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
        .unwrap_err()
        .field,
        "evidence_refs[0]"
    );
    assert_eq!(
        report(
            json!({"status":"completed","summary":"完成","evidence_refs":["frame"]}),
            Agent::Ax,
            "frame"
        )
        .unwrap_err()
        .field,
        "evidence_refs[0]"
    );
}

#[test]
fn report_reports_fixed_field_diagnostics_without_leaking_values() {
    for (value, expected) in [
        (json!({"summary":"secret-summary"}), "status"),
        (json!({"status":"secret-status","summary":"进展"}), "status"),
        (
            json!({"status":"completed","summary":" \t","reason":"secret-reason"}),
            "summary",
        ),
        (
            json!({"status":"completed","summary":"进展","evidence_refs":["secret-ref"]}),
            "evidence_refs[0]",
        ),
        (
            json!({"status":"completed","summary":"进展","extra":"secret-extra"}),
            "$",
        ),
    ] {
        let error = report(value, Agent::Vision, "frame").unwrap_err();
        assert_eq!(error.field, expected);
        assert!(!error.message().contains("secret"));
    }
}

#[test]
fn independent_validation_rejects_extra_fields_and_keeps_recall_semantics() {
    assert!(
        parse(
            Control::History,
            json!({"op":"history","extra":true}),
            Agent::Vision,
            "frame"
        )
        .is_err()
    );
    for bad in [
        json!({"op":"recall"}),
        json!({"op":"recall","extra":true}),
        json!({"op":"recall","other":0}),
        json!({"op":"recall","id":0,"extra":true}),
    ] {
        assert_eq!(
            parse(Control::Recall, bad, Agent::Vision, "frame")
                .err()
                .map(|e| e.field),
            Some("id".into())
        );
    }
    assert!(matches!(
        parse(
            Control::Recall,
            json!({"op":"recall","id":"bad"}),
            Agent::Vision,
            "frame"
        ),
        Ok(Independent::Query(_, Query::Recall(None)))
    ));
    assert!(matches!(
        parse(
            Control::History,
            json!({"op":"history"}),
            Agent::Vision,
            "frame"
        ),
        Ok(Independent::Query(_, Query::History))
    ));
}
