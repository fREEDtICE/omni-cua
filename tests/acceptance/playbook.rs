//! E2E-08/12/13/14. A controlled model stream gates the real Runtime via HTTP.
//! Never send the second command until the client sees the first device receipt.
use crate::e2e_harness::*;
use axum::{
    Json, Router,
    response::sse::{Event, Sse},
    routing::post,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use tokio::{
    sync::mpsc,
    time::{Duration, timeout},
};
use tokio_stream::wrappers::ReceiverStream;

mod corrections;
mod memory;
mod semantics;

type Feed = mpsc::Sender<Result<Event, Infallible>>;
struct Session {
    device: MockRemoteDevice,
    requests: mpsc::Receiver<(Value, Feed)>,
    url: String,
    _runtime: crate::ChildKillGuard,
    servers: [tokio::task::JoinHandle<()>; 2],
}

impl Drop for Session {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

impl Session {
    async fn start(device: MockRemoteDevice) -> Self {
        Self::with_context(device, json!({})).await
    }

    // Exercise the underlying device operations separately from Playbook.
    async fn json_atoms(device: MockRemoteDevice) -> Self {
        Self::with_context(
            device,
            json!({"playbook":false,"coord_space":"normalized_1"}),
        )
        .await
    }

    async fn with_context(device: MockRemoteDevice, context: Value) -> Self {
        Self::configured(device, context, &[]).await
    }

    async fn configured(
        mut device: MockRemoteDevice,
        context: Value,
        env: &[(&str, &str)],
    ) -> Self {
        // Pixel coordinates require a decodable frame, not the mock's placeholder JPEG.
        device
            .png_frame
            .get_or_insert(|_| grayscale(&vec![255; 640 * 400]));
        let (node, nh) = spawn_http_router(build_external_device_router(device.clone())).await;
        let (tx, requests) = mpsc::channel(8);
        let model = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    let (feed, rx) = mpsc::channel(8);
                    tx.send((body, feed)).await.unwrap();
                    Sse::new(ReceiverStream::new(rx))
                }
            }),
        );
        let (upstream, mh) = spawn_http_router(model).await;
        let (api, runtime) = spawn_with_env(None, env);
        let mut model = json!({"provider":"openai_compatible","model":"vision","base_url":format!("{upstream}/v1"),
            "coord_space":"pixel_resized","image_max_long_edge":640,"stream":true,"playbook":true});
        model
            .as_object_mut()
            .unwrap()
            .extend(context.as_object().unwrap().clone());
        let created: Value = reqwest::Client::new()
            .post(format!("{api}/v1/sessions"))
            .json(&json!({
                "remote_node_url":node,"model":model
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = created["session_id"].as_str().unwrap();
        Self {
            device,
            requests,
            url: format!("{api}/v1/sessions/{id}"),
            _runtime: runtime,
            servers: [nh, mh],
        }
    }

    async fn task(&self) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("{}/tasks", self.url))
            .json(&json!({"goal":"输入三行","timeout_ms":6000,"max_steps":6}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
    }

    async fn next(&mut self) -> (Value, Feed) {
        let (body, feed) = timeout(Duration::from_secs(3), self.requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
        assert!(
            !body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "tool" || m.get("tool_calls").is_some())
        );
        (body, feed)
    }
}

async fn send(feed: &Feed, text: &str) {
    let chunk = json!({"choices":[{"index":0,"delta":{"content":text}}]});
    feed.send(Ok(Event::default().data(chunk.to_string())))
        .await
        .unwrap();
}

async fn finish(feed: &Feed, text: &str) {
    send(feed, text).await;
    feed.send(Ok(Event::default().data("[DONE]")))
        .await
        .unwrap();
}

async fn until(response: &mut reqwest::Response, bytes: &mut Vec<u8>, count: usize) {
    timeout(Duration::from_secs(3), async {
        while String::from_utf8_lossy(bytes)
            .matches("event: action_executed")
            .count()
            < count
        {
            bytes.extend(
                response
                    .chunk()
                    .await
                    .unwrap()
                    .expect("stream ended before receipt"),
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn e2e_08_first_line_runs_before_stream_end_then_look_cuts_tail_and_verifies() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let mut response = session.task().await;
    let (first, feed) = session.next().await;
    send(&feed, "#type \"al").await;
    send(&feed, "pha\"\r").await;
    send(&feed, "\n").await;
    let mut bytes = Vec::new();
    until(&mut response, &mut bytes, 1).await;
    assert!(
        first["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("#type")
    );
    assert_eq!(first["messages"][2]["content"], "输入三行");
    assert_eq!(
        *session.device.received.lock().unwrap(),
        vec![json!({"op":"text_input","text":"alpha"})]
    );
    send(
        &feed,
        "#press enter\n#type \"beta\"\n#press enter\n#type \"gamma\"\n#press enter\n",
    )
    .await;
    until(&mut response, &mut bytes, 6).await;
    session.device.publish_next_frame();
    send(&feed, "#look\n#type \"stale\"\n").await;
    // No [DONE] on the old stream. The barrier itself must release the next turn.
    let (second, answer) = session.next().await;
    assert!(
        second["messages"]
            .as_array()
            .unwrap()
            .starts_with(first["messages"].as_array().unwrap())
    );
    assert!(
        message_texts(&second)
            .iter()
            .any(|s| s.contains("action_receipts step=6"))
    );
    finish(&answer, "#done \"actor claim\"\n").await;
    let (verifier, check) = session.next().await;
    assert!(
        verifier["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("#verify")
    );
    assert!(!verifier.to_string().contains("actor claim"));
    assert_eq!(image_count(&verifier), 1);
    finish(&check, "#verify 2 verified \"independent answer\"\n").await;
    bytes.extend(response.bytes().await.unwrap());
    let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_completed");
    assert_eq!(events.last().unwrap()["summary"], "independent answer");
    let pairs: Vec<_> = events
        .iter()
        .filter(|e| e["event"].as_str().unwrap().starts_with("action_"))
        .collect();
    assert_eq!(pairs.len(), 12);
    for (i, pair) in pairs.chunks_exact(2).enumerate() {
        assert_eq!(pair[0]["event"], "action_planned");
        assert_eq!(pair[1]["event"], "action_executed");
        assert_eq!(pair[0]["step"], i + 1);
        assert_eq!(pair[1]["step"], i + 1);
    }
    let atoms = session.device.received.lock().unwrap();
    assert_eq!(atoms.len(), 12);
    for (line, word) in atoms.chunks_exact(4).zip(["alpha", "beta", "gamma"]) {
        assert_eq!(line[0]["text"], word);
        assert_eq!(line[1], json!({"op":"key_down","key":"enter"}));
        assert_eq!(line[2], json!({"op":"sleep","ms":20}));
        assert_eq!(line[3], json!({"op":"key_up","key":"enter"}));
    }
}

/// E2E-12 protocol probe only. The model sees an artificial black/white image
/// and a loopback fixture, never a desktop, real application list or clipboard.
#[cfg(feature = "live-model")]
#[tokio::test]
async fn live_deepseek_playbook_read_and_verify() {
    assert!(std::env::var("DEEPSEEK_API_KEY").is_ok_and(|s| !s.trim().is_empty()));
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|_| grayscale(&[vec![255; 640 * 200], vec![0; 640 * 200]].concat()));
    let (node, listener) = spawn_http_router(build_external_device_router(dev.clone())).await;
    let (api, _server) = spawn_omni_cua_serve(None);
    let client = reqwest::Client::new();
    let session:Value=client.post(format!("{api}/v1/sessions")).json(&json!({
        "remote_node_url":node,
        "model":{"provider":"deepseek","model":"deepseek-flash","base_url":"https://api.deepseek.com/v1",
            "coord_space":"pixel_resized","image_max_long_edge":640,"stream":true,"playbook":true,
            "api_key_env":"DEEPSEEK_API_KEY"}
    })).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let id = session["session_id"].as_str().unwrap();
    let result=client.post(format!("{api}/v1/sessions/{id}/tasks"))
        .json(&json!({"goal":"Without changing anything, report the two screen colors from top to bottom in English.","timeout_ms":60000}))
        .send().await.unwrap().error_for_status().unwrap().text().await.unwrap();
    listener.abort();
    assert!(dev.received.lock().unwrap().is_empty());
    let events = assert_terminal(&result, "task_completed");
    let text = events.last().unwrap()["summary"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(text.find("white").unwrap() < text.find("black").unwrap());
}

#[tokio::test]
async fn e2e_08_blank_lines_commit_no_actions_and_do_not_delay_input() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let mut response = session.task().await;
    let (_, feed) = session.next().await;
    send(&feed, "\n\n#type \"alpha\"\n \t\r\n").await;
    let mut bytes = Vec::new();
    until(&mut response, &mut bytes, 1).await;
    session.device.publish_next_frame();
    finish(&feed, "\n#end\n\n").await;
    let (_, answer) = session.next().await;
    finish(&answer, "\r\n#done \"checked\"\n\n#end").await;
    let (_, check) = session.next().await;
    finish(&check, "\n#verify 2 verified \"alpha\"\n\n#end").await;
    bytes.extend(response.bytes().await.unwrap());
    let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_completed");
    assert_eq!(events.last().unwrap()["total_steps"], 1);
    assert_eq!(
        *session.device.received.lock().unwrap(),
        vec![json!({"op":"text_input","text":"alpha"})]
    );
}

#[tokio::test]
async fn e2e_08_corrections_keep_receipts_and_never_execute_rejected_tails() {
    let mut device = MockRemoteDevice::new();
    device.png_frame = Some(|seq| grayscale(&vec![seq as u8; 640 * 400]));
    let mut session = Session::start(device).await;
    let mut response = session.task().await;
    let (first, feed) = session.next().await;
    send(&feed, "#type \"alpha\"\n").await;
    let mut bytes = Vec::new();
    until(&mut response, &mut bytes, 1).await;
    session.device.publish_next_frame();
    finish(&feed, "#press end\n#type \"stale\"\n#done \"stale\"\n#end").await;

    let (second, retry) = session.next().await;
    assert!(
        second["messages"]
            .as_array()
            .unwrap()
            .starts_with(first["messages"].as_array().unwrap())
    );
    let history = message_texts(&second).join("\n");
    assert!(history.contains("INVALID_KEY") && history.contains("action_receipts step=1"));
    assert!(history.contains(
        "ERROR: INVALID_KEY\nRejected: #press (key: end)\nExecuted: 1 command this turn."
    ));
    assert!(
        history.contains("Continue from the current screen. Do not repeat successful actions.")
    );
    assert!(!history.contains("stale") && !history.contains("#press end"));
    assert_eq!(image_count(&second), 2);
    send(&retry, "#press enter\n").await;
    until(&mut response, &mut bytes, 2).await;
    session.device.publish_next_frame();
    finish(&retry, "#type \"not committed\"").await;

    let (third, corrected) = session.next().await;
    let history = message_texts(&third).join("\n");
    assert!(history.contains("MISSING_LF") && history.contains("action_receipts step=2"));
    assert!(history.contains(
        "ERROR: MISSING_LF\nRejected: incomplete final line\nExecuted: 1 command this turn."
    ));
    assert!(!history.contains("not committed"));
    send(
        &corrected,
        "#type \"beta\"\n#press enter\n#type \"gamma\"\n#press enter\n",
    )
    .await;
    until(&mut response, &mut bytes, 6).await;
    session.device.publish_next_frame();
    finish(&corrected, "#end").await;
    let (_, answer) = session.next().await;
    finish(&answer, "#done \"checked\"\n#end").await;
    let (verifier, check) = session.next().await;
    assert!(!verifier.to_string().contains("INVALID_KEY"));
    finish(&check, "#verify 4 verified \"three lines\"\n#end").await;
    bytes.extend(response.bytes().await.unwrap());
    let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_completed");
    assert_eq!(events.last().unwrap()["total_steps"], 6);
    let atoms = session.device.received.lock().unwrap();
    assert_eq!(atoms.len(), 12);
    for (row, expected) in atoms.chunks_exact(4).zip(["alpha", "beta", "gamma"]) {
        assert_eq!(row[0], json!({"op":"text_input","text":expected}));
        assert_eq!(row[1], json!({"op":"key_down","key":"enter"}));
        assert_eq!(row[3], json!({"op":"key_up","key":"enter"}));
    }
}

#[tokio::test]
async fn e2e_14_compaction_keeps_committed_commands_through_both_corrections() {
    let mut session = Session::with_context(MockRemoteDevice::new(),
        json!({"context_window":32768,"compaction_mode":"deterministic","compaction_trigger_ratio":0.001})
    ).await;
    let mut response = session.task().await;
    // Leave some older history eligible for folding during the correction.
    let (_, look) = session.next().await;
    finish(&look, "#look\n#end").await;
    let (_, feed) = session.next().await;
    send(&feed, "#type \"alpha\"\n#press enter\n").await;
    let mut bytes = Vec::new();
    until(&mut response, &mut bytes, 2).await;
    session.device.publish_next_frame();
    finish(&feed, "#press end\n#end").await;
    for n in 1..=2 {
        let (request, next) = session.next().await;
        let text = message_texts(&request).join("\n");
        assert!(text.contains("compacted_session_ledger("));
        assert!(text.contains(&format!("playbook_error {n}/2")));
        let count = if n == 1 { 2 } else { 0 };
        assert!(message_texts(&request).iter().any(|msg| {
            msg.contains(&format!("playbook_error {n}/2"))
                && msg.contains(&format!("Executed: {count} commands this turn."))
        }));
        assert!(text.contains("#type \"alpha\""));
        assert!(text.contains("action_receipts step=1") && text.contains("action_receipts step=2"));
        assert!(text.contains("post_action_observation:"));
        finish(
            &next,
            if n == 1 {
                "#press end\n#end"
            } else {
                "#blocked \"stopped\"\n#end"
            },
        )
        .await;
    }
    bytes.extend(response.bytes().await.unwrap());
    assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_stagnated");
    assert_eq!(session.device.received.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn e2e_08_corrections_share_a_task_budget_and_exclude_transport_and_safety_failures() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let response = session.task().await;
    let (_, feed) = session.next().await;
    finish(&feed, "#drag 10 10 20 20 13\n#end").await;
    let (request, second) = session.next().await;
    assert!(
        message_texts(&request)
            .join("\n")
            .contains("INVALID_GESTURE")
    );
    finish(&second, "#look").await;
    let (request, third) = session.next().await;
    assert!(message_texts(&request).join("\n").contains("MISSING_LF"));
    finish(&third, "#press end\n#type \"stale\"\n#end").await;
    let wire = response.text().await.unwrap();
    let events = assert_terminal(&wire, "task_failed");
    assert_eq!(
        events.last().unwrap()["reason"],
        "playbook correction budget exhausted"
    );
    assert!(session.requests.try_recv().is_err());
    assert!(session.device.received.lock().unwrap().is_empty());

    for text in [
        "#url \"file:///tmp/invalid\"\n#end",
        "#press end\n#end\n#click 7 8\n",
        "#press end\n",
    ] {
        let mut session = Session::start(MockRemoteDevice::new()).await;
        let response = session.task().await;
        let (_, feed) = session.next().await;
        if text == "#press end\n" {
            send(&feed, text).await;
            drop(feed);
        } else {
            finish(&feed, text).await;
        }
        let wire = response.text().await.unwrap();
        assert_terminal(&wire, "task_failed");
        assert!(session.requests.try_recv().is_err());
        assert!(session.device.received.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn e2e_08_unterminated_or_invalid_line_never_authorizes_the_tail() {
    for text in [
        "#type \"missing LF\"",
        "explanation\n#click 320 200\n",
        "#click 1001 200\n#type \"later\"\n",
        "#hotkey shift+shift\n#type \"later\"\n",
        "#down left\n#type \"later\"\n",
        "#press unknown\n#type \"later\"\n",
    ] {
        let mut session = Session::start(MockRemoteDevice::new()).await;
        let response = session.task().await;
        let (_, feed) = session.next().await;
        finish(&feed, text).await;
        for _ in 0..2 {
            let (request, retry) = session.next().await;
            assert!(
                message_texts(&request)
                    .join("\n")
                    .contains("playbook_error")
            );
            assert!(!request.to_string().contains("later"));
            finish(&retry, text).await;
        }
        let wire = response.text().await.unwrap();
        assert_terminal(&wire, "task_failed");
        assert!(wire.contains("playbook correction budget exhausted"));
        assert!(session.requests.try_recv().is_err());
        assert!(!wire.contains("action_planned"));
        assert!(session.device.received.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn e2e_08_truncated_stream_only_commits_complete_records_once() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let response = session.task().await;
    let (_, feed) = session.next().await;
    send(&feed, "#type \"中文\\n#click 500 500\\\"!\"\n#press enter").await;
    drop(feed);
    let wire = response.text().await.unwrap();
    assert_terminal(&wire, "task_failed");
    assert_eq!(wire.matches("event: action_executed").count(), 1);
    assert_eq!(
        *session.device.received.lock().unwrap(),
        vec![json!({"op":"text_input","text":"中文\n#click 500 500\"!"})]
    );
    assert!(session.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_08_correction_never_extends_the_action_budget() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let response = reqwest::Client::new()
        .post(format!("{}/tasks", session.url))
        .json(&json!({"goal":"输入 alpha","max_steps":1,"timeout_ms":5000}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let (_, feed) = session.next().await;
    finish(&feed, "#type \"alpha\"\n#press end\n#end").await;
    let wire = response.text().await.unwrap();
    let events = assert_terminal(&wire, "task_failed");
    assert_eq!(
        events.last().unwrap()["reason"],
        "reached max_steps (1) without completion"
    );
    assert!(session.requests.try_recv().is_err());
    assert_eq!(
        *session.device.received.lock().unwrap(),
        vec![json!({"op":"text_input","text":"alpha"})]
    );
}

// A usage event proves that Runtime has consumed the preceding model records.
async fn wait_for_usage(feed: &Feed, response: &mut reqwest::Response) -> Vec<u8> {
    let usage = json!({"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":7}});
    feed.send(Ok(Event::default().data(usage.to_string())))
        .await
        .unwrap();
    let mut bytes = Vec::new();
    timeout(Duration::from_secs(3), async {
        while !String::from_utf8_lossy(&bytes).contains("event: usage_update") {
            bytes.extend(response.chunk().await.unwrap().unwrap());
        }
    })
    .await
    .unwrap();
    bytes
}

#[tokio::test]
async fn e2e_13_stop_during_invalid_response_prevents_correction() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let mut response = session.task().await;
    let (_, feed) = session.next().await;
    send(&feed, "#press end\n#type \"stale\"\n").await;
    let mut bytes = wait_for_usage(&feed, &mut response).await;
    reqwest::Client::new()
        .post(format!("{}/stop", session.url))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    bytes.extend(response.bytes().await.unwrap());
    assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_cancelled");
    assert!(session.device.received.lock().unwrap().is_empty());
    assert!(session.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_13_stop_drops_queued_inputs_during_a_gesture() {
    let mut session = Session::start(MockRemoteDevice::with_block_atoms(true)).await;
    let response = session.task().await;
    let (_, feed) = session.next().await;
    send(&feed, "#drag 160 40 480 360 500\n#type \"later\"\n").await;
    timeout(
        Duration::from_secs(3),
        session.device.atom_started.notified(),
    )
    .await
    .unwrap();
    reqwest::Client::new()
        .post(format!("{}/stop", session.url))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let wire = response.text().await.unwrap();
    assert_terminal(&wire, "task_cancelled");
    assert!(
        session
            .device
            .stop_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
    );
    let atoms = session.device.received.lock().unwrap();
    assert_eq!(atoms[0]["x"], 0.25);
    assert_eq!(atoms[1]["op"], "pointer_down");
    assert_eq!(atoms.last().unwrap()["op"], "pointer_up");
    assert_eq!(
        atoms.iter().filter(|a| a["op"] == "pointer_move").count(),
        51
    );
    assert!(!atoms.iter().any(|a| a["op"] == "text_input"));
}

#[tokio::test]
async fn e2e_11_playbook_only_advertises_current_commands() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let response = session.task().await;
    let (body, feed) = session.next().await;
    let prompt = body["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("#findapps \"keyword\"") && prompt.contains("installed apps"));
    for removed in ["#apps", "#circle", "#path", "#setclip", "#getclip"] {
        assert!(!prompt.contains(removed));
    }
    finish(&feed, "#blocked \"no matching app\"\n#end").await;
    assert_terminal(&response.text().await.unwrap(), "task_stagnated");
}

#[tokio::test]
async fn e2e_02_11_18_removed_commands_cannot_read_write_or_run_the_tail() {
    for line in [
        "#getclip",
        "#setclip \"secret text\"",
        "#circle 500 500 200 600",
        "#path 600 200 300 400 500",
        "#apps \"paper\"",
        "#findapps \"   \"",
    ] {
        let mut dev = MockRemoteDevice::new();
        dev.clipboard_read = Some("private_readback");
        let mut session = Session::start(dev).await;
        let response = session.task().await;
        let (_, feed) = session.next().await;
        let scans = session.device.scans.lock().unwrap().len();
        finish(&feed, &format!("{line}\n#type \"stale\"\n#end")).await;
        let (body, retry) = session.next().await;
        let text = message_texts(&body).join("\n");
        assert!(text.contains("INVALID_COMMAND"), "{line}");
        assert!(!text.contains("private_readback") && !text.contains("secret text"));
        finish(&retry, "#blocked \"unsupported\"\n#end").await;
        let wire = response.text().await.unwrap();
        assert_terminal(&wire, "task_stagnated");
        assert!(!wire.contains("action_planned"));
        assert!(session.device.received.lock().unwrap().is_empty());
        assert_eq!(session.device.scans.lock().unwrap().len(), scans);
    }
}

#[tokio::test]
async fn e2e_14_queries_and_launch_force_reobservation_and_block_stale_writes() {
    let mut dev = MockRemoteDevice::new();
    dev.find_apps = |keyword| {
        assert_eq!(keyword, "paper");
        vec![json!({"id":"com.example.paper","name":"Paper","category":"drawing"})]
    };
    let mut session = Session::start(dev).await;
    let mut response = session.task().await;
    let (_, feed) = session.next().await;
    send(&feed, "#findapps \"paper\"\n#click 320 200\n").await;
    let (next, launch) = session.next().await;
    assert!(
        session
            .device
            .scans
            .lock()
            .unwrap()
            .iter()
            .any(|s| s["app_query"] == "paper")
    );
    assert!(
        message_texts(&next)
            .iter()
            .any(|t| t.contains("command_result") && t.contains("installed_apps"))
    );
    let results: Value = message_texts(&next)
        .iter()
        .find_map(|text| text.strip_prefix("command_result: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .unwrap();
    let app = &results[0]["data"]["profile"]["installed_apps"][0];
    assert_eq!(app["name"], "Paper");
    assert_eq!(app["id"], "com.example.paper");
    send(&launch, &format!("#open {}\n#type \"later\"\n", app["id"])).await;
    let mut bytes = Vec::new();
    until(&mut response, &mut bytes, 1).await;
    session.device.publish_next_frame();
    let (refreshed, last) = session.next().await;
    assert!(
        message_texts(&refreshed)
            .iter()
            .any(|t| t.contains("post_action_observation:") && t.contains("frame_seq=2"))
    );
    finish(&last, "#blocked \"no matching window\"\n#end").await;
    bytes.extend(response.bytes().await.unwrap());
    let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_stagnated");
    assert_eq!(events.last().unwrap()["reason"], "no matching window");
    let atoms = session.device.received.lock().unwrap();
    assert_eq!(atoms.len(), 1);
    assert_eq!(atoms[0]["op"], "os_open");
    assert_eq!(atoms[0]["target"]["value"], app["id"]);
}

#[tokio::test]
async fn e2e_14_same_turn_claim_is_deferred_and_verifier_cannot_act() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let mut response = session.task().await;
    let (_, feed) = session.next().await;
    send(&feed, "#type \"alpha\"\n").await;
    let mut bytes = vec![];
    until(&mut response, &mut bytes, 1).await;
    session.device.publish_next_frame();
    finish(&feed, "#done \"premature\"\n#end").await;
    let (body, next) = session.next().await;
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("#type")
    );
    finish(&next, "#done \"checked\"\n#end").await;
    let (body, verifier) = session.next().await;
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("#verify")
    );
    finish(
        &verifier,
        "#click 320 200\n#verify 2 verified \"passed\"\n#end",
    )
    .await;
    bytes.extend(response.bytes().await.unwrap());
    assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_failed");
    assert_eq!(session.device.received.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_12_rejects_conflicting_protocols_before_connecting() {
    let (api, _runtime) = spawn_omni_cua_serve(None);
    for (field, value) in [
        ("native_tools", json!(true)),
        ("stream", json!(false)),
        ("coord_space", json!("normalized_1")),
        ("coord_space", json!("normalized_1000")),
    ] {
        let mut model = json!({"provider":"openai_compatible","model":"vision","base_url":"http://127.0.0.1:1/v1",
            "coord_space":"pixel_resized","image_max_long_edge":640,"stream":true,"playbook":true});
        model[field] = value;
        let result = reqwest::Client::new()
            .post(format!("{api}/v1/sessions"))
            .json(&json!({"remote_node_url":"http://127.0.0.1:1","model":model}))
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), 400);
        assert!(result.text().await.unwrap().contains("playbook"));
    }
}

#[tokio::test]
async fn e2e_16_commands_expand_into_balanced_device_batches() {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|_| grayscale(&vec![220; 640 * 400]));
    let mut session = Session::start(dev).await;
    let mut response = session.task().await;
    let (_, feed) = session.next().await;
    send(
        &feed,
        "#doubleclick 160 200\n#hotkey primary+a\n#drag 160 200 480 200 600\n",
    )
    .await;
    let mut bytes = vec![];
    until(&mut response, &mut bytes, 3).await;
    session.device.publish_next_frame();
    send(&feed, "#look\n").await;
    let (_, decision) = session.next().await;
    finish(
        &decision,
        "#blocked \"test complete, no visible editor\"\n#end",
    )
    .await;
    bytes.extend(response.bytes().await.unwrap());
    let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_stagnated");
    let batches = events
        .iter()
        .filter(|e| e["event"] == "action_planned")
        .map(|e| e["atoms"].as_array().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(batches.len(), 3);
    assert_eq!(batches[0][0]["x"], 0.25);
    assert_eq!(
        batches[0]
            .iter()
            .filter(|op| op["op"] == "pointer_up")
            .count(),
        2
    );
    assert_eq!(batches[1][0]["key"], "primary");
    assert_eq!(batches[1][1]["key"], json!({"char":"a"}));
    assert_eq!(batches[1][4]["op"], "key_up");
    let drag = batches[2];
    assert_eq!(drag[0]["x"], 0.25);
    assert_eq!(drag[1]["op"], "pointer_down");
    assert_eq!(drag.last().unwrap()["op"], "pointer_up");
    let moves: Vec<_> = drag
        .iter()
        .filter(|op| op["op"] == "pointer_move")
        .collect();
    assert_eq!(moves.len(), 61);
    assert_eq!(moves.last().unwrap()["x"], 0.75);
    assert_eq!(
        drag.iter().filter_map(|op| op["ms"].as_u64()).sum::<u64>(),
        600
    );
    assert_eq!(
        batches.into_iter().flatten().collect::<Vec<_>>(),
        session
            .device
            .received
            .lock()
            .unwrap()
            .iter()
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn e2e_18_cli_circle_reaches_device_as_one_json_atom_batch() {
    let plan = crate::commands_e2e::emit(
        "pointer path",
        &json!({
            "circle":{"center":[0.5,0.5],"radius":0.2,"segments":48},
            "viewport":[640,400],"duration_ms":600
        }),
    );
    let mut session = Session::json_atoms(MockRemoteDevice::new()).await;
    let mut response = session.task().await;
    let (_, feed) = session.next().await;
    send(&feed, &plan.to_string()).await;
    let mut bytes = Vec::new();
    until(&mut response, &mut bytes, 1).await;
    session.device.publish_next_frame();
    finish(&feed, "\n").await;
    let (_, decision) = session.next().await;
    finish(&decision, r#"{"stagnated":"no visible editor"}"#).await;
    bytes.extend(response.bytes().await.unwrap());
    let events = assert_terminal(std::str::from_utf8(&bytes).unwrap(), "task_stagnated");
    let batches = events
        .iter()
        .filter(|e| e["event"] == "action_planned")
        .map(|e| e["atoms"].as_array().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(batches.len(), 1);
    let circle = batches[0];
    assert_eq!(circle[0]["x"], 0.625);
    assert_eq!(circle[0]["y"], 0.5);
    assert_eq!(circle[1]["op"], "pointer_down");
    assert_eq!(circle.last().unwrap()["op"], "pointer_up");
    assert_eq!(
        circle
            .iter()
            .filter(|op| op["op"] == "pointer_move")
            .count(),
        49
    );
    assert_eq!(
        circle
            .iter()
            .filter_map(|op| op["ms"].as_u64())
            .sum::<u64>(),
        600
    );
    let device = session.device.received.lock().unwrap();
    assert_eq!(
        batches.into_iter().flatten().collect::<Vec<_>>(),
        device.iter().collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn e2e_07_look_discards_stale_input_but_preserves_received_usage() {
    let mut session = Session::start(MockRemoteDevice::new()).await;
    let response = session.task().await;
    let (_, feed) = session.next().await;
    let chunk = json!({
        "choices":[{"index":0,"delta":{"content":"#move 320 200\n#look\n#click 320 200\n"}}],
        "usage":{"prompt_tokens":1024,"prompt_cache_hit_tokens":800,"completion_tokens":18}
    });
    feed.send(Ok(Event::default().data(chunk.to_string())))
        .await
        .unwrap();
    let (_, next) = session.next().await;
    finish(&next, "#blocked \"no editor\"\n#end").await;
    let events = assert_terminal(&response.text().await.unwrap(), "task_stagnated");
    assert_eq!(session.device.received.lock().unwrap().len(), 1);
    let usage = events
        .iter()
        .filter(|e| e["event"] == "usage_update")
        .collect::<Vec<_>>();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["prompt_cache_hit_tokens"], 800);
}

/// E2E-08: LF, not the upstream provider's delta size, is the commit boundary.
#[tokio::test]
async fn e2e_08_late_framing_errors_cannot_revoke_committed_lines() {
    for look in [false, true] {
        for split in [false, true] {
            let mut session = Session::start(MockRemoteDevice::new()).await;
            let response = session.task().await;
            let (_, feed) = session.next().await;
            let first = if look {
                "#type \"alpha\"\n#look\n"
            } else {
                "#type \"alpha\"\n"
            };
            let extra = "#end\n#type \"later\"\n";
            if split {
                send(&feed, first).await;
                send(&feed, extra).await;
            } else {
                send(&feed, &format!("{first}{extra}")).await;
            }
            if look {
                let (_, next) = session.next().await;
                finish(&next, "#blocked \"no editor\"\n#end").await;
            }
            let result = response.text().await.unwrap();
            assert_terminal(
                &result,
                if look {
                    "task_stagnated"
                } else {
                    "task_failed"
                },
            );
            assert_eq!(
                *session.device.received.lock().unwrap(),
                vec![json!({"op":"text_input","text":"alpha"})]
            );
            assert_eq!(result.matches("event: action_executed").count(), 1);
        }
    }
}

#[tokio::test]
async fn e2e_14_json_final_read_does_not_start_another_model_request() {
    let mut device = MockRemoteDevice::new();
    device.clipboard_read = Some("private_readback");
    let mut session = Session::json_atoms(device).await;
    let response = reqwest::Client::new()
        .post(format!("{}/tasks", session.url))
        .json(&json!({"goal":"Check the clipboard","timeout_ms":2000,"max_steps":1}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let (_, feed) = session.next().await;
    finish(&feed, r#"{"op":"clipboard_get"}"#).await;
    let wire = response.text().await.unwrap();
    let events = assert_terminal(&wire, "task_failed");
    assert!(
        session.requests.try_recv().is_err(),
        "readback sent beyond max_steps"
    );
    assert_eq!(
        events.last().unwrap()["reason"],
        "reached max_steps (1) without completion"
    );
    assert_eq!(
        *session.device.received.lock().unwrap(),
        vec![json!({"op":"clipboard_get"})]
    );
}
