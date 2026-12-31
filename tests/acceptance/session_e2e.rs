use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::e2e_harness::{
    MockRemoteDevice, assert_terminal, build_external_device_router, image_count, message_texts,
    openai_sse_events, spawn_http_router, spawn_omni_cua_serve,
};

async fn submit_task(client: &reqwest::Client, url: &str, request: Value) -> String {
    let stream = client
        .post(url)
        .json(&request)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_terminal(&stream, "task_completed");
    stream
}

// Inspect the actual model request. Recovery guidance must survive continue/fresh
// without adding case-specific instructions to the user's goal (E2E-01/06/11/14).
fn assert_recovery_prompt(body: &Value) {
    let system = &body["messages"][0];
    assert_eq!(system["role"], "system");
    let prefix: Value = serde_json::from_str(system["content"].as_str().unwrap()).unwrap();
    let prompt = prefix["system_prompt"].as_str().unwrap();
    for rule in [
        "blocking dialog",
        "the user's target",
        "reversible dismissal",
        "end the response after dismissal",
        "next screenshot",
        "without explicit authorization",
        "Judge the result after each batch",
        "change strategy",
        "different control",
        "nearby coordinates",
        "APP_NOT_FOUND",
        "avoid duplicate side effects",
    ] {
        assert!(prompt.contains(rule), "missing recovery guidance: {rule}");
    }
}

fn json_system_prompt(body: &Value) -> String {
    let system = &body["messages"][0];
    assert_eq!(system["role"], "system");
    let prefix: Value = serde_json::from_str(system["content"].as_str().unwrap()).unwrap();
    prefix["system_prompt"].as_str().unwrap().to_string()
}

