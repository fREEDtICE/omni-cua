//! Native click verification feedback and non-click controls.
use super::*;

fn tool_result(request: &Value) -> Value {
    let message = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
}

fn click_hint(result: &Value) -> Option<&str> {
    result["feedback"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|item| item.starts_with("click_check:"))
}

#[tokio::test]
async fn native_click_feedback_checks_result_and_keeps_explicit_repeats() {
    let dev = MockRemoteDevice::new();
    let device = dev.clone();
    let responses = [
        reply(call("same-1", "click", json!({"x":0.25,"y":0.5}))),
        reply(call("same-2", "click", json!({"x":0.25,"y":0.5}))),
        reply(call(
            "atoms-click",
            "execute_atoms",
            json!({"atoms":[
                {"op":"pointer_move","x":0.375,"y":0.5},
                {"op":"pointer_down","button":"left"},
                {"op":"pointer_up","button":"left"}
            ]}),
        )),
        reply(call("screen", "get_current_screen", json!({}))),
        reply(call(
            "finish",
            "propose_completion",
            json!({"summary":"checked","frame_seq":2}),
        )),
        reply(call(
            "review",
            "report_verification",
            json!({"frame_seq":2,"verdict":"verified","observation":"visible"}),
        )),
    ];
    let (out, requests) = run_script(
        build_external_device_router(dev.clone()),
        "click the same control twice as requested, then use a primitive click",
        true,
        "deepseek",
        move |index| {
            let device = device.clone();
            let response = responses.get(index).cloned().unwrap_or_default();
            async move {
                if index == 3 {
                    device.publish_next_frame();
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                response.into_bytes()
            }
        },
    )
    .await;
    let events = assert_terminal(&out, "task_completed");
    assert_eq!(requests.len(), 6);
    assert_eq!(
        requests[5]["tools"][0]["function"]["name"],
        "report_verification"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "action_executed")
            .count(),
        3
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"]
                .as_str()
                .is_some_and(|name| name.starts_with("task_")))
            .count(),
        1
    );
    assert_eq!(
        dev.received.lock().unwrap().as_slice(),
        &[
            json!({"op":"pointer_move","x":0.25,"y":0.5,"pointer_id":0}),
            json!({"op":"pointer_down","button":"left","pointer_id":0}),
            json!({"op":"sleep","ms":30}),
            json!({"op":"pointer_up","button":"left","pointer_id":0}),
            json!({"op":"pointer_move","x":0.25,"y":0.5,"pointer_id":0}),
            json!({"op":"pointer_down","button":"left","pointer_id":0}),
            json!({"op":"sleep","ms":30}),
            json!({"op":"pointer_up","button":"left","pointer_id":0}),
            json!({"op":"pointer_move","x":0.375,"y":0.5,"pointer_id":0}),
            json!({"op":"pointer_down","button":"left","pointer_id":0}),
            json!({"op":"pointer_up","button":"left","pointer_id":0}),
        ]
    );
    for (request, step) in requests[1..=3].iter().zip(1..) {
        let result = tool_result(request);
        assert_eq!(result["ok"], true);
        assert_eq!(result["step"], step);
        assert_eq!(result["dry_run"], false);
        let feedback = result["feedback"].as_array().unwrap();
        assert!(
            feedback
                .iter()
                .any(|item| item.as_str().unwrap().starts_with("action_receipts")),
            "missing receipt: {result}"
        );
        let hint = click_hint(&result).unwrap_or_else(|| panic!("missing hint: {result}"));
        for rule in [
            "injection only",
            "not proof of a hit",
            "returned image",
            "actual change or error value",
            "do not retry this point",
            "blindly append/clear",
            "focus and partial success",
            "direct input or named keys",
            "Explicit repeated clicks remain valid",
        ] {
            assert!(hint.contains(rule), "click hint missing {rule}: {hint}");
        }
    }
}

#[tokio::test]
async fn native_click_feedback_skips_non_clicks_read_only_and_failures() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run(
        dev.clone(),
        "move, drag, hold, click with another pointer, mix actions, read, and reject",
        vec![
            reply(call("move", "pointer_move", json!({"x":0.25,"y":0.25}))),
            reply(call(
                "drag",
                "drag",
                json!({"from":[0.25,0.4],"to":[0.75,0.4],"duration_ms":40}),
            )),
            reply(call(
                "hold",
                "execute_atoms",
                json!({"atoms":[
                    {"op":"pointer_move","x":0.5,"y":0.5},
                    {"op":"pointer_down","button":"left"},
                    {"op":"sleep","ms":300},
                    {"op":"pointer_up","button":"left"}
                ]}),
            )),
            reply(call(
                "other-pointer",
                "execute_atoms",
                json!({"atoms":[
                    {"op":"pointer_move","x":0.5,"y":0.5,"pointer_id":1},
                    {"op":"pointer_down","button":"left","pointer_id":1},
                    {"op":"pointer_up","button":"left","pointer_id":1}
                ]}),
            )),
            reply(call(
                "mixed",
                "execute_atoms",
                json!({"atoms":[
                    {"op":"pointer_move","x":0.5,"y":0.5},
                    {"op":"pointer_down","button":"left"},
                    {"op":"sleep","ms":30},
                    {"op":"pointer_up","button":"left"},
                    {"op":"text_input","text":"7"}
                ]}),
            )),
            reply(call("read", "scan_device", json!({}))),
            reply(call("bad", "click", json!({"x":2,"y":0.5}))),
            reply(call(
                "stop",
                "report_stagnation",
                json!({"reason":"checked non-click controls"}),
            )),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_stagnated");
    assert_eq!(requests.len(), 8);
    for request in &requests[1..] {
        let result = tool_result(request);
        assert!(
            !result.to_string().contains("click_check"),
            "unexpected click hint: {result}"
        );
    }
    let bad = tool_result(&requests[7]);
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["executed"], false);
}
