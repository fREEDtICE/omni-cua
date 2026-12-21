use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::{ChildKillGuard, require_binary};

#[derive(Clone)]
struct MockRemoteDevice {
    frame_tx: Arc<watch::Sender<u64>>,
    next_seq: Arc<AtomicU64>,
    executed_ops: Arc<Mutex<Vec<String>>>,
}

impl MockRemoteDevice {
    fn new() -> Self {
        let (tx, _rx) = watch::channel(1_u64);
        Self {
            frame_tx: Arc::new(tx),
            next_seq: Arc::new(AtomicU64::new(1)),
            executed_ops: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn publish_next_frame(&self) -> u64 {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.frame_tx.send(seq);
        seq
    }
}

fn build_external_device_router(dev: MockRemoteDevice) -> Router {
    let dev_atoms = dev.clone();
    let dev_frames = dev.clone();
    Router::new()
        .route(
            "/node/v1/sessions",
            post(|| async {
                (
                    StatusCode::CREATED,
                    Json(json!({ "node_session_id": "node_bb_0001" })),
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
            post(|| async { Json(json!({ "stopped": true })) }),
        )
        .route(
            "/node/v1/sessions/{id}/atoms",
            post(move |Json(body): Json<Value>| {
                let dev = dev_atoms.clone();
                async move {
                    let atoms = body["atoms"].as_array().cloned().unwrap_or_default();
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

async fn spawn_http_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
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

/// User-facing black-box E2E #1 (real `omni-cua serve` binary):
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
    let t1_handle = tokio::spawn(async move {
        t1_client
            .post(t1_url)
            .json(&json!({ "goal": t1_goal }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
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
    let t2_sse = client
        .post(format!("{api_url}/v1/sessions/{sid}/tasks"))
        .json(&json!({ "goal": "send todo item alpha to notes" }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(t2_sse.contains("task_completed"));

    // 4. Task 3 (explicit `fresh`): resets history while keeping identical SealedPrefix.
    dev.publish_next_frame();
    let t3_sse = client
        .post(format!("{api_url}/v1/sessions/{sid}/tasks"))
        .json(&json!({ "goal": "unrelated weather lookup", "context_mode": "fresh" }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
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
    let t2_texts = message_texts(&bodies[1]);
    assert!(t2_texts.iter().any(|t| t.contains("task-1-finished")));
    assert!(t2_texts.iter().any(|t| t.contains("send todo item alpha")));
    assert_eq!(image_count(&bodies[1]), 2);
    let t3_texts = message_texts(&bodies[2]);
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

/// User-facing black-box E2E #2 (real `omni-cua serve` binary):
/// Local bounded-context model (Ollama-style) automatically compacts via L1+L2 deterministic
/// epoch ledger and records `context_compacted` in `OMNI_CUA_PERF_TRACE`, while a misconfigured
/// tiny `context_window` fails cleanly before issuing any upstream model call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blackbox_e2e_bounded_context_compaction_and_hard_guard() {
    let dev = MockRemoteDevice::new();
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
                let prompt_tokens = if step == 2 { 3_400 } else { 2_200 };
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
    assert_eq!(tiny_calls.load(Ordering::SeqCst), 0);

    tiny_model_srv.abort();
    model_srv.abort();
    node_srv.abort();
}
