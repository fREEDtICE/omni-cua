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

async fn create_remote_session(
    client: &reqwest::Client,
    serve_url: &str,
    node_url: &str,
    model_url: &str,
) -> String {
    let created: Value = client
        .post(format!("{serve_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "openai_compatible",
                "model": "qwen2.5vl:7b",
                "base_url": format!("{model_url}/v1"),
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    created["session_id"].as_str().unwrap().to_string()
}

fn spawn_task_sse(
    client: &reqwest::Client,
    serve_url: &str,
    sid: &str,
    goal: &str,
) -> tokio::task::JoinHandle<String> {
    let client_bg = client.clone();
    let task_url = format!("{serve_url}/v1/sessions/{sid}/tasks");
    let goal = goal.to_string();
    tokio::spawn(async move {
        client_bg
            .post(task_url)
            .json(&json!({
                "goal": goal,
                "max_steps": 8,
                "timeout_ms": 15000,
                "context_mode": "continue"
            }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    })
}

/// User-facing black-box E2E-21 (`Wave 7B`, real `omni-cua serve` binary):
/// Mid-task urgent steering over HTTP:
/// 1) `POST /v1/sessions/{id}/steer` (`steer_amend`) aborts Turn 1 mid-stream, fires remote
///    `emergency_stop`, preserves prior history & `SealedPrefix`, and redacts secrets in `/status`;
/// 2) `POST /v1/sessions/{id}/steer` (`preempt_reset`) aborts Turn 2 mid-stream, wipes old
///    history while keeping `SealedPrefix`, reuses the stationary frame, and finishes with
///    `task_completed` + structured `steer_applied` trace spans.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_e2e_mid_task_steer_amend_and_preempt_reset() {
    let dev = MockRemoteDevice::with_block_atoms(false);
    let (node_url, node_srv) = spawn_http_router(build_external_device_router(dev.clone())).await;

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turn = Arc::new(AtomicUsize::new(0));
    let turn1_entered = Arc::new(Notify::new());
    let turn2_entered = Arc::new(Notify::new());

    let seen_srv = Arc::clone(&seen);
    let turn_srv = Arc::clone(&turn);
    let t1_srv = Arc::clone(&turn1_entered);
    let t2_srv = Arc::clone(&turn2_entered);

    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            let t1_srv = Arc::clone(&t1_srv);
            let t2_srv = Arc::clone(&t2_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                if step == 1 {
                    t1_srv.notify_waiters();
                    tokio::spawn(async move {
                        let _keep = tx;
                        tokio::time::sleep(Duration::from_secs(15)).await;
                    });
                } else if step == 2 {
                    t2_srv.notify_waiters();
                    tokio::spawn(async move {
                        let _keep = tx;
                        tokio::time::sleep(Duration::from_secs(15)).await;
                    });
                } else {
                    for ev in openai_sse_events(
                        r#"{"done":true,"summary":"preempted goal completed"}"#,
                        1200,
                    ) {
                        let _ = tx.send(Ok(ev)).await;
                    }
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, model_srv) = spawn_http_router(model_router).await;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let trace_path = std::env::temp_dir().join(format!("omni_cua_steer_e2e_{nonce}.jsonl"));
    let (serve_url, _serve_guard) = spawn_omni_cua_serve(Some(&trace_path));
    let client = reqwest::Client::new();

    let sid = create_remote_session(&client, &serve_url, &node_url, &model_url).await;
    let sse_handle = spawn_task_sse(&client, &serve_url, &sid, "Initial flight search");

    // Wait for Turn 1 to enter model stream, then issue SteerAmend with synthetic secret.
    tokio::time::timeout(Duration::from_secs(5), turn1_entered.notified())
        .await
        .expect("Turn 1 should reach mock model");
    let synthetic_secret = format!("{}steerBlackboxSecret77777777", "sk-proj-");
    let amend_resp: Value = client
        .post(format!("{serve_url}/v1/sessions/{sid}/steer"))
        .json(&json!({
            "instruction": format!("Only direct flights token={synthetic_secret}"),
            "mode": "steer_amend"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(amend_resp["accepted"], true);
    assert_eq!(amend_resp["mode"], "steer_amend");

    // Wait for Turn 2 to enter model stream, inspect live redacted /status, then PreemptReset.
    tokio::time::timeout(Duration::from_secs(5), turn2_entered.notified())
        .await
        .expect("Turn 2 should start after SteerAmend");
    assert_eq!(dev.stop_calls.load(Ordering::SeqCst), 1);
    let live_status: Value = client
        .get(format!("{serve_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_status["phase"], "running");
    assert!(
        !live_status.to_string().contains(&synthetic_secret),
        "/status must redact secrets inside steer instruction"
    );

    let preempt_resp: Value = client
        .post(format!("{serve_url}/v1/sessions/{sid}/steer"))
        .json(&json!({
            "instruction": "Urgent switch: open Calendar instead",
            "mode": "preempt_reset"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preempt_resp["accepted"], true);
    assert_eq!(preempt_resp["mode"], "preempt_reset");

    let sse_text = sse_handle.await.unwrap();
    assert_terminal(&sse_text, "task_completed");
    assert!(
        sse_text.contains("event: task_completed"),
        "expected explicit task_completed SSE terminal event, got:\n{sse_text}"
    );
    assert!(
        dev.stop_calls.load(Ordering::SeqCst) >= 2,
        "urgent steers must trigger remote emergency_stop"
    );

    // Inspect all 3 prompts captured by mock model server.
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert_eq!(
        bodies[0]["messages"][0]["content"], bodies[1]["messages"][0]["content"],
        "SealedPrefix must stay identical on steer_amend"
    );
    assert_eq!(
        bodies[0]["messages"][0]["content"], bodies[2]["messages"][0]["content"],
        "SealedPrefix must stay identical on preempt_reset"
    );
    let t2_texts = message_texts(&bodies[1]);
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("goal: Initial flight search"))
    );
    assert!(t2_texts.iter().any(|t| t.contains("user_steer:")));

    let t3_texts = message_texts(&bodies[2]);
    assert!(
        t3_texts
            .iter()
            .any(|t| t.contains("goal: Urgent switch: open Calendar instead"))
    );
    assert!(
        !t3_texts
            .iter()
            .any(|t| t.contains("goal: Initial flight search")),
        "preempt_reset must wipe stale goal history"
    );
    assert_eq!(
        image_count(&bodies[2]),
        1,
        "preempt_reset must re-attach stationary frame immediately"
    );

    // Verify OMNI_CUA_TRACE_FILE logged both steer_applied spans cleanly without secrets.
    let trace_raw = std::fs::read_to_string(&trace_path).unwrap_or_default();
    let _ = std::fs::remove_file(&trace_path);
    assert!(trace_raw.contains("\"span\":\"steer_applied\""));
    assert!(trace_raw.contains("\"mode\":\"steer_amend\""));
    assert!(trace_raw.contains("\"mode\":\"preempt_reset\""));
    assert!(!trace_raw.contains(&synthetic_secret));

    model_srv.abort();
    node_srv.abort();
}

/// User-facing black-box E2E-22 (`Wave 7B`, real `omni-cua serve` binary):
/// Non-disruptive `add_subgoal` + `enqueue` over HTTP during an active remote atom batch:
/// - Verifies active atom batch is NOT interrupted (0 `/stop` calls during active execution);
/// - Verifies `GET /v1/sessions/{id}/status` tracks `pending_queue_len == 1`;
/// - Verifies Turn 2 confirms -> Turn 3 handles `user_subgoal` -> Turn 4 relays into
///   `enqueue`d Task B in `continue` mode -> final `/status` shows `completed_tasks == 2` and
///   `pending_queue_len == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_e2e_non_disruptive_add_subgoal_and_enqueue_relay() {
    let dev = MockRemoteDevice::with_block_atoms(true);
    let (node_url, node_srv) = spawn_http_router(build_external_device_router(dev.clone())).await;

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turn = Arc::new(AtomicUsize::new(0));
    let seen_srv = Arc::clone(&seen);
    let turn_srv = Arc::clone(&turn);

    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let content = match step {
                    // Turn 1: executes an atom batch (blocked by mock device) then Done.
                    1 => {
                        r#"{"op":"pointer_move","x":300,"y":200}
{"done":true,"summary":"task A primary done"}"#
                    }
                    2 => r#"{"done":true,"summary":"task A primary done"}"#,
                    // Turn 3 completes the AddSubgoal after primary observation.
                    3 => r#"{"done":true,"summary":"subgoal also done"}"#,
                    // Turn 4 completes the Enqueued Task B.
                    _ => r#"{"done":true,"summary":"task B queued done"}"#,
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in openai_sse_events(content, 1100) {
                    let _ = tx.send(Ok(ev)).await;
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, model_srv) = spawn_http_router(model_router).await;
    let (serve_url, _serve_guard) = spawn_omni_cua_serve(None);
    let client = reqwest::Client::new();

    let sid = create_remote_session(&client, &serve_url, &node_url, &model_url).await;
    let sse_handle = spawn_task_sse(&client, &serve_url, &sid, "Task A: fill report");

    // Wait until Turn 1's atom batch is actively executing on the remote device.
    tokio::time::timeout(Duration::from_secs(5), dev.atom_started.notified())
        .await
        .expect("Turn 1 should reach remote atom execution");

    // Send BOTH non-disruptive commands while Turn 1's atom batch is in flight.
    let sub_resp: Value = client
        .post(format!("{serve_url}/v1/sessions/{sid}/steer"))
        .json(&json!({
            "instruction": "Also check export toggle",
            "mode": "add_subgoal"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sub_resp["accepted"], true);
    assert_eq!(sub_resp["pending_queue_len"], 0);

    let enq_resp: Value = client
        .post(format!("{serve_url}/v1/sessions/{sid}/steer"))
        .json(&json!({
            "instruction": "Task B: archive folder",
            "mode": "enqueue"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(enq_resp["accepted"], true);
    assert_eq!(enq_resp["pending_queue_len"], 1);

    // Wait 80ms and confirm ZERO /stop calls interrupted the active remote atom batch!
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        dev.stop_calls.load(Ordering::SeqCst),
        0,
        "add_subgoal and enqueue must NEVER call emergency_stop during active atom batch"
    );

    let live_status: Value = client
        .get(format!("{serve_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_status["phase"], "running");
    assert_eq!(live_status["pending_queue_len"], 1);

    // Release remote atom batch so Turn 2 (confirmation) -> Turn 3 (subgoal) -> Turn 4 (enqueued Task B) run.
    dev.atom_release.notify_waiters();

    let sse_text = sse_handle.await.unwrap();
    assert_terminal(&sse_text, "task_completed");
    assert!(
        sse_text.contains("event: task_completed"),
        "expected task_completed after subgoal + enqueue relay, got:\n{sse_text}"
    );

    let final_status: Value = client
        .get(format!("{serve_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(final_status["phase"], "idle");
    assert_eq!(final_status["completed_tasks"], 2);
    assert_eq!(final_status["pending_queue_len"], 0);

    let bodies = seen.lock().unwrap();
    assert_eq!(
        bodies.len(),
        4,
        "primary action, confirmation, subgoal, queued"
    );
    assert!(bodies[1].to_string().contains("post_action_observation"));
    let t2_texts = message_texts(&bodies[2]);
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("subtask_completed: task A primary done"))
    );
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("user_subgoal: Also check export toggle"))
    );
    let t3_texts = message_texts(&bodies[3]);
    assert!(
        t3_texts
            .iter()
            .any(|t| t.contains("goal: Task A: fill report"))
    );
    assert!(
        t3_texts
            .iter()
            .any(|t| t.contains("goal: Task B: archive folder"))
    );

    model_srv.abort();
    node_srv.abort();
}
