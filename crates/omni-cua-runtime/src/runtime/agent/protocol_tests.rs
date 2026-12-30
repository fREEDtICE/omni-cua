//! Check the actual system message received by the isolated HTTP adapter.
#[cfg(test)]
pub(in crate::runtime) use cases::check_received;

#[cfg(test)]
mod cases {
    use super::super::*;
    use omni_cua_protocol::TargetOs;
    use std::collections::BTreeSet;

    pub(in crate::runtime) fn check_received(name: &str, system: &str) {
        let role: Agent = serde_json::from_value(json!(name)).unwrap();
        let mut controls = BTreeSet::new();
        let mut devices = BTreeSet::new();
        for line in system.lines() {
            if let Some(raw) = line.strip_prefix("Example: ") {
                let mut sample = record(raw).unwrap();
                let kind = control::classify(&sample).unwrap();
                let op = sample.as_object_mut().unwrap().remove("op").unwrap();
                assert!(controls.insert(op.as_str().unwrap().to_owned()));
                assert_eq!(record(&sample.to_string()).unwrap_err().field, "op");
                match kind {
                    Control::Report => {
                        control::report(sample, role, "current").unwrap();
                    }
                    Control::Look | Control::End => assert_eq!(sample, json!({})),
                    Control::History | Control::Recall => {
                        let value = control::query(kind, &sample)
                            .unwrap()
                            .resolve(&[json!({"record":0})]);
                        assert!(value.get("error").is_none());
                    }
                }
            } else if line.starts_with('{') {
                let sample = record(line).unwrap();
                let op = sample["op"].as_str().unwrap();
                assert!(devices.insert(op.to_owned()));
                assert!(control::classify(&sample).is_none());
                check_device(role, op, &sample);
            }
        }
        assert_eq!(controls.len(), 5);
        assert_eq!(
            devices.len(),
            match role {
                Agent::Hybrid => 11,
                Agent::Vision => 10,
                Agent::Ax => 1,
            }
        );
    }

    fn check_device(role: Agent, op: &str, sample: &Value) {
        let handler = tools::resolve(role, op).unwrap();
        let mut args = sample.clone();
        args.as_object_mut().unwrap().remove("op");
        assert_eq!(record(&args.to_string()).unwrap_err().field, "op");
        let validate = |args: Value| -> Result<(), Failure> {
            match handler {
                tools::Handler::SetValue => tools::ax_fields(&args).map(|_| ()),
                tools::Handler::Physical(name) => {
                    let Plan::Batch { atoms, .. } = commands::compile(name, args)?.0 else {
                        panic!("unexpected plan")
                    };
                    tools::check_target(TargetOs::Macos, &atoms)?;
                    commands::validate_execution(&atoms)
                }
            }
        };
        validate(args.clone()).unwrap();
        for key in args.as_object().unwrap().keys() {
            let mut invalid = args.clone();
            invalid.as_object_mut().unwrap().remove(key);
            if matches!(key.as_str(), "query" | "pointer_id") {
                validate(invalid).unwrap();
            } else {
                assert!(validate(invalid).is_err(), "{op} needs {key}");
            }
        }
        args["PRIVATE_MARKER"] = json!("PRIVATE_MARKER");
        assert!(validate(args).is_err(), "{op}");
    }

    #[test]
    fn stage_conditions_history_and_delegated_references_are_enforced_without_leaks() {
        for status in [
            "completed",
            "partial",
            "unsupported",
            "uncertain",
            "blocked",
        ] {
            let field = "summary";
            for missing in [Value::Null, json!(" "), json!(false)] {
                let mut r = json!({"status":status});
                r[field] = missing;
                assert_eq!(
                    control::report(r, Agent::Vision, "f").unwrap_err().field,
                    field
                );
            }
            let mut r = json!({"status":status});
            r[field] = json!("observed");
            assert!(control::report(r.clone(), Agent::Ax, "f").is_ok());
            r["evidence_refs"] = json!(["f"]);
            assert!(control::report(r.clone(), Agent::Vision, "f").is_ok());
            assert!(control::report(r.clone(), Agent::Ax, "f").is_err());
            assert!(control::report(r, Agent::Hybrid, "expired").is_err());
        }
        for r in [
            json!({}),
            json!({"status":"PRIVATE_MARKER","summary":"observed"}),
        ] {
            let e = control::report(r, Agent::Ax, "").unwrap_err();
            assert_eq!(e.field, "status");
            assert!(!e.message().contains("PRIVATE_MARKER"));
        }
        assert!(control::query(Control::Recall, &json!({})).is_err());
        assert!(control::query(Control::History, &json!({"id":0})).is_err());
        for id in [json!(0), json!(-1), json!("PRIVATE_MARKER")] {
            let r = control::query(Control::Recall, &json!({"id":id}))
                .unwrap()
                .resolve(&[]);
            assert_eq!(r["diagnostic"]["field"], "id");
            assert!(!r.to_string().contains("PRIVATE_MARKER"));
        }
    }
}
