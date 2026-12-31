//! E2E-01/07/08/11/12/14/19. Wire protocol and real Runtime in front of a loopback node.
use crate::e2e_harness::*;
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

mod guidance;
mod keys;
mod observations;
mod rejections;
mod strategy;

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
    run_script(router, goal, stream, provider, move |i| {
        std::future::ready(responses.get(i).cloned().unwrap_or_default())
    })
    .await
}

async fn run_script<F: Future<Output = Vec<u8>> + Send + 'static>(
    router: Router,
    goal: &str,
    stream: bool,
    provider: &str,
    respond: impl Fn(usize) -> F + Clone + Send + Sync + 'static,
) -> (String, Vec<Value>) {
    run_script_env(router, goal, stream, provider, Vec::new(), respond).await
}

async fn run_script_env<F: Future<Output = Vec<u8>> + Send + 'static>(
    router: Router,
    goal: &str,
    stream: bool,
    provider: &str,
    env: Vec<(&'static str, String)>,
    respond: impl Fn(usize) -> F + Clone + Send + Sync + 'static,
) -> (String, Vec<Value>) {
    let (node, nh) = spawn_http_router(router).await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let model = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let mut seen = seen.lock().unwrap();
            let index = seen.len();
            seen.push(body);
            drop(seen);
            respond(index)
        }),
    );
    let (url, mh) = spawn_http_router(model).await;
    let vars: Vec<(&str, &str)> = env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let (api, _server) = spawn_with_env(None, &vars);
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
    let (out, requests) = run_with_check(
        1,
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
    let mut dev = MockRemoteDevice::with_block_atoms(true);
    dev.png_frame = Some(|seq| Some(if seq == 1 { "YQ==" } else { "Yg==" }.into()));
    let device = dev.clone();
    let change = tokio::spawn(async move {
        device.atom_started.notified().await;
        device.atom_release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(75)).await;
        device.publish_next_frame()
    });
    let message = |c: Value| {
        json!({"choices":[{"index":0,"message":{"role":"assistant","tool_calls":[c]},"finish_reason":"tool_calls"}]}).to_string()
    };
    let first = call("write", "text_input", json!({"text":"alpha"}));
    let (out, requests) = run_with_check(
        2,
        dev.clone(),
        "type alpha",
        vec![
            message(first.clone()),
            message(call(
                "end",
                "propose_completion",
                json!({"summary":"checked","frame_seq":2}),
            )),
        ],
        false,
        "qwen",
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert_eq!(
        dev.received.lock().unwrap().as_slice(),
        &[json!({"op":"text_input","text":"alpha"})]
    );
    assert_eq!(change.await.unwrap(), 2);
    let m = requests[1]["messages"].as_array().unwrap();
    let n = m.iter().position(|i| i["role"] == "assistant").unwrap();
    assert_eq!(m[n]["tool_calls"][0]["function"], first["function"]);
    assert_eq!(m[n + 1]["tool_call_id"], "write");
    assert!(m[n + 1]["content"].as_str().unwrap().contains("text_input"));
}

