//! Native tool rejection feedback, group budget, and redacted diagnostics.
use super::*;
use std::fs;
use std::path::Path;

fn calls_reply(calls: Vec<Value>) -> String {
    let fragments: Vec<Value> = calls
        .into_iter()
        .enumerate()
        .map(|(index, mut call)| {
            call["index"] = json!(index);
            call
        })
        .collect();
    let first = json!({"choices":[{"index":0,"delta":{"tool_calls":fragments}}]});
    let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3000,"completion_tokens":10}});
    format!("data: {first}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
}

fn tool_result(request: &Value) -> Value {
    let messages = request["messages"].as_array().unwrap();
    let last = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    serde_json::from_str(last["content"].as_str().unwrap()).unwrap()
}

fn tool_result_by_id(request: &Value, id: &str) -> Value {
    let messages = request["messages"].as_array().unwrap();
    let message = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
        .unwrap();
    serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
}

fn rejection_rows(root: &Path) -> Vec<Value> {
    let mut dirs: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .flat_map(|dir| {
            fs::read_to_string(dir.join("events.jsonl"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|row| row["event"]["event"] == "tool_rejection")
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn native_rejections_point_to_fields_and_allow_corrected_execution() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run(
        dev.clone(),
        "reject invalid native calls then run corrected input",
        vec![
            reply(call(
                "bad-atoms",
                "execute_atoms",
                json!({"atoms":[{"op":"click","x":0.313,"y":0.523}]}),
            )),
            reply(call("bad-click", "click", json!({"x":402,"y":530}))),
            reply(call("bad-key", "press_key", json!({"key":"c"}))),
            reply(call(
                "fixed-atoms",
                "execute_atoms",
                json!({"atoms":[
                    {"op":"key_down","key":{"char":"1"}},
                    {"op":"key_up","key":{"char":"1"}}
                ]}),
            )),
            reply(call("fixed-click", "click", json!({"x":0.3,"y":0.6}))),
            reply(call("fixed-key", "press_key", json!({"key":{"char":"c"}}))),
            reply(call(
                "stop",
                "report_stagnation",
                json!({"reason":"checked corrected input"}),
            )),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_stagnated");
    assert_eq!(requests.len(), 7);

    for (index, tokens) in [
        (
            1,
            &[
                "execute_atoms.atoms[].op",
                "primitive",
                "click",
                "standalone",
            ][..],
        ),
        (
            2,
            &["click.x", "click.y", "[0,1]", "full screen", "pixels"][..],
        ),
        (
            3,
            &["press_key.key", "named key", "enter", "{\"char\":\"a\"}"][..],
        ),
    ] {
        let result = tool_result(&requests[index]);
        assert_eq!(result["ok"], false);
        assert_eq!(result["executed"], false);
        let error = result["error"].as_str().unwrap();
        for token in tokens {
            assert!(error.contains(token), "missing {token}: {error}");
        }
        if index == 1 {
            assert!(!error.contains("press_key"), "{error}");
        }
    }
    for index in [4, 5, 6] {
        let result = tool_result(&requests[index]);
        assert_eq!(result["ok"], true);
        assert!(result.get("error").is_none());
    }
    let ops = dev.received.lock().unwrap().clone();
    assert_eq!(ops.len(), 9, "{ops:?}");
    assert!(ops.contains(&json!({"op":"key_down","key":{"char":"1"}})));
    assert!(ops.contains(&json!({"op":"key_up","key":{"char":"1"}})));
    assert!(
        ops.iter()
            .any(|op| op["op"] == "pointer_down" && op["button"] == "left")
    );
    assert!(
        ops.iter()
            .any(|op| op["op"] == "key_down" && op["key"] == json!({"char":"c"}))
    );
}

#[tokio::test]
async fn native_rejections_do_not_misattribute_unrelated_errors() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run_with_check(
        1,
        dev.clone(),
        "keep generic errors for unrelated argument failures",
        vec![
            reply(call(
                "bad-atom",
                "execute_atoms",
                json!({"atoms":[{"op":"pointer_move","x":0.5}]}),
            )),
            reply(call(
                "extra-click",
                "click",
                json!({"x":0.3,"y":0.6,"extra":true}),
            )),
            reply(call(
                "extra-key",
                "press_key",
                json!({"key":"enter","extra":true}),
            )),
            reply(done()),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert!(dev.received.lock().unwrap().is_empty());
    let atom_error = tool_result(&requests[1])["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(atom_error, "invalid atom arguments");
    for index in [2, 3] {
        let result = tool_result(&requests[index]);
        assert_eq!(result["ok"], false);
        assert_eq!(result["executed"], false);
        assert_eq!(
            result["error"], "unknown command or invalid arguments",
            "{result}"
        );
    }
}

#[tokio::test]
async fn native_nested_atom_hint_names_only_the_offending_tool() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run(
        dev.clone(),
        "name the standalone tool that was nested",
        vec![
            reply(call(
                "nested-key",
                "execute_atoms",
                json!({"atoms":[{"op":"press_key","key":{"char":"1"}}]}),
            )),
            reply(call(
                "nested-drag",
                "execute_atoms",
                json!({"atoms":[{"op":"drag","from":[0.2,0.5],"to":[0.8,0.5],"duration_ms":100}]}),
            )),
            reply(call(
                "stop",
                "report_stagnation",
                json!({"reason":"checked nested hints"}),
            )),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_stagnated");
    assert!(dev.received.lock().unwrap().is_empty());
    let key_error = tool_result(&requests[1])["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        key_error.contains("execute_atoms.atoms[].op"),
        "{key_error}"
    );
    assert!(key_error.contains("press_key"), "{key_error}");
    assert!(key_error.contains("standalone"), "{key_error}");
    assert!(!key_error.contains("click"), "{key_error}");
    let drag_error = tool_result(&requests[2])["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(drag_error.contains("drag"), "{drag_error}");
    assert!(drag_error.contains("standalone"), "{drag_error}");
    assert!(!drag_error.contains("click"), "{drag_error}");
    assert!(!drag_error.contains("press_key"), "{drag_error}");
}

#[tokio::test]
async fn native_group_rejection_feedback_stays_bound_to_the_failing_call() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run(
        dev.clone(),
        "bind rejection feedback to the failing call",
        vec![
            calls_reply(vec![
                call("good", "click", json!({"x":0.3,"y":0.6})),
                call("bad", "click", json!({"x":402,"y":530})),
            ]),
            reply(call(
                "stop",
                "report_stagnation",
                json!({"reason":"checked group feedback"}),
            )),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_stagnated");
    assert!(dev.received.lock().unwrap().is_empty());
    let good = tool_result_by_id(&requests[1], "good");
    assert_eq!(good["ok"], false);
    assert_eq!(good["executed"], false);
    assert_eq!(
        good["error"],
        "not executed; another call in this group was rejected"
    );
    let bad = tool_result_by_id(&requests[1], "bad");
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["executed"], false);
    let error = bad["error"].as_str().unwrap();
    for token in ["click.x", "click.y", "[0,1]", "full screen"] {
        assert!(error.contains(token), "missing {token}: {error}");
    }
}

#[tokio::test]
async fn native_rejections_record_redacted_turn_tool_and_reason_evidence() {
    let root = tempfile::tempdir().unwrap();
    let dev = MockRemoteDevice::new();
    let six_clicks: Vec<Value> = (0..6)
        .map(|i| json!({"op":"click","x":0.1 + i as f64 / 20.0,"y":0.2}))
        .collect();
    let responses = [
        reply(call("g1", "execute_atoms", json!({"atoms":six_clicks}))),
        reply(call("ok", "text_input", json!({"text":"ok"}))),
        reply(call(
            "id-secret-marker",
            "secret_tool_marker",
            json!({"private":"SECRET_MARKER","token":"SECRET_MARKER"}),
        )),
        calls_reply(vec![
            call("first-id", "text_input", json!({"text":"SHOULD_NOT_RUN"})),
            call("bad-id", "press_key", json!({"key":"c"})),
        ]),
        calls_reply(vec![
            call(
                "terminal-first",
                "text_input",
                json!({"text":"TERMINAL_NO_RUN"}),
            ),
            call(
                "terminal-bad",
                "execute_atoms",
                json!({"atoms":[{"op":"press_key","key":{"char":"1"}}]}),
            ),
        ]),
    ];
    let (out, requests) = run_script_env(
        build_external_device_router(dev.clone()),
        "record native rejections without leaking model data",
        true,
        "deepseek",
        vec![(
            "OMNI_CUA_TRACE_DIR",
            root.path().to_string_lossy().into_owned(),
        )],
        move |i| std::future::ready(responses.get(i).cloned().unwrap_or_default().into_bytes()),
    )
    .await;
    let events = assert_terminal(&out, "task_failed");
    assert!(
        events.last().unwrap()["reason"]
            .as_str()
            .unwrap()
            .contains("invalid tool call budget exhausted")
    );
    assert_eq!(requests.len(), 5);
    assert_eq!(
        dev.received.lock().unwrap().as_slice(),
        &[json!({"op":"text_input","text":"ok"})]
    );
    let first = tool_result_by_id(&requests[4], "first-id");
    assert_eq!(first["ok"], false);
    assert_eq!(first["executed"], false);
    let first_error = first["error"].as_str().unwrap();
    assert_eq!(
        first_error,
        "not executed; another call in this group was rejected"
    );
    let bad = tool_result_by_id(&requests[4], "bad-id");
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["executed"], false);
    assert!(bad["error"].as_str().unwrap().contains("press_key.key"));

    let rows = rejection_rows(root.path());
    assert_eq!(rows.len(), 4, "{rows:?}");
    let expected = [
        (1, "execute_atoms", "standalone_tool_in_atoms", false),
        (3, "unknown", "invalid_arguments", false),
        (4, "press_key", "invalid_key", false),
        (5, "execute_atoms", "standalone_tool_in_atoms", true),
    ];
    for (row, (turn, tool, reason, terminal)) in rows.iter().zip(expected) {
        assert_eq!(row["turn"], turn, "{row}");
        assert_eq!(row["event"]["tool"], tool, "{row}");
        assert_eq!(row["event"]["reason"], reason, "{row}");
        assert_eq!(row["event"]["terminal"], terminal, "{row}");
    }
    let raw: String = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path().join("events.jsonl"))
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect();
    for marker in [
        "SECRET_MARKER",
        "secret_tool_marker",
        "id-secret-marker",
        "SHOULD_NOT_RUN",
        "TERMINAL_NO_RUN",
    ] {
        assert!(!raw.contains(marker), "trace leaked {marker}: {raw}");
    }
}

#[tokio::test]
async fn native_execution_guards_report_invalid_execution_with_original_feedback() {
    let root = tempfile::tempdir().unwrap();
    let dev = MockRemoteDevice::new();
    let responses = [
        reply(call("held", "key_down", json!({"key":"shift"}))),
        reply(call("unmatched", "key_up", json!({"key":"alt"}))),
        reply(call(
            "sleep-budget",
            "execute_atoms",
            json!({"atoms":[
                {"op":"sleep","ms":30000},
                {"op":"sleep","ms":30000}
            ]}),
        )),
        reply(call(
            "duplicate-down",
            "execute_atoms",
            json!({"atoms":[
                {"op":"key_down","key":"shift"},
                {"op":"key_down","key":"shift"}
            ]}),
        )),
    ];
    let (out, requests) = run_script_env(
        build_external_device_router(dev.clone()),
        "classify execution guards without dispatching input",
        true,
        "deepseek",
        vec![(
            "OMNI_CUA_TRACE_DIR",
            root.path().to_string_lossy().into_owned(),
        )],
        move |i| std::future::ready(responses.get(i).cloned().unwrap_or_default().into_bytes()),
    )
    .await;
    let events = assert_terminal(&out, "task_failed");
    assert!(
        events.last().unwrap()["reason"]
            .as_str()
            .unwrap()
            .contains("invalid tool call budget exhausted")
    );
    assert_eq!(requests.len(), 4);
    assert!(dev.received.lock().unwrap().is_empty());
    for (request, expected) in requests[1..].iter().zip([
        "unreleased input",
        "duplicate down or unmatched up",
        "scheduled waits must fit within the command timeout",
    ]) {
        let result = tool_result(request);
        assert_eq!(result["ok"], false);
        assert_eq!(result["executed"], false);
        let error = result["error"].as_str().unwrap();
        assert!(error.contains(expected), "{error}");
    }
    let rows = rejection_rows(root.path());
    assert_eq!(rows.len(), 4, "{rows:?}");
    let expected = [
        (1, "key_down", false),
        (2, "key_up", false),
        (3, "execute_atoms", false),
        (4, "execute_atoms", true),
    ];
    for (row, (turn, tool, terminal)) in rows.iter().zip(expected) {
        assert_eq!(row["turn"], turn, "{row}");
        assert_eq!(row["event"]["tool"], tool, "{row}");
        assert_eq!(row["event"]["reason"], "invalid_execution", "{row}");
        assert_eq!(row["event"]["terminal"], terminal, "{row}");
    }
}