/// User-facing black-box E2E-19 (real `omni-cua serve` binary):
/// Interactive long-session flow — idle status -> live `running` status (redacted, zero-image) ->
/// default `continue` follow-up preserving history & `SealedPrefix` -> explicit `fresh` reset
/// preserving `SealedPrefix` -> `DELETE` session -> `404` status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_e2e_long_session_continue_fresh_and_live_status() {
    let dev = MockRemoteDevice::new();
    let (node_url, node_srv) = spawn_http_router(build_external_device_router(dev.clone())).await;

    let entered_t1 = Arc::new(Notify::new());
    let release_t1 = Arc::new(Notify::new());
    let entered_srv = Arc::clone(&entered_t1);
    let release_srv = Arc::clone(&release_t1);
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);

    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            let entered_srv = Arc::clone(&entered_srv);
            let release_srv = Arc::clone(&release_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                if step == 0 {
                    entered_srv.notify_one();
                    release_srv.notified().await;
                }
                let summary = format!("task-{}-finished", step + 1);
                let content = json!({ "done": true, "summary": summary }).to_string();
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in openai_sse_events(&content, 1600 + (step as u64) * 200) {
                    let _ = tx.send(Ok(ev)).await;
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, model_srv) = spawn_http_router(model_router).await;
    let (api_url, _api_guard) = spawn_omni_cua_serve(None);
    let client = reqwest::Client::new();

    let created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "model": {
                "provider": "openai_compatible",
                "model": "qwen2.5vl:7b",
                "base_url": format!("{model_url}/v1"),
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true,
                "request_timeout_secs": 30,
                "context_window": 16384
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_string();

    // 1. Idle before first task.
    let idle: Value = client
        .get(format!("{api_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(idle["phase"], json!("idle"));
    assert_eq!(idle["completed_tasks"], json!(0));

    // 2. Task 1 with synthetic secret-shaped token in goal -> live status is `running`,
    //    redacted, and embeds zero image payloads.
    let goal_secret = format!("{}e2eSecretGoalToken12345", "sk-proj-");
    let t1_client = client.clone();
    let t1_url = format!("{api_url}/v1/sessions/{sid}/tasks");
    let t1_goal = format!("remember todo item alpha ({goal_secret})");
    let t1_handle =
        tokio::spawn(
            async move { submit_task(&t1_client, &t1_url, json!({"goal":t1_goal})).await },
        );
    entered_t1.notified().await;
    let running_raw = client
        .get(format!("{api_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!running_raw.contains("data:image/"));
    assert!(!running_raw.contains(&goal_secret));
    let running: Value = serde_json::from_str(&running_raw).unwrap();
    assert_eq!(running["phase"], json!("running"));
    assert!(
        running["active_goal"]
            .as_str()
            .is_some_and(|g| g.contains("remember todo item alpha"))
    );
    release_t1.notify_one();
    assert!(t1_handle.await.unwrap().contains("task_completed"));

    // 3. Task 2 (default `continue`): inherits Task 1 memory & byte-identical SealedPrefix.
    dev.publish_next_frame();
    let task_url = format!("{api_url}/v1/sessions/{sid}/tasks");
    let t2_sse = submit_task(
        &client,
        &task_url,
        json!({"goal":"send todo item alpha to notes"}),
    )
    .await;
    assert!(t2_sse.contains("task_completed"));

    // 4. Task 3 (explicit `fresh`): resets history while keeping identical SealedPrefix.
    dev.publish_next_frame();
    let t3_sse = submit_task(
        &client,
        &task_url,
        json!({"goal":"unrelated weather lookup","context_mode":"fresh"}),
    )
    .await;
    assert!(t3_sse.contains("task_completed"));

    let post_status: Value = client
        .get(format!("{api_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(post_status["phase"], json!("idle"));
    assert_eq!(post_status["completed_tasks"], json!(3));

    // Delete session -> status returns 404.
    let del = client
        .delete(format!("{api_url}/v1/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), reqwest::StatusCode::OK);
    let gone = client
        .get(format!("{api_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), reqwest::StatusCode::NOT_FOUND);

    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[0]["messages"][0], bodies[1]["messages"][0]);
    assert_eq!(bodies[0]["messages"][0], bodies[2]["messages"][0]);
    assert_recovery_prompt(&bodies[0]);
    let t2_texts = message_texts(&bodies[1]);
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("goal: remember todo item alpha"))
    );
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("task_outcome(completed): task-1-finished"))
    );
    assert!(t2_texts.iter().any(|t| t.contains("task-1-finished")));
    assert!(t2_texts.iter().any(|t| t.contains("send todo item alpha")));
    assert_eq!(image_count(&bodies[1]), 2);
    let t3_texts = message_texts(&bodies[2]);
    assert!(
        !t3_texts
            .iter()
            .any(|t| t.contains("todo item alpha") || t.contains("task_outcome("))
    );
    assert!(!t3_texts.iter().any(|t| t.contains("task-1-finished")));
    assert!(
        t3_texts
            .iter()
            .any(|t| t.contains("unrelated weather lookup"))
    );
    assert_eq!(image_count(&bodies[2]), 1);

    model_srv.abort();
    node_srv.abort();
}

/// User-facing black-box E2E-11/14: JSON prompt explicitly defines current-image coordinate
/// units, preserves the original byte budget for all three coord spaces, and guides dense input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_json_prompt_units_budget_and_input_strategy() {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|seq| crate::e2e_harness::grayscale(&vec![seq as u8; 640 * 400]));
    let (node_url, node_srv) = spawn_http_router(build_external_device_router(dev.clone())).await;
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            seen_srv.lock().unwrap().push(body);
            async move {
                let content = json!({"done": true, "summary": "guidance-checked"}).to_string();
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in openai_sse_events(&content, 1200) {
                    let _ = tx.send(Ok(ev)).await;
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, model_srv) = spawn_http_router(model_router).await;
    let (api_url, _api_guard) = spawn_omni_cua_serve(None);
    let client = reqwest::Client::new();
    let spaces = [
        ("normalized_1000", 3824usize, "[0, 1000]"),
        ("normalized_1", 3826usize, "[0.0, 1.0]"),
        (
            "pixel_resized",
            3836usize,
            "current resized image width and height",
        ),
    ];
    for (space, _, _) in spaces {
        let created: Value = client
            .post(format!("{api_url}/v1/sessions"))
            .json(&json!({
                "remote_node_url": node_url,
                "model": {
                    "provider": "openai_compatible",
                    "model": "qwen2.5vl:7b",
                    "base_url": format!("{model_url}/v1"),
                    "coord_space": space,
                    "image_max_long_edge": 1280,
                    "stream": true,
                    "request_timeout_secs": 30,
                    "context_window": 16384
                }
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let sid = created["session_id"].as_str().unwrap();
        submit_task(
            &client,
            &format!("{api_url}/v1/sessions/{sid}/tasks"),
            json!({"goal": "act on the visible control", "max_steps": 2}),
        )
        .await;
    }
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), spaces.len());
    for ((space, budget, unit), body) in spaces.iter().zip(&bodies) {
        assert_recovery_prompt(body);
        let prompt = json_system_prompt(body);
        assert!(
            prompt.len() <= *budget,
            "{space}: prompt {} bytes exceeds original budget {budget}",
            prompt.len()
        );
        for rule in [
            "latest full active-display image",
            "top-left",
            "x by width, y by height",
            "target center",
            "window-local",
            "device logical/physical pixels",
            "older images",
            unit,
            "printable char",
            "no click/drag ops",
            "initial_device_profile.installed_apps",
            "scan_apps_result",
            "Never guess or invent app names",
            "avoid duplicate side effects",
            "Judge the result after each batch",
            "including reused images",
            "do not repeat input",
            "relocate on the latest image",
            "change strategy",
            "never replay a possibly effective action",
            "small dense keys",
            "confirmed focus",
            "keyboard support",
            "verifiable direct text/named keys",
            "speculative repeated clicks",
            "respect explicit click/drag requests",
            "different control",
            "nearby coordinates",
            "stagnated",
            "action_receipts",
            "Release every key_down/pointer_down",
        ] {
            assert!(
                prompt.contains(rule),
                "{space}: missing prompt rule: {rule}"
            );
        }
        assert!(
            !prompt.contains("single char"),
            "{space}: old char wording remains"
        );
        for example in ["Freeform", "calculator", "browser"] {
            assert!(
                !prompt.contains(example),
                "{space}: app example remains: {example}"
            );
        }
        for op in [
            "pointer_move",
            "pointer_down",
            "pointer_up",
            "wheel",
            "key_down",
            "key_up",
            "text_input",
            "clipboard_set",
            "clipboard_get",
            "scan_device",
            "scan_apps",
            "os_open",
            "sleep",
        ] {
            assert!(prompt.contains(op), "{space}: schema missing {op}");
        }
        assert!(
            prompt.contains("\"enter\""),
            "{space}: enter key example missing"
        );
        assert!(
            prompt.contains("type_enter"),
            "{space}: enter idiom missing"
        );
    }
    model_srv.abort();
    node_srv.abort();
}

/// User-facing black-box E2E-17/18: JSON prompt aims ordinary clicks at target centers but
/// keeps drag endpoints, pinch contacts, and ordered path samples off a single control center.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_json_prompt_aims_clicks_not_all_paths_at_center() {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|seq| crate::e2e_harness::grayscale(&vec![seq as u8; 640 * 400]));
    let (node_url, node_srv) = spawn_http_router(build_external_device_router(dev.clone())).await;
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            seen_srv.lock().unwrap().push(body);
            async move {
                let content = json!({"done": true, "summary": "path-guidance-checked"}).to_string();
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in openai_sse_events(&content, 1200) {
                    let _ = tx.send(Ok(ev)).await;
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, model_srv) = spawn_http_router(model_router).await;
    let (api_url, _api_guard) = spawn_omni_cua_serve(None);
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "model": {
                "provider": "openai_compatible",
                "model": "qwen2.5vl:7b",
                "base_url": format!("{model_url}/v1"),
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true,
                "request_timeout_secs": 30,
                "context_window": 16384
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap();
    submit_task(
        &client,
        &format!("{api_url}/v1/sessions/{sid}/tasks"),
        json!({"goal": "use the visible gesture surface", "max_steps": 2}),
    )
    .await;
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    let prompt = json_system_prompt(&bodies[0]);
    assert!(
        prompt.len() <= 3824,
        "prompt {} bytes exceeds budget",
        prompt.len()
    );
    for rule in [
        "aim clicks at target center",
        "unless the user specifies another position",
        "drag uses required start/end",
        "pinch distinct contacts",
        "pointer_move keeps ordered path points",
        "never snapped to a control center",
    ] {
        assert!(
            prompt.contains(rule),
            "JSON prompt missing path rule: {rule}"
        );
    }
    assert!(
        !prompt.contains("at height) at target center"),
        "JSON prompt still aims all points at target center"
    );
    model_srv.abort();
    node_srv.abort();
}

/// User-facing black-box E2E-20 (real `omni-cua serve` binary):
/// Local bounded-context model (Ollama-style) automatically compacts via L1+L2 deterministic
/// epoch ledger and records `context_compacted` in `OMNI_CUA_TRACE_FILE`, while a misconfigured
/// tiny `context_window` fails cleanly before issuing any upstream model call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_e2e_bounded_context_compaction_and_hard_guard() {
    // Compaction needs distinct images. The default fixture repeats the same JPEG.
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(|seq| crate::e2e_harness::grayscale(&vec![seq as u8; 640 * 400]));
    let (node_url, node_srv) = spawn_http_router(build_external_device_router(dev.clone())).await;

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);
    let dev_srv = dev.clone();

    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            let dev_srv = dev_srv.clone();
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                let content = if step < 3 {
                    let pad = "w".repeat(1200);
                    format!(
                        r#"{{"atoms":[{{"op":"text_input","text":"ok"}}],"raw_macro":"batch_{}_{pad}"}}"#,
                        step + 1
                    )
                } else {
                    r#"{"done":true,"summary":"bounded-local-vl-complete"}"#.to_string()
                };
                let prompt_tokens = if step == 2 { 3_400 } else { 1_200 };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    for ev in openai_sse_events(&content, prompt_tokens) {
                        let _ = tx.send(Ok(ev)).await;
                    }
                    if step < 3 {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        dev_srv.publish_next_frame();
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, model_srv) = spawn_http_router(model_router).await;

    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let trace_path = std::env::temp_dir().join(format!("omni_cua_bb_w7a_{uniq}.jsonl"));
    let (api_url, _api_guard) = spawn_omni_cua_serve(Some(&trace_path));
    let client = reqwest::Client::new();

    // Scenario A: 4-turn workflow under bounded 4096-token Ollama-style config compacts & completes.
    let created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "model": {
                "provider": "openai_compatible",
                "model": "qwen2.5vl:7b",
                "base_url": format!("{model_url}/v1"),
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true,
                "request_timeout_secs": 120,
                "context_window": 4096,
                "max_context_images": 4,
                "compaction_mode": "deterministic",
                "compaction_trigger_ratio": 0.75,
                "keep_recent_images": 1
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_string();

    let sse = client
        .post(format!("{api_url}/v1/sessions/{sid}/tasks"))
        .json(&json!({ "goal": "complete 4-step local workflow", "max_steps": 6 }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sse.contains("task_completed"), "unexpected SSE: {sse}");

    let st: Value = client
        .get(format!("{api_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(st["compaction_count"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(st["completed_tasks"], json!(1));

    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 4);
    assert_terminal(&sse, "task_completed");
    assert_compacted_history(&bodies, dev.png_frame.unwrap());

    let trace_raw = std::fs::read_to_string(&trace_path).unwrap();
    let _ = std::fs::remove_file(&trace_path);
    assert!(
        trace_raw
            .lines()
            .any(|l| l.contains("\"span\":\"context_compacted\"")),
        "expected context_compacted span in perf trace"
    );

    // Scenario B: Tiny `context_window = 512` fails cleanly before calling upstream model.
    let tiny_calls = Arc::new(AtomicUsize::new(0));
    let tiny_calls_srv = Arc::clone(&tiny_calls);
    let tiny_model = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let tiny_calls_srv = Arc::clone(&tiny_calls_srv);
            async move {
                tiny_calls_srv.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }),
    );
    let (tiny_model_url, tiny_model_srv) = spawn_http_router(tiny_model).await;
    let tiny_created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "model": {
                "provider": "openai_compatible",
                "model": "qwen2.5vl:7b",
                "base_url": format!("{tiny_model_url}/v1"),
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true,
                "context_window": 512,
                "compaction_mode": "deterministic"
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tiny_sid = tiny_created["session_id"].as_str().unwrap();
    let tiny_sse = client
        .post(format!("{api_url}/v1/sessions/{tiny_sid}/tasks"))
        .json(&json!({ "goal": "cannot fit tiny window" }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        tiny_sse.contains("task_failed") && tiny_sse.contains("context_window"),
        "expected explicit context_window hard-guard task_failed, got: {tiny_sse}"
    );
    assert_terminal(&tiny_sse, "task_failed");
    assert_eq!(tiny_calls.load(Ordering::SeqCst), 0);

    tiny_model_srv.abort();
    model_srv.abort();
    node_srv.abort();
}

fn assert_compacted_history(bodies: &[Value], image: fn(u64) -> Option<String>) {
    for pair in bodies.windows(2) {
        assert_eq!(pair[0]["messages"][0], pair[1]["messages"][0]);
    }
    let images: Vec<_> = bodies.iter().map(image_count).collect();
    assert_eq!(images, [1, 2, 3, 1]);
    for (seq, body) in (1..=4).zip(bodies) {
        assert!(body.to_string().contains(&image(seq).unwrap()));
    }
    for pair in bodies[..3].windows(2) {
        assert!(
            pair[1]["messages"]
                .as_array()
                .unwrap()
                .starts_with(pair[0]["messages"].as_array().unwrap())
        );
    }
    let last_texts = message_texts(bodies.last().unwrap());
    assert!(
        last_texts
            .iter()
            .any(|t| t.contains("complete 4-step local workflow"))
    );
    assert!(
        last_texts
            .iter()
            .any(|t| t.starts_with("compacted_session_ledger("))
    );
    assert_eq!(image_count(bodies.last().unwrap()), 1);
}