#[tokio::test]
async fn e2e_14_decision_seals_native_tools_before_trailing_input() {
    let dev = MockRemoteDevice::new();
    let stop = reply(call(
        "stop",
        "report_stagnation",
        json!({"reason":"blocked"}),
    ));
    let write = reply(call("late", "text_input", json!({"text":"late"})));
    let bad = stop.replace("data: [DONE]\n\n", &write);
    let (out, requests) = run(dev.clone(), "inspect", vec![bad], true, "deepseek").await;
    let events = assert_terminal(&out, "task_failed");
    assert!(
        events.last().unwrap()["reason"]
            .as_str()
            .unwrap()
            .contains("ambiguous tool response")
    );
    assert!(dev.received.lock().unwrap().is_empty());
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn native_rejects_stale_claim_and_corrects_bad_parameters_without_input() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run_with_check(
        1,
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
    assert!(std::env::var("DEEPSEEK_API_KEY").is_ok_and(|key| !key.trim().is_empty()));
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(color_frame);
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

// E2E-14/18. The independent checker gets no execution-model summary, and no write tools.
#[tokio::test]
async fn independent_validation_never_executes_a_verifier_write_or_accepts_a_forged_frame() {
    for check in [
        call("v", "text_input", json!({"text":"forbidden"})),
        call(
            "v",
            "report_verification",
            json!({"verdict":"verified","frame_seq":7,"observation":"blue"}),
        ),
        call(
            "v",
            "report_verification",
            json!({"verdict":"unknown","frame_seq":1,"observation":"unclear"}),
        ),
        call(
            "v",
            "report_verification",
            json!({"verdict":"unmet","frame_seq":1,"observation":"button unchanged"}),
        ),
    ] {
        let dev = MockRemoteDevice::new();
        let goal = "Verify that the button shows blue";
        let proposal = call(
            "a",
            "propose_completion",
            json!({"summary":"ACTOR_GUESS","frame_seq":1}),
        );
        let (out, requests) = run(
            dev.clone(),
            goal,
            vec![reply(proposal), reply(check)],
            true,
            "deepseek",
        )
        .await;
        assert_terminal(&out, "task_failed");
        assert_eq!(requests.len(), 2);
        let verification = &requests[1];
        assert_eq!(verification["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            verification["tools"][0]["function"]["name"],
            "report_verification"
        );
        assert!(verification.to_string().contains(goal));
        assert!(!verification.to_string().contains("ACTOR_GUESS"));
        assert_eq!(image_count(verification), 1);
        assert!(dev.received.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn no_single_stroke_cannot_be_proved_by_a_model_summary() {
    let dev = MockRemoteDevice::new();
    let (out, requests) = run(
        dev.clone(),
        "Draw a shape in one continuous stroke",
        vec![
            reply(done()),
            reply(call(
                "review",
                "report_verification",
                json!({"frame_seq":1,"verdict":"unmet","observation":"no stroke"}),
            )),
        ],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_failed");
    assert_eq!(requests.len(), 2);
    let facts: Value = serde_json::from_str(
        &message_texts(&requests[1])
            .into_iter()
            .find(|s| s.contains("paced_strokes"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(facts["strokes"], 0);
    assert_eq!(facts["paced_strokes"], 0);
    assert!(out.contains("unmet requirement"));
    assert!(dev.received.lock().unwrap().is_empty());
}

#[tokio::test]
async fn isolated_verification_accepts_bound_positive_and_reports_usage() {
    let dev = MockRemoteDevice::new();
    let verified = call(
        "v",
        "report_verification",
        json!({"verdict":"verified","frame_seq":1,"observation":"blue on the left"}),
    );
    let (out, requests) = run(
        dev.clone(),
        "inspect the left color",
        vec![reply(done()), reply(verified)],
        true,
        "deepseek",
    )
    .await;
    let events = assert_terminal(&out, "task_completed");
    assert_eq!(events.last().unwrap()["summary"], "blue on the left");
    assert_eq!(requests.len(), 2);
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "usage_update")
            .count(),
        2
    );
    assert!(dev.received.lock().unwrap().is_empty());
}

async fn run_with_check(
    seq: u64,
    dev: MockRemoteDevice,
    goal: &str,
    mut replies: Vec<String>,
    stream: bool,
    provider: &str,
) -> (String, Vec<Value>) {
    let verdict = call(
        "review",
        "report_verification",
        json!({"verdict":"verified","frame_seq":seq,"observation":"visible"}),
    );
    replies.push(if stream{reply(verdict)}else{json!({"choices":[{"index":0,"message":{"tool_calls":[verdict]},"finish_reason":"tool_calls"}]}).to_string()});
    let expected = replies.len();
    let (out, mut requests) = run(dev, goal, replies, stream, provider).await;
    assert_eq!(requests.len(), expected);
    let review = requests.pop().unwrap();
    assert_eq!(review["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        review["tools"][0]["function"]["name"],
        "report_verification"
    );
    assert!(!review.to_string().contains("checked"));
    assert_eq!(image_count(&review), 1);
    (out, requests)
}

#[tokio::test]
async fn native_write_with_only_pre_action_image_is_not_verified() {
    let dev = MockRemoteDevice::new();
    let write = call("a", "text_input", json!({"text":"alpha"}));
    let forged = call(
        "v",
        "report_verification",
        json!({"verdict":"verified","frame_seq":1,"observation":"alpha"}),
    );
    let (out, requests) = run(
        dev,
        "enter alpha",
        vec![reply(write), reply(done()), reply(forged)],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_failed");
    assert_eq!(requests.len(), 2);
}
#[tokio::test]
async fn native_review_read_only_numerals_are_not_a_gesture() {
    for goal in [
        "查看屏幕上最后一笔交易的金额",
        "Read one continuous line of text",
        "一笔交易花了多少钱？",
    ] {
        let (out, requests) = run_with_check(
            1,
            MockRemoteDevice::new(),
            goal,
            vec![reply(done())],
            true,
            "deepseek",
        )
        .await;
        assert_terminal(&out, "task_completed");
        assert_eq!(requests.len(), 1);
    }
}

#[tokio::test]
async fn native_review_overflow_cannot_truncate_before_done() {
    let report = call(
        "v",
        "report_verification",
        json!({"verdict":"verified","frame_seq":1,"observation":"blue"}),
    );
    let usage =
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\n";
    let malformed = reply(report).replace("data: [DONE]\n\n", &usage.repeat(12));
    let (out, requests) = run(
        MockRemoteDevice::new(),
        "inspect the left color",
        vec![reply(done()), malformed],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_failed");
    assert_eq!(requests.len(), 2);
}

#[tokio::test]
async fn native_review_stop_or_amend_while_verifier_pending() {
    use tokio::sync::{mpsc, oneshot};
    for stop in [true, false] {
        let dev = MockRemoteDevice::new();
        let (node, nh) = spawn_http_router(build_external_device_router(dev.clone())).await;
        let (tx, mut turns) = mpsc::unbounded_channel();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let (reply, rx) = oneshot::channel::<String>();
                tx.send((body, reply)).unwrap();
                async move { rx.await.unwrap_or_default() }
            }),
        );
        let (model, mh) = spawn_http_router(router).await;
        let (api, _guard) = spawn_omni_cua_serve(None);
        let client = reqwest::Client::new();
        let session:Value=client.post(format!("{api}/v1/sessions")).json(&json!({
            "remote_node_url":node,"model":{"provider":"deepseek","model":"vision","base_url":format!("{model}/v1"),
            "coord_space":"normalized_1","image_max_long_edge":640,"stream":true,"native_tools":true}
        })).send().await.unwrap().json().await.unwrap();
        let url = format!(
            "{api}/v1/sessions/{}",
            session["session_id"].as_str().unwrap()
        );
        let request = client
            .post(format!("{url}/tasks"))
            .json(&json!({"goal":"Read the left color","timeout_ms":5000}));
        let task = tokio::spawn(async move { request.send().await.unwrap().text().await.unwrap() });
        fn next<T>(
            q: &mut mpsc::UnboundedReceiver<T>,
        ) -> impl Future<Output = Result<Option<T>, tokio::time::error::Elapsed>> {
            tokio::time::timeout(std::time::Duration::from_secs(3), q.recv())
        }
        next(&mut turns)
            .await
            .unwrap()
            .unwrap()
            .1
            .send(reply(done()))
            .unwrap();
        let (review, held) = next(&mut turns).await.unwrap().unwrap();
        assert_eq!(
            review["tools"][0]["function"]["name"],
            "report_verification"
        );
        if stop {
            client
                .post(format!("{url}/stop"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert_terminal(&task.await.unwrap(), "task_cancelled");
        } else {
            client
                .post(format!("{url}/steer"))
                .json(&json!({"mode":"steer_amend","instruction":"Read the right color instead"}))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            next(&mut turns)
                .await
                .unwrap()
                .unwrap()
                .1
                .send(reply(done()))
                .unwrap();
            let (updated, tx) = next(&mut turns).await.unwrap().unwrap();
            assert!(updated.to_string().contains("right color instead"));
            tx.send(reply(call(
                "new",
                "report_verification",
                json!({"frame_seq":1,"verdict":"verified","observation":"green"}),
            )))
            .unwrap();
            let events = assert_terminal(&task.await.unwrap(), "task_completed");
            assert_eq!(events.last().unwrap()["summary"], "green");
        }
        drop(held);
        assert!(dev.received.lock().unwrap().is_empty());
        nh.abort();
        mh.abort();
    }
}

fn color_frame(_: u64) -> Option<String> {
    use base64::Engine as _;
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
}
#[tokio::test]
async fn native_path_uses_only_the_delivered_viewport() {
    for spoof in [false, true] {
        let mut dev = MockRemoteDevice::new();
        dev.png_frame = Some(color_frame);
        let mut args =
            json!({"circle":{"center":[0.25,0.5],"radius":0.2,"segments":48},"duration_ms":576});
        if spoof {
            args["viewport"] = json!([400, 640]);
        }
        let first = reply(call("gesture", "draw_path", args));
        let (out, requests) = run(dev.clone(), "draw", vec![first], true, "deepseek").await;
        // No later valid decision is provided. Never claim completion from the path itself.
        assert_terminal(&out, "task_failed");
        let ops = dev.received.lock().unwrap();
        if spoof {
            assert!(ops.is_empty());
            assert!(requests[1].to_string().contains("viewport is supplied"));
        } else {
            assert_eq!(ops.len(), 99);
            assert_eq!(ops[0]["x"], 0.375);
            assert_eq!(ops[0], ops[97]);
            assert_eq!(ops[1]["op"], "pointer_down");
            assert_eq!(ops[98]["op"], "pointer_up");
        }
    }
}
#[tokio::test]
async fn native_invalid_argument_shape_never_injects_a_stroke() {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(color_frame);
    let args = json!({"circle":[[0.5,0.5],0.25,16],"duration_ms":192});
    let (out, requests) = run(
        dev.clone(),
        "draw",
        vec![reply(call("stroke", "draw_path", args))],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_failed");
    assert!(dev.received.lock().unwrap().is_empty());
    assert!(requests[1].to_string().contains("executed"));
}

// E2E-01/14. A read-only instruction should never require guessing which operations send input.
#[tokio::test]
async fn native_descriptions_distinguish_device_input_from_observation() {
    let device = MockRemoteDevice::new();
    let goal = "Inspect the screen without changing the device";
    let (out, requests) = run_with_check(
        1,
        device.clone(),
        goal,
        vec![reply(done())],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert!(device.received.lock().unwrap().is_empty());
    let msg = &requests[0]["messages"];
    assert_eq!(msg[2]["content"], goal);
    assert!(msg[0]["content"].as_str().unwrap().contains("read-only"));
    let tools = requests[0]["tools"].as_array().unwrap();
    for tool in tools {
        let name = tool["function"]["name"].as_str().unwrap();
        let prefix = match name {
            "get_current_screen" | "read_skill" | "scan_device" | "scan_apps" | "list_displays"
            | "locate_app_display" | "get_foreground_app" | "clipboard_get" => "Read-only.",
            "propose_completion" | "report_stagnation" => "Completion.",
            "sleep" => "Timing.",
            _ => "Device input.",
        };
        assert!(
            tool["function"]["description"]
                .as_str()
                .unwrap()
                .starts_with(prefix),
            "{name}"
        );
    }
}

#[tokio::test]
async fn native_query_empty_success_is_visible_to_read_only_verifier() {
    let device = MockRemoteDevice::new();
    let query = call("q", "scan_apps", json!({"query":"absent"}));
    let report = call(
        "v",
        "report_verification",
        json!({"frame_seq":1,"verdict":"verified","observation":"no matches"}),
    );
    let (out, requests) = run(
        device.clone(),
        "List installed applications matching absent",
        vec![reply(query), reply(done()), reply(report)],
        true,
        "deepseek",
    )
    .await;
    assert_terminal(&out, "task_completed");
    assert!(device.received.lock().unwrap().is_empty());
    let parts = requests[2]["messages"][2]["content"].as_array().unwrap();
    let text = parts.iter().find_map(|p| p["text"].as_str()).unwrap();
    let facts: Value = serde_json::from_str(text).unwrap();
    let read = &facts["confirmed_queries"][0];
    assert_eq!(read["name"], "scan_apps");
    assert_eq!(read["result"]["profile"]["installed_apps"], json!([]));
    assert_eq!(read["ok"], true);
    assert_eq!(read["args"]["query"], "absent");
    assert_eq!(read["returned_app_count"], 0);
}
