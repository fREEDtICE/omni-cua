use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::{ChildKillGuard, require_binary};

#[derive(Clone)]
struct MockSteerDevice {
    frame_tx: Arc<watch::Sender<u64>>,
    stop_calls: Arc<AtomicUsize>,
    block_atoms: Arc<AtomicBool>,
    atom_started: Arc<Notify>,
    atom_release: Arc<Notify>,
    executed_ops: Arc<Mutex<Vec<String>>>,
}

impl MockSteerDevice {
    fn new(block_atoms: bool) -> Self {
        let (tx, _rx) = watch::channel(1_u64);
        Self {
            frame_tx: Arc::new(tx),
            stop_calls: Arc::new(AtomicUsize::new(0)),
            block_atoms: Arc::new(AtomicBool::new(block_atoms)),
            atom_started: Arc::new(Notify::new()),
            atom_release: Arc::new(Notify::new()),
            executed_ops: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

fn build_mock_device_router(dev: MockSteerDevice) -> Router {
    let dev_stop = dev.clone();
    let dev_atoms = dev.clone();
    let dev_frames = dev.clone();
    Router::new()
        .route(
            "/node/v1/sessions",
            post(|| async {
                (
                    StatusCode::CREATED,
                    Json(json!({ "node_session_id": "node_steer_0001" })),
                )
            }),
        )
        .route(
            "/node/v1/sessions/{id}",
            delete(|Path(id): Path<String>| async move {
                Json(json!({ "deleted": true, "node_session_id": id }))
            }),
        )
        .route(
            "/node/v1/sessions/{id}/scan",
            post(|| async {
                Json(json!({
                    "profile": {
                        "os": "macos",
                        "display": {
                            "id": "display_0",
                            "is_primary": true,
                            "origin": [0, 0],
                            "logical_size": [640, 400],
                            "physical_size": [640, 400],
                            "scale_factor": 1.0,
                            "rotation": 0
                        },
                        "installed_apps": []
                    }
                }))
            }),
        )
        .route(
            "/node/v1/sessions/{id}/displays",
            get(|| async {
                Json(json!({
                    "displays": [{
                        "id": "display_0",
                        "is_primary": true,
                        "origin": [0, 0],
                        "logical_size": [640, 400],
                        "physical_size": [640, 400],
                        "scale_factor": 1.0,
                        "rotation": 0
                    }]
                }))
            }),
        )
        .route(
            "/node/v1/sessions/{id}/stop",
            post(move || {
                let dev = dev_stop.clone();
                async move {
                    dev.stop_calls.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "stopped": true }))
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/atoms",
            post(move |Json(body): Json<Value>| {
                let dev = dev_atoms.clone();
                async move {
                    let atoms = body["atoms"].as_array().cloned().unwrap_or_default();
                    if dev.block_atoms.swap(false, Ordering::SeqCst) {
                        dev.atom_started.notify_waiters();
                        dev.atom_release.notified().await;
                    }
                    let mut receipts = Vec::with_capacity(atoms.len());
                    let mut ops = dev.executed_ops.lock().unwrap();
                    for (idx, atom) in atoms.iter().enumerate() {
                        let op = atom["op"].as_str().unwrap_or("unknown").to_string();
                        ops.push(op.clone());
                        receipts.push(json!({
                            "index": idx,
                            "op": op,
                            "ok": true,
                            "elapsed_ms": 1
                        }));
                    }
                    Json(json!({ "receipts": receipts }))
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/frames",
            post(move || {
                let dev = dev_frames.clone();
                async move {
                    let mut rx = dev.frame_tx.subscribe();
                    let (tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                    tokio::spawn(async move {
                        let mut last_sent = 0_u64;
                        loop {
                            let seq = *rx.borrow_and_update();
                            if seq > last_sent {
                                last_sent = seq;
                                let env = json!({
                                    "packet": {
                                        "frame_seq": seq,
                                        "ts_ms": seq * 100,
                                        "is_keyframe": seq == 1,
                                        "width": 640,
                                        "height": 400,
                                        "changed_ratio": 0.5,
                                        "dirty_rects": [{ "x": 0.0, "y": 0.0, "width": 1.0, "height": 1.0 }]
                                    },
                                    "image_mime": "image/jpeg",
                                    "image_base64": "/9j/2w=="
                                });
                                if tx
                                    .send(Ok(Event::default().event("frame").data(env.to_string())))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            if rx.changed().await.is_err() {
                                break;
                            }
                        }
                    });
                    Sse::new(ReceiverStream::new(sse_rx)).keep_alive(KeepAlive::default())
                }
            }),
        )
}

async fn spawn_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

fn spawn_omni_cua_serve(perf_trace: Option<&std::path::Path>) -> (String, ChildKillGuard) {
    let bin = require_binary("omni-cua");
    let mut cmd = Command::new(&bin);
    cmd.args(["serve", "--bind", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = perf_trace {
        cmd.env("OMNI_CUA_TRACE_FILE", path);
    }
    let mut child = cmd.spawn().expect("spawn omni-cua serve");
    let stdout = child.stdout.take().expect("capture stdout");
    let guard = ChildKillGuard(child);
    let mut banner = String::new();
    BufReader::new(stdout)
        .read_line(&mut banner)
        .expect("read omni-cua banner");
    let url = banner
        .trim()
        .strip_prefix("omni-cua listening on ")
        .unwrap_or_else(|| panic!("unexpected omni-cua banner: {banner}"))
        .to_string();
    (url, guard)
}

fn openai_sse_events(content: &str, prompt_tokens: u64) -> Vec<Event> {
    vec![
        Event::default()
            .data(json!({ "choices": [{ "delta": { "content": content } }] }).to_string()),
        Event::default().data(
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "prompt_cache_hit_tokens": prompt_tokens / 2,
                    "completion_tokens": 20
                }
            })
            .to_string(),
        ),
        Event::default().data("[DONE]"),
    ]
}

fn message_texts(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .map(|msgs| {
            msgs.iter()
                .filter_map(|m| match &m["content"] {
                    Value::String(s) => Some(s.clone()),
                    Value::Array(parts) => parts
                        .iter()
                        .find_map(|p| p["text"].as_str().map(str::to_string)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn image_count(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .map(|msgs| {
            msgs.iter()
                .filter(|m| {
                    m["content"].as_array().is_some_and(|parts| {
                        parts
                            .iter()
                            .any(|p| p["type"].as_str() == Some("image_url"))
                    })
                })
                .count()
        })
        .unwrap_or(0)
}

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

/// User-facing black-box E2E #1 (`Wave 7B`, real `omni-cua serve` binary):
/// Mid-task urgent steering over HTTP:
/// 1) `POST /v1/sessions/{id}/steer` (`steer_amend`) aborts Turn 1 mid-stream, fires remote
///    `emergency_stop`, preserves prior history & `SealedPrefix`, and redacts secrets in `/status`;
/// 2) `POST /v1/sessions/{id}/steer` (`preempt_reset`) aborts Turn 2 mid-stream, wipes old
///    history while keeping `SealedPrefix`, reuses the stationary frame, and finishes with
///    `task_completed` + structured `steer_applied` trace spans.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_e2e_mid_task_steer_amend_and_preempt_reset() {
    let dev = MockSteerDevice::new(false);
    let (node_url, node_srv) = spawn_router(build_mock_device_router(dev.clone())).await;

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
    let (model_url, model_srv) = spawn_router(model_router).await;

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

/// User-facing black-box E2E #2 (`Wave 7B`, real `omni-cua serve` binary):
/// Non-disruptive `add_subgoal` + `enqueue` over HTTP during an active remote atom batch:
/// - Verifies active atom batch is NOT interrupted (0 `/stop` calls during active execution);
/// - Verifies `GET /v1/sessions/{id}/status` tracks `pending_queue_len == 1`;
/// - Verifies Turn 1 completes -> Turn 2 handles `user_subgoal` -> Turn 3 relays into
///   `enqueue`d Task B in `continue` mode -> final `/status` shows `completed_tasks == 2` and
///   `pending_queue_len == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_e2e_non_disruptive_add_subgoal_and_enqueue_relay() {
    let dev = MockSteerDevice::new(true);
    let (node_url, node_srv) = spawn_router(build_mock_device_router(dev.clone())).await;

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
                    // Turn 2: completes the AddSubgoal added during Turn 1.
                    2 => r#"{"done":true,"summary":"subgoal also done"}"#,
                    // Turn 3: completes the Enqueued Task B.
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
    let (model_url, model_srv) = spawn_router(model_router).await;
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

    // Release remote atom batch so Turn 1 -> Turn 2 (subgoal) -> Turn 3 (enqueued Task B) run.
    dev.atom_release.notify_waiters();

    let sse_text = sse_handle.await.unwrap();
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
        3,
        "expected 3 turns: primary, subgoal, queued"
    );
    let t2_texts = message_texts(&bodies[1]);
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("user_subgoal: Also check export toggle"))
    );
    let t3_texts = message_texts(&bodies[2]);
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
