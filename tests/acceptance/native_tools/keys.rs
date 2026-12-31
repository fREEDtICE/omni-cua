use super::*;

#[tokio::test]
async fn native_control_char_keys_rejected_before_device_and_enter_cjk_succeed() {
    let dev = MockRemoteDevice::new();
    let bad_execute = reply(call(
        "bad-execute",
        "execute_atoms",
        json!({"atoms":[
            {"op":"text_input","text":"2+34"},
            {"op":"key_down","key":{"char":"\r"}},
            {"op":"key_up","key":{"char":"\r"}}
        ]}),
    ));
    let bad_press = reply(call("bad-press", "press_key", json!({"key":{"char":"\n"}})));
    let bad_combo = reply(call(
        "bad-combo",
        "key_combo",
        json!({"keys":["primary",{"char":"\t"}]}),
    ));
    let enter = reply(call("enter", "press_key", json!({"key":"enter"})));
    let text = reply(call("text", "text_input", json!({"text":"你好 ok"})));
    let combo = reply(call(
        "combo",
        "key_combo",
        json!({"keys":["primary",{"char":"a"}]}),
    ));
    let stop = reply(call(
        "stop",
        "report_stagnation",
        json!({"reason":"checked typed input"}),
    ));
    let (out, requests) = run(
        dev.clone(),
        "计算 12 + 34",
        vec![bad_execute, bad_press, bad_combo, enter, text, combo, stop],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_stagnated");
    assert_eq!(requests.len(), 7);

    let prompt = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("enter") && prompt.contains("control"));
    let tools = requests[0]["tools"].as_array().unwrap();
    let press = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "press_key")
        .unwrap();
    assert!(press.to_string().contains("enter"));
    let combo_tool = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "key_combo")
        .unwrap();
    assert!(combo_tool.to_string().contains("enter"));

    for request in &requests[1..4] {
        let messages = request["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        assert_eq!(last["role"], "tool");
        let data: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert_eq!(data["ok"], false);
        assert_eq!(data["executed"], false);
    }
    assert_eq!(
        dev.received.lock().unwrap().as_slice(),
        &[
            json!({"op":"key_down","key":"enter"}),
            json!({"op":"sleep","ms":20}),
            json!({"op":"key_up","key":"enter"}),
            json!({"op":"text_input","text":"你好 ok"}),
            json!({"op":"key_down","key":"primary"}),
            json!({"op":"key_down","key":{"char":"a"}}),
            json!({"op":"sleep","ms":20}),
            json!({"op":"key_up","key":{"char":"a"}}),
            json!({"op":"key_up","key":"primary"}),
        ]
    );
}
