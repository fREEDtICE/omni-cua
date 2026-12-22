//! E2E-01/07/08/11/12/14/19. Wire protocol and real Runtime in front of a loopback node.
use crate::e2e_harness::*;
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}})
}
fn reply(call: Value) -> String {
    let first = json!({"choices":[{"index":0,"delta":{"tool_calls":[call]}}]});
    let finish = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3000,"completion_tokens":10}});
    format!("data: {first}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
}
fn done() -> Value {
    call(
        "finish",
        "propose_completion",
        json!({"summary":"checked","frame_seq":1}),
    )
}

async fn run(
    dev: MockRemoteDevice,
    goal: &str,
    responses: Vec<String>,
    stream: bool,
    provider: &str,
) -> (String, Vec<Value>) {
    run_at(
        build_external_device_router(dev),
        goal,
        responses.into_iter().map(String::into_bytes).collect(),
        stream,
        provider,
    )
    .await
}
async fn run_at(
    router: Router,
    goal: &str,
    responses: Vec<Vec<u8>>,
    stream: bool,
    provider: &str,
) -> (String, Vec<Value>) {
    let (node, nh) = spawn_http_router(router).await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let model = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let mut seen = seen.lock().unwrap();
            let response = responses.get(seen.len()).cloned().unwrap_or_default();
            seen.push(body);
            async move { response }
        }),
    );
    let (url, mh) = spawn_http_router(model).await;
    let (api, _server) = spawn_omni_cua_serve(None);
    let client = reqwest::Client::new();
    let created:Value=client.post(format!("{api}/v1/sessions")).json(&json!({
        "remote_node_url":node,"model":{"provider":provider,"model":"vision","base_url":format!("{url}/v1"),
        "coord_space":"normalized_1000","image_max_long_edge":640,"stream":stream,"native_tools":true}
    })).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let sid = created["session_id"].as_str().unwrap();
    let body = client
        .post(format!("{api}/v1/sessions/{sid}/tasks"))
        .json(&json!({"goal":goal,"timeout_ms":5000}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    nh.abort();
    mh.abort();
    (body, requests.lock().unwrap().clone())
}

#[tokio::test]
async fn native_tools_preserve_prefix_goal_skill_and_feedback() {
    let dev = MockRemoteDevice::new();
    let goal = "  查看当前应用  ";
    let (out, requests) = run(
        dev.clone(),
        goal,
        vec![
            reply(call("s", "read_skill", json!({"name":"device"}))),
            reply(call("apps", "scan_apps", json!({"query":"A"}))),
            reply(done()),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_eq!(requests[0]["tool_choice"], "required");
    let m = &requests[0]["messages"];
    assert_eq!(m[0]["role"], "system");
    let prompt = m[0]["content"].as_str().unwrap();
    for word in [
        "pointer_move",
        "initial_device_profile",
        "AtomOp",
        "installed_apps",
        "{\"op\"",
    ] {
        assert!(!prompt.contains(word), "{word}");
    }
    assert_eq!(m[1]["role"], "user");
    let context: Value = serde_json::from_str(m[1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(context["type"], "device_context");
    assert_eq!(
        context["initial_device_profile"]["display"]["id"],
        "display_0"
    );
    assert_eq!(m[2], json!({"role":"user","content":goal}));
    assert_eq!(image_count(&requests[0]), 1);
    let tools = requests[0]["tools"].as_array().unwrap();
    for name in [
        "draw_path",
        "os_open",
        "execute_atoms",
        "scan_apps",
        "get_current_screen",
        "list_displays",
        "get_foreground_app",
        "read_skill",
        "propose_completion",
    ] {
        assert!(
            tools.iter().any(|t| t["function"]["name"] == name),
            "{name}"
        );
    }
    assert_terminal(&out, "task_completed");
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        let before = pair[0]["messages"].as_array().unwrap();
        let after = pair[1]["messages"].as_array().unwrap();
        assert!(after.starts_with(before));
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        let n = before.len();
        assert_eq!(after[n]["role"], "assistant");
        assert_eq!(after[n + 1]["role"], "tool");
        assert_eq!(
            after[n]["tool_calls"][0]["id"],
            after[n + 1]["tool_call_id"]
        );
        let result: Value =
            serde_json::from_str(after[n + 1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["ok"], true);
    }
    assert!(requests[1].to_string().contains("omni-cua"));
    assert!(
        dev.scans
            .lock()
            .unwrap()
            .iter()
            .any(|s| s["app_query"] == "A")
    );
}

#[tokio::test]
async fn native_tools_never_execute_text_truncated_or_unbalanced_input() {
    for raw in [
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"{\\\"op\\\":\\\"text_input\\\",\\\"text\\\":\\\"bad\\\"}\"}}]}\n\ndata: [DONE]\n\n".into(),
        reply(call("bad","key_down",json!({"key":"shift"}))),
        reply(call("bad","execute_atoms",json!({"atoms":[{"op":"text_input","text":"unsafe"},{"op":"key_down","key":{"char":"end"}}]}))),
        reply(call("bad","text_input",json!({"text":"bad"}))).replace("\"finish_reason\":\"tool_calls\"", "\"finish_reason\":\"length\""),
        reply(call("bad","text_input",json!({"text":"bad"}))).split("\n\n").next().unwrap().to_owned(),
    ]{
        let dev=MockRemoteDevice::new();
        let (out,_)=run(dev.clone(),"type",vec![raw],true,"openai_compatible").await;
        assert!(dev.received.lock().unwrap().is_empty());
        assert_terminal(&out,"task_failed");
    }
}

#[tokio::test]
async fn native_json_returns_arguments_and_exact_execution_receipts() {
    let dev = MockRemoteDevice::new();
    let message = |c: Value| {
        json!({"choices":[{"index":0,"message":{"role":"assistant","tool_calls":[c]},"finish_reason":"tool_calls"}]}).to_string()
    };
    let first = call("write", "text_input", json!({"text":"alpha"}));
    let (out, requests) = run(
        dev.clone(),
        "type alpha",
        vec![message(first.clone()), message(done())],
        false,
        "qwen",
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert_eq!(
        dev.received.lock().unwrap().as_slice(),
        &[json!({"op":"text_input","text":"alpha"})]
    );
    let m = requests[1]["messages"].as_array().unwrap();
    let n = m.iter().position(|i| i["role"] == "assistant").unwrap();
    assert_eq!(m[n]["tool_calls"][0]["function"], first["function"]);
    assert_eq!(m[n + 1]["tool_call_id"], "write");
    assert!(m[n + 1]["content"].as_str().unwrap().contains("text_input"));
}

#[tokio::test]
async fn native_rejects_stale_claim_and_corrects_bad_parameters_without_input() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run(
        dev.clone(),
        "inspect screen",
        vec![
            reply(call(
                "old",
                "propose_completion",
                json!({"summary":"stale","frame_seq":88}),
            )),
            reply(call("err", "press_key", json!({"key":{"char":"end"}}))),
            reply(call("fresh", "get_current_screen", json!({}))),
            reply(done()),
        ],
        true,
        "openai_compatible",
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert!(dev.received.lock().unwrap().is_empty());
    for req in &requests[1..3] {
        let last = req["messages"].as_array().unwrap().last().unwrap();
        let data: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
        assert_eq!(data["executed"], false);
    }
    let current = requests[3]["messages"].as_array().unwrap().last().unwrap();
    let data: Value = serde_json::from_str(current["content"].as_str().unwrap()).unwrap();
    assert_eq!(data["data"]["frame_seq"], 1);
    assert_eq!(data["data"]["reused"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_first_ack_precedes_stream_end_and_follows_argument_seal() {
    use axum::body::Body;
    use std::time::Duration;
    let dev = MockRemoteDevice::new();
    let (node, nh) = spawn_http_router(build_external_device_router(dev.clone())).await;
    let release = Arc::new(tokio::sync::Notify::new());
    let close = release.clone();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let close = close.clone();
            async move {
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<String, std::io::Error>>(2);
                tokio::spawn(async move {
                    let first = reply(call("a", "text_input", json!({"text":"alpha"})));
                    let (frag, tail) = first.split_once("\n\n").unwrap();
                    tx.send(Ok(format!("{frag}\n\n"))).await.unwrap();
                    close.notified().await;
                    tx.send(Ok(tail.split("data: [DONE]").next().unwrap().to_owned()))
                        .await
                        .unwrap();
                    close.notified().await;
                    // Simulate disconnect after dispatch. The task must fail without replay.
                });
                Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))
            }
        }),
    );
    let (model, mh) = spawn_http_router(router).await;
    let (api, _guard) = spawn_omni_cua_serve(None);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
        .unwrap();
    let session:Value=client.post(format!("{api}/v1/sessions")).json(&json!({
        "remote_node_url":node,"model":{"provider":"deepseek","model":"vision","base_url":format!("{model}/v1"),
        "coord_space":"normalized_1","image_max_long_edge":640,"stream":true,"native_tools":true}
    })).send().await.unwrap().json().await.unwrap();
    let sid = session["session_id"].as_str().unwrap();
    let mut res = client
        .post(format!("{api}/v1/sessions/{sid}/tasks"))
        .json(&json!({"goal":"type alpha","timeout_ms":4000}))
        .send()
        .await
        .unwrap();
    let mut wire = String::new();
    while !wire.contains("frame_delta") {
        wire.push_str(std::str::from_utf8(&res.chunk().await.unwrap().unwrap()).unwrap());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(dev.received.lock().unwrap().is_empty());
    release.notify_one();
    while !wire.contains("action_executed") {
        wire.push_str(std::str::from_utf8(&res.chunk().await.unwrap().unwrap()).unwrap());
    }
    release.notify_one();
    wire.push_str(&res.text().await.unwrap());
    assert_terminal(&wire, "task_failed");
    assert_eq!(
        dev.received.lock().unwrap().as_slice(),
        &[json!({"op":"text_input","text":"alpha"})]
    );
    nh.abort();
    mh.abort();
}

#[cfg(feature = "live-model")]
#[tokio::test]
async fn native_live_deepseek_reads_device_and_synthetic_pixels() {
    use base64::Engine as _;
    assert!(std::env::var("DEEPSEEK_API_KEY").is_ok_and(|key| !key.trim().is_empty()));
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|_| {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 640, 400);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let row = [[0, 0, 255].repeat(320), [255, 0, 0].repeat(320)].concat();
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&row.repeat(400))
            .unwrap();
        Some(base64::engine::general_purpose::STANDARD.encode(bytes))
    });
    let (node, nh) = spawn_http_router(build_external_device_router(dev.clone())).await;
    let (api, _server) = spawn_omni_cua_serve(None);
    let client = reqwest::Client::new();
    let created:Value=client.post(format!("{api}/v1/sessions")).json(&json!({
        "remote_node_url":node,"model":{"provider":"deepseek","model":"deepseek-flash","base_url":"https://api.deepseek.com/v1",
        "coord_space":"normalized_1","image_max_long_edge":640,"stream":true,"native_tools":true,"api_key_env":"DEEPSEEK_API_KEY"}
    })).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let sid = created["session_id"].as_str().unwrap();
    let out=client.post(format!("{api}/v1/sessions/{sid}/tasks"))
        .json(&json!({"goal":"Refresh the installed applications matching the query paper. Without changing the device, report the two color names from left to right on the current screen in English.","timeout_ms":90000})).send().await.unwrap().text().await.unwrap();
    let events = assert_terminal(&out, "task_completed");
    assert!(dev.received.lock().unwrap().is_empty());
    assert!(
        dev.scans
            .lock()
            .unwrap()
            .iter()
            .any(|s| s["app_query"] == "paper")
    );
    let answer = events.last().unwrap()["summary"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(answer.find("blue").unwrap() < answer.find("red").unwrap());
    nh.abort();
}

#[tokio::test]
async fn native_response_identity_cannot_change_before_dispatch() {
    let dev = MockRemoteDevice::new();
    let first = call("a", "text_input", json!({"text":"x"}));
    let resp = reply(first)
        .replacen("data: {", "data: {\"id\":\"A\",", 1)
        .replace("\n\ndata: {", "\n\ndata: {\"id\":\"B\",");
    let (out, _) = run(
        dev.clone(),
        "type",
        vec![resp, reply(done())],
        true,
        "deepseek",
    )
    .await;
    assert!(dev.received.lock().unwrap().is_empty());
    assert_terminal(&out, "task_failed");
}

#[tokio::test]
async fn native_duplicate_argument_keys_reject_the_entire_batch() {
    let dev = MockRemoteDevice::new();
    let mut tool = call("a", "execute_atoms", json!({}));
    tool["function"]["arguments"] =
        json!(r#"{"atoms":[{"op":"text_input","text":"one","\u0074ext":"two"}]}"#);
    let (out, _) = run(dev.clone(), "type", vec![reply(tool)], true, "deepseek").await;
    assert!(dev.received.lock().unwrap().is_empty());
    assert_terminal(&out, "task_failed");
}

#[tokio::test]
async fn native_json_invalid_bytes_cannot_become_user_input() {
    let dev = MockRemoteDevice::new();
    let action = call("a", "text_input", json!({"text":"beforeZZafter"}));
    let mut body =
        json!({"choices":[{"message":{"tool_calls":[action]},"finish_reason":"tool_calls"}]})
            .to_string()
            .into_bytes();
    let offset = body.windows(2).position(|s| s == b"ZZ").unwrap();
    body[offset] = 255;
    let (out, _) = run_at(
        build_external_device_router(dev.clone()),
        "type",
        vec![body],
        false,
        "qwen",
    )
    .await;
    assert!(dev.received.lock().unwrap().is_empty());
    assert_terminal(&out, "task_failed");
}

#[tokio::test]
async fn native_query_disconnect_is_terminal_before_another_request() {
    use axum::{
        extract::Request,
        middleware::{self, Next},
        response::IntoResponse,
    };
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let router = build_external_device_router(MockRemoteDevice::new()).layer(middleware::from_fn(
        move |req: Request, next: Next| {
            let count = count.clone();
            async move {
                if req.uri().path().ends_with("/scan")
                    && count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
                {
                    (axum::http::StatusCode::SERVICE_UNAVAILABLE, "offline").into_response()
                } else {
                    next.run(req).await
                }
            }
        },
    ));
    let (out, seen) = run_at(
        router,
        "scan",
        vec![
            reply(call("scan", "scan_apps", json!({}))).into_bytes(),
            reply(done()).into_bytes(),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_eq!(seen.len(), 1);
    assert_terminal(&out, "task_failed");
    assert!(out.contains("DEVICE_DISCONNECTED"));
}
