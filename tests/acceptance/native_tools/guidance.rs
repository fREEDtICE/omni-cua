//! Coordinate and input-strategy guidance delivered to the model.
use super::*;

fn tool_description<'a>(tools: &'a [Value], name: &str) -> &'a str {
    tools
        .iter()
        .find(|tool| tool["function"]["name"] == name)
        .and_then(|tool| tool["function"]["description"].as_str())
        .unwrap_or_else(|| panic!("missing tool description: {name}"))
}

fn last_skill(request: &Value) -> String {
    let content = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .and_then(|message| message["content"].as_str())
        .unwrap();
    let result: Value = serde_json::from_str(content).unwrap();
    result["data"]["skill"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn native_guidance_targets_current_image_dense_keys_and_atom_boundaries() {
    let (out, requests) = run_with_check(
        1,
        MockRemoteDevice::new(),
        "enter a short value using the on-screen keys",
        vec![
            reply(call("p", "read_skill", json!({"name": "pointer"}))),
            reply(call("k", "read_skill", json!({"name": "keyboard"}))),
            reply(done()),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert_eq!(requests.len(), 3);

    let prompt = requests[0]["messages"][0]["content"].as_str().unwrap();
    for rule in [
        "latest full active-display image",
        "top-left origin",
        "x by image width, y by image height",
        "control center",
        "window-local",
        "logical/physical pixels",
        "older images",
        "[0,1]",
        "session coord_space",
        "execute_atoms",
        "primitive items",
        "standalone tools",
        "small or dense controls",
        "focus is confirmed",
        "keyboard input is supported",
        "verifiable direct text or named keys",
        "speculative repeated clicks",
        "click or drag requests",
        "propose completion",
        "do not repeat input",
        "relocate on the latest image",
        "partial success",
        "replay a possibly effective action",
    ] {
        assert!(
            prompt.contains(rule),
            "native system prompt missing: {rule}"
        );
    }

    let tools = requests[0]["tools"].as_array().unwrap();
    for name in ["pointer_move", "click", "drag", "pinch", "draw_path"] {
        let description = tool_description(tools, name);
        assert!(description.contains("[0,1]"), "{name}: missing [0,1]");
        assert!(
            description.contains("latest full active-display image"),
            "{name}: missing current-image rule"
        );
        assert!(
            description.contains("control center"),
            "{name}: missing center rule"
        );
    }
    let atoms = tool_description(tools, "execute_atoms");
    assert!(
        atoms.contains("primitive items only"),
        "execute_atoms primitive boundary"
    );
    assert!(
        atoms.contains("standalone"),
        "execute_atoms standalone distinction"
    );
    assert!(
        atoms.contains("not items inside it"),
        "execute_atoms nesting boundary"
    );

    let pointer_skill = last_skill(&requests[1]);
    for rule in [
        "latest full active-display image",
        "normalized to 0–1 from the top left",
        "control center",
        "window-local",
        "logical/physical pixels",
        "older images",
        "relocate",
        "partial success",
        "replay a possibly effective action",
    ] {
        assert!(
            pointer_skill.contains(rule),
            "pointer skill missing: {rule}"
        );
    }

    let keyboard_skill = last_skill(&requests[2]);
    for rule in [
        "small or dense",
        "focus is confirmed",
        "keyboard input is supported",
        "direct text input or named keys",
        "speculative repeated clicks",
        "click or drag requests",
        "partial success",
        "do not repeat input",
        "replay a possibly effective action",
    ] {
        assert!(
            keyboard_skill.contains(rule),
            "keyboard skill missing: {rule}"
        );
    }
}

#[tokio::test]
async fn native_guidance_keeps_drag_pinch_and_paths_off_control_center() {
    let (out, requests) = run_with_check(
        1,
        MockRemoteDevice::new(),
        "use the requested gesture on the visible surface",
        vec![
            reply(call("p", "read_skill", json!({"name": "pointer"}))),
            reply(done()),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert_eq!(requests.len(), 2);

    let prompt = requests[0]["messages"][0]["content"].as_str().unwrap();
    for rule in [
        "aim clicks at its center",
        "obey any position the user specifies",
        "required start and end points",
        "two distinct contact trajectories",
        "preserve the requested ordered samples and shape",
        "do not snap trajectory points",
        "pointer moves inside a trajectory",
        "to a control center",
    ] {
        assert!(
            prompt.contains(rule),
            "native system prompt missing path rule: {rule}"
        );
    }

    let tools = requests[0]["tools"].as_array().unwrap();
    let click = tool_description(tools, "click");
    for rule in [
        "aim at the target control center",
        "unless the user specifies another position",
    ] {
        assert!(click.contains(rule), "click description missing: {rule}");
    }
    let pointer_move = tool_description(tools, "pointer_move");
    for rule in [
        "exact x,y",
        "path or trajectory",
        "ordered points",
        "never snap every point to a control center",
    ] {
        assert!(
            pointer_move.contains(rule),
            "pointer_move description missing: {rule}"
        );
    }
    for (name, rules) in [
        (
            "drag",
            &[
                "required start and end points",
                "not both at a control center",
                "never snap drag points to a control center",
            ][..],
        ),
        (
            "pinch",
            &[
                "distinct contact",
                "not both at a control center",
                "never snap contacts to a control center",
            ][..],
        ),
        (
            "draw_path",
            &[
                "preserve the requested path shape and ordered samples",
                "never snap points to a control center",
            ][..],
        ),
    ] {
        let description = tool_description(tools, name);
        for rule in rules {
            assert!(
                description.contains(rule),
                "{name} description missing: {rule}"
            );
        }
    }
    let atoms = tool_description(tools, "execute_atoms");
    for rule in [
        "Ordered trajectory items keep each point as given",
        "never snap them to a control center",
    ] {
        assert!(
            atoms.contains(rule),
            "execute_atoms description missing: {rule}"
        );
    }

    let pointer_skill = last_skill(&requests[1]);
    for rule in [
        "aim clicks at its center",
        "obey any position the user specifies",
        "drag start/end points",
        "two distinct pinch contact trajectories",
        "requested ordered path samples",
        "do not snap trajectory points",
        "pointer_move items",
        "to a control center",
    ] {
        assert!(
            pointer_skill.contains(rule),
            "pointer skill missing path rule: {rule}"
        );
    }
}

#[tokio::test]
async fn native_guidance_uses_complete_text_input_and_conditional_enter() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run(
        dev.clone(),
        "enter the requested expression using the on-screen keys",
        vec![
            reply(call("k", "read_skill", json!({"name": "keyboard"}))),
            reply(call("p", "read_skill", json!({"name": "pointer"}))),
            reply(call("type", "text_input", json!({"text": "12+34"}))),
            reply(call("enter", "press_key", json!({"key": "enter"}))),
            reply(call(
                "stop",
                "report_stagnation",
                json!({"reason":"checked typed expression"}),
            )),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_stagnated");
    assert_eq!(requests.len(), 5);

    let prompt = requests[0]["messages"][0]["content"].as_str().unwrap();
    for rule in [
        "text_input",
        "whole literal string",
        "digits and operators",
        "does not auto-submit",
        "named key \"enter\"",
    ] {
        assert!(
            prompt.contains(rule),
            "native system prompt missing text_input rule: {rule}"
        );
    }

    let tools = requests[0]["tools"].as_array().unwrap();
    let text_input = tool_description(tools, "text_input");
    for rule in [
        "whole literal string",
        "continuous digits",
        "operators",
        "full expression",
        "in one input",
        "confirmed focused target",
        "keyboard input is supported",
        "user permits typing",
        "Prefer one complete text_input",
        "dense on-screen keys",
        "per-character press_key",
        "explicit click or drag requests",
        "read-only",
        "side-effect limits",
        "does not auto-submit",
        "never sends Enter/Return",
        "named key \"enter\"",
    ] {
        assert!(
            text_input.contains(rule),
            "text_input description missing: {rule}"
        );
    }

    let keyboard_skill = last_skill(&requests[1]);
    for rule in [
        "whole literal string",
        "continuous digits",
        "operators",
        "full expression",
        "confirmed focused target",
        "keyboard input is supported",
        "user permits typing",
        "one complete input",
        "dense key clicks",
        "per-character",
        "does not auto-submit",
        "named key `enter`",
        "explicit click or drag requests",
        "read-only",
        "side-effect limits",
    ] {
        assert!(
            keyboard_skill.contains(rule),
            "keyboard skill missing text_input rule: {rule}"
        );
    }

    let pointer_skill = last_skill(&requests[2]);
    for rule in [
        "receipt confirms injection only, not a hit",
        "compare the actual change or error value",
        "do not retry the same point",
        "blindly append/clear",
        "confirm focus and partial success",
        "directly type or use named keys",
        "explicit repeated clicks",
    ] {
        assert!(
            pointer_skill.contains(rule),
            "pointer skill missing click verification rule: {rule}"
        );
    }

    let message = requests[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let result: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["ok"], true);
    assert!(
        !result.to_string().contains("click_check"),
        "text_input must not receive click feedback: {result}"
    );
    let ops = dev.received.lock().unwrap();
    assert_eq!(ops[0], json!({"op":"text_input","text":"12+34"}));
    assert_eq!(ops[1], json!({"op":"key_down","key":"enter"}));
    assert_eq!(ops.len(), 4);
}
