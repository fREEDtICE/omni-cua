use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_capture::{CapturedFrame, EncodedFrameImage};
use omni_cua_harness_tests::{FixedDeviceFactory, NoopDriver, StaticScanner, spawn_router};
use omni_cua_model::{
    CompactionMode, ContextConfig, ModelTransportError, OpenAiCompatibleTransport,
};
use omni_cua_protocol::{
    CoordSpace, DeployMode, FramePacket, ModelConfig, ModelProvider, RectNorm, SseEvent,
    StreamConfig,
};
use omni_cua_runtime::{
    ContextMode, LocalDeviceNode, PerfTracer, SessionBrain, SessionPhase, TaskRequest,
    build_router, parse_model_config_toml, serve_mcp_io,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

fn synthetic_frame(seq: u64, tag: u8) -> CapturedFrame {
    CapturedFrame {
        packet: FramePacket {
            frame_seq: seq,
            ts_ms: seq * 100,
            is_keyframe: seq == 1,
            width: 640,
            height: 400,
            changed_ratio: 0.5,
            dirty_rects: vec![RectNorm {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            }],
        },
        image: Some(EncodedFrameImage {
            mime_type: "image/jpeg",
            bytes: Arc::from(vec![0xFF, 0xD8, tag, 0xFF, 0xD9]),
        }),
        perf: None,
    }
}

fn sse_turn_events(content: &str, prompt_tokens: u64) -> Vec<Event> {
    vec![
        Event::default().data(
            json!({
                "choices": [{ "delta": { "content": content } }]
            })
            .to_string(),
        ),
        Event::default().data(
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "prompt_cache_hit_tokens": prompt_tokens / 2,
                    "completion_tokens": 24
                }
            })
            .to_string(),
        ),
        Event::default().data("[DONE]"),
    ]
}

fn count_images(body: &Value) -> usize {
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

fn all_message_texts(body: &Value) -> Vec<String> {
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

fn model_cfg(base_url: String) -> ModelConfig {
    ModelConfig {
        provider: ModelProvider::OpenaiCompatible,
        model: "qwen2.5vl:7b".to_string(),
        base_url,
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    }
}

async fn run_task_to_terminal(
    brain: &SessionBrain,
    goal: &str,
    context_mode: ContextMode,
    max_steps: u32,
) -> SseEvent {
    let (sse_tx, mut sse_rx) = mpsc::channel(32);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    brain
        .run_task(
            TaskRequest {
                goal: goal.to_string(),
                max_steps,
                timeout_ms: 10_000,
                dry_run: false,
                max_stagnant_steps: 3,
                stream_config: StreamConfig::default(),
                context_mode,
            },
            sse_tx,
            cancel_rx,
        )
        .await;
    let mut terminal = None;
    while let Some(ev) = sse_rx.recv().await {
        if ev.is_terminal() {
            terminal = Some(ev);
        }
    }
    terminal.expect("task must emit explicit terminal SSE event")
}

#[test]
fn compaction_config_validation_rejects_invalid_ratios_and_contradictory_image_bounds() {
    let valid = ContextConfig {
        context_window: Some(16_384),
        max_context_images: Some(6),
        compaction_mode: CompactionMode::Deterministic,
        compaction_trigger_ratio: Some(0.75),
        keep_recent_images: Some(2),
    };
    valid.validate().unwrap();
    assert_eq!(valid.effective_keep_images(), 2);
    assert!((valid.effective_trigger_ratio() - 0.75).abs() < f32::EPSILON);

    for bad in [
        ContextConfig {
            compaction_trigger_ratio: Some(0.0),
            ..ContextConfig::default()
        },
        ContextConfig {
            compaction_trigger_ratio: Some(-0.2),
            ..ContextConfig::default()
        },
        ContextConfig {
            compaction_trigger_ratio: Some(1.05),
            ..ContextConfig::default()
        },
        ContextConfig {
            compaction_trigger_ratio: Some(f32::NAN),
            ..ContextConfig::default()
        },
        ContextConfig {
            compaction_trigger_ratio: Some(f32::INFINITY),
            ..ContextConfig::default()
        },
        ContextConfig {
            keep_recent_images: Some(0),
            ..ContextConfig::default()
        },
        ContextConfig {
            max_context_images: Some(2),
            keep_recent_images: Some(4),
            ..ContextConfig::default()
        },
    ] {
        assert!(
            matches!(bad.validate(), Err(ModelTransportError::InvalidConfig(_))),
            "expected invalid compaction config to fail: {bad:?}"
        );
    }

    let ok_toml = "\
[model]
provider = \"deepseek\"
model = \"deepseek-flash\"
base_url = \"https://api.deepseek.com/v1\"
coord_space = \"normalized_1000\"
image_max_long_edge = 1280
stream = true
context_window = 32768
max_context_images = 6
compaction_mode = \"deterministic\"
compaction_trigger_ratio = 0.8
keep_recent_images = 2
";
    parse_model_config_toml(ok_toml).unwrap();

    let bad_toml = "\
[model]
provider = \"deepseek\"
model = \"deepseek-flash\"
base_url = \"https://api.deepseek.com/v1\"
coord_space = \"normalized_1000\"
image_max_long_edge = 1280
stream = true
max_context_images = 2
keep_recent_images = 3
";
    assert!(matches!(
        parse_model_config_toml(bad_toml),
        Err(ModelTransportError::InvalidConfig(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_memory_persists_across_continue_tasks_and_resets_cleanly_on_fresh() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_frame(1, 1));

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                let summary = format!("done-task-{}", step + 1);
                let payload = json!({ "done": true, "summary": summary }).to_string();
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in sse_turn_events(&payload, 1500 + (step as u64) * 300) {
                    let _ = tx.send(Ok(ev)).await;
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let (url, srv) = spawn_router(router).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(model_cfg(format!("{url}/v1"))).unwrap();
    let brain = SessionBrain::new(
        "sess_mem_persist",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );

    // Task 1 (default Continue): initializes SealedPrefix and persists outcome.
    assert!(matches!(
        run_task_to_terminal(&brain, "first task goal", ContextMode::Continue, 4).await,
        SseEvent::TaskCompleted { .. }
    ));
    let st1 = brain.status();
    assert_eq!(st1.phase, SessionPhase::Idle);
    assert_eq!(st1.completed_tasks, 1);
    assert!(st1.active_goal.is_none());

    // Task 2 (Continue): inherits Task 1 goal + outcome and keeps identical SealedPrefix.
    slot.publish_captured(synthetic_frame(2, 2));
    assert!(matches!(
        run_task_to_terminal(&brain, "second follow-up goal", ContextMode::Continue, 4).await,
        SseEvent::TaskCompleted { .. }
    ));
    assert_eq!(brain.status().completed_tasks, 2);

    // Task 3 (Fresh): wipes prior turns/images while preserving byte-identical SealedPrefix.
    slot.publish_captured(synthetic_frame(3, 3));
    assert!(matches!(
        run_task_to_terminal(&brain, "fresh isolated goal", ContextMode::Fresh, 4).await,
        SseEvent::TaskCompleted { .. }
    ));
    srv.abort();

    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 3);
    // SealedPrefix (system message) must remain byte-for-byte identical across all 3 tasks!
    assert_eq!(bodies[0]["messages"][0], bodies[1]["messages"][0]);
    assert_eq!(bodies[0]["messages"][0], bodies[2]["messages"][0]);

    let task2_texts = all_message_texts(&bodies[1]);
    assert!(task2_texts.iter().any(|t| t.contains("first task goal")));
    assert!(
        task2_texts
            .iter()
            .any(|t| t.contains("task_outcome(completed): done-task-1"))
    );
    assert!(
        task2_texts
            .iter()
            .any(|t| t.contains("second follow-up goal"))
    );
    assert_eq!(count_images(&bodies[1]), 2);

    let task3_texts = all_message_texts(&bodies[2]);
    assert!(!task3_texts.iter().any(|t| t.contains("first task goal")));
    assert!(
        !task3_texts
            .iter()
            .any(|t| t.contains("second follow-up goal"))
    );
    assert!(
        task3_texts
            .iter()
            .any(|t| t.contains("fresh isolated goal"))
    );
    assert_eq!(count_images(&bodies[2]), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_image_offload_preserves_intermediate_kv_cache_and_emits_compaction_trace() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_frame(1, 1));

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);
    let slot_srv = Arc::clone(&slot);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            let slot_srv = Arc::clone(&slot_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                let content = if step < 4 {
                    format!(
                        r#"{{"atoms":[{{"op":"text_input","text":"s{}"}}],"raw_macro":"type_s{}"}}"#,
                        step + 1,
                        step + 1
                    )
                } else {
                    r#"{"done":true,"summary":"five-frames-ok"}"#.to_string()
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    for ev in sse_turn_events(&content, 2000 + (step as u64) * 500) {
                        let _ = tx.send(Ok(ev)).await;
                    }
                    if step < 4 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let next_seq = (step + 2) as u64;
                        slot_srv.publish_captured(synthetic_frame(next_seq, next_seq as u8));
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let (url, srv) = spawn_router(router).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(model_cfg(format!("{url}/v1")))
        .unwrap()
        .with_context_config(ContextConfig {
            context_window: None,
            max_context_images: Some(4),
            compaction_mode: CompactionMode::Deterministic,
            compaction_trigger_ratio: None,
            keep_recent_images: Some(2),
        })
        .unwrap();

    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let trace_path = std::env::temp_dir().join(format!("omni_cua_wave7a_l1_{uniq}.jsonl"));
    let brain = SessionBrain::new(
        "sess_batch_l1",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    )
    .with_perf_tracer(PerfTracer::to_path(&trace_path).unwrap());

    assert!(matches!(
        run_task_to_terminal(&brain, "5-turn batch offload", ContextMode::Continue, 8).await,
        SseEvent::TaskCompleted { .. }
    ));
    srv.abort();

    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 5);
    // Turns 1..=4 stay strictly append-only (1, 2, 3, 4 images); Turn 5 batch-offloads 5 -> 2!
    let img_counts: Vec<usize> = bodies.iter().map(count_images).collect();
    assert_eq!(img_counts, vec![1, 2, 3, 4, 2]);
    let turn5_texts = all_message_texts(&bodies[4]);
    assert!(
        turn5_texts
            .iter()
            .any(|t| t.starts_with("frame_delta(compacted): seq=")),
        "offloaded frame_delta entries should be folded to compact markers"
    );

    let st = brain.status();
    assert_eq!(st.compaction_count, 1);
    let trace_raw = std::fs::read_to_string(&trace_path).unwrap();
    let _ = std::fs::remove_file(&trace_path);
    let compacted_span = trace_raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|s| s["span"] == "context_compacted")
        .expect("context_compacted trace span must be emitted");
    assert_eq!(compacted_span["level"], json!("l1_image_offload"));
    assert_eq!(compacted_span["dropped_images"], json!(3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_watermark_triggers_l2_ledger_compaction_and_hard_guard_rejects_tiny_window() {
    // Part A: L2 deterministic ledger folding when text history pushes prompt past watermark.
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_frame(1, 1));

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);
    let slot_srv = Arc::clone(&slot);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            let slot_srv = Arc::clone(&slot_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                let content = if step < 3 {
                    // Long macro tags + multi-op receipts push text history itself above watermark
                    // even after L1 offloads older screenshots, triggering L2 ledger folding.
                    let label = format!("step_{}_{}", step + 1, "m".repeat(1200));
                    format!(
                        r#"{{"atoms":[{{"op":"text_input","text":"ok"}}],"raw_macro":"{label}"}}"#,
                    )
                } else {
                    r#"{"done":true,"summary":"l2-compacted-ok"}"#.to_string()
                };
                // Report high prompt_tokens on turn 2 so turn 3 crosses 75% of 4096 (= 3072).
                let reported_tokens = if step == 2 { 3_400 } else { 2_200 };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    for ev in sse_turn_events(&content, reported_tokens) {
                        let _ = tx.send(Ok(ev)).await;
                    }
                    if step < 3 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let next_seq = (step + 2) as u64;
                        slot_srv.publish_captured(synthetic_frame(next_seq, next_seq as u8));
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let (url, srv) = spawn_router(router).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(model_cfg(format!("{url}/v1")))
        .unwrap()
        .with_context_config(ContextConfig {
            context_window: Some(4_096),
            max_context_images: None,
            compaction_mode: CompactionMode::Deterministic,
            compaction_trigger_ratio: Some(0.75),
            keep_recent_images: Some(1),
        })
        .unwrap();
    let brain = SessionBrain::new(
        "sess_l2_ledger",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    assert!(matches!(
        run_task_to_terminal(
            &brain,
            "pinned active goal survives compaction",
            ContextMode::Continue,
            6,
        )
        .await,
        SseEvent::TaskCompleted { .. }
    ));
    srv.abort();

    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 4);
    let last_texts = all_message_texts(bodies.last().unwrap());
    assert!(
        last_texts
            .iter()
            .any(|t| t.contains("pinned active goal survives compaction")),
        "active goal must remain pinned after L2 ledger compaction"
    );
    assert!(
        last_texts
            .iter()
            .any(|t| t.starts_with("compacted_session_ledger(")),
        "expected deterministic L2 ledger entry when crossing watermark, got: {last_texts:?}"
    );
    assert_eq!(count_images(bodies.last().unwrap()), 1);
    assert!(brain.status().compaction_count >= 1);

    // Part B: Hard guard fails cleanly with zero upstream model requests when window is too tiny.
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_srv = Arc::clone(&calls);
    let tiny_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let calls_srv = Arc::clone(&calls_srv);
            async move {
                calls_srv.fetch_add(1, Ordering::SeqCst);
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            }
        }),
    );
    let (tiny_url, tiny_srv) = spawn_router(tiny_router).await.unwrap();
    let (tiny_node, tiny_slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    tiny_slot.publish_captured(synthetic_frame(1, 1));
    let tiny_transport = OpenAiCompatibleTransport::new(model_cfg(format!("{tiny_url}/v1")))
        .unwrap()
        .with_context_config(ContextConfig {
            context_window: Some(512),
            max_context_images: None,
            compaction_mode: CompactionMode::Deterministic,
            compaction_trigger_ratio: Some(0.8),
            keep_recent_images: Some(1),
        })
        .unwrap();
    let tiny_brain = SessionBrain::new(
        "sess_tiny_guard",
        DeployMode::Local,
        Arc::new(tiny_node),
        Arc::new(tiny_transport),
    );
    let term =
        run_task_to_terminal(&tiny_brain, "impossible window", ContextMode::Continue, 4).await;
    tiny_srv.abort();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "hard guard must fail before calling upstream model"
    );
    match term {
        SseEvent::TaskFailed { reason, .. } => {
            assert!(
                reason.contains("context_window") && reason.contains("too small"),
                "unexpected failure reason: {reason}"
            );
        }
        other => panic!("expected TaskFailed from hard guard, got: {other:?}"),
    }
}

async fn mcp_call(
    req: Value,
    w: &mut tokio::io::DuplexStream,
    r: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
) -> Value {
    let mut raw = serde_json::to_string(&req).unwrap();
    raw.push('\n');
    w.write_all(raw.as_bytes()).await.unwrap();
    w.flush().await.unwrap();
    serde_json::from_str(&r.next_line().await.unwrap().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_status_endpoint_and_mcp_scan_report_live_running_idle_and_closed_phases() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    slot.publish_captured(synthetic_frame(1, 1));

    let entered_model = Arc::new(Notify::new());
    let release_model = Arc::new(Notify::new());
    let entered_srv = Arc::clone(&entered_model);
    let release_srv = Arc::clone(&release_model);
    let model_router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let entered_srv = Arc::clone(&entered_srv);
            let release_srv = Arc::clone(&release_srv);
            async move {
                entered_srv.notify_one();
                release_srv.notified().await;
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in sse_turn_events(r#"{"done":true,"summary":"status-ok"}"#, 1400) {
                    let _ = tx.send(Ok(ev)).await;
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, model_srv) = spawn_router(model_router).await.unwrap();

    let factory = Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
    });
    let (api_url, api_srv) = spawn_router(build_router(Arc::clone(&factory) as Arc<_>))
        .await
        .unwrap();
    let client = reqwest::Client::new();

    let created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "openai_compatible",
                "model": "qwen2.5vl:7b",
                "base_url": format!("{model_url}/v1"),
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true,
                "context_window": 16384,
                "compaction_mode": "deterministic",
                "compaction_trigger_ratio": 0.8,
                "keep_recent_images": 2
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_string();

    // 1. Idle before task starts.
    let idle_status: Value = client
        .get(format!("{api_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(idle_status["phase"], json!("idle"));
    assert_eq!(idle_status["completed_tasks"], json!(0));

    // 2. While task is actively running in model turn, status reports `running` + `active_goal`
    //    and zero base64 image payloads.
    let task_client = client.clone();
    let task_url = format!("{api_url}/v1/sessions/{sid}/tasks");
    let task_handle = tokio::spawn(async move {
        task_client
            .post(task_url)
            .json(&json!({ "goal": "inspect status while running" }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    entered_model.notified().await;

    let running_raw = client
        .get(format!("{api_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !running_raw.contains("data:image/"),
        "status snapshot must never embed image payloads"
    );
    let running_status: Value = serde_json::from_str(&running_raw).unwrap();
    assert_eq!(running_status["phase"], json!("running"));
    assert_eq!(
        running_status["active_goal"],
        json!("inspect status while running")
    );

    release_model.notify_one();
    let sse_body = task_handle.await.unwrap();
    assert!(sse_body.contains("task_completed"));

    // 3. After completion, returns to idle with completed_tasks == 1 and compact recent_ledger.
    let done_status: Value = client
        .get(format!("{api_url}/v1/sessions/{sid}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(done_status["phase"], json!("idle"));
    assert_eq!(done_status["completed_tasks"], json!(1));
    assert!(done_status["active_goal"].is_null());
    assert!(
        done_status["recent_ledger"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.as_str().is_some_and(|s| s.contains("status-ok")))
    );

    // 4. Unknown session status returns 404.
    let missing = client
        .get(format!("{api_url}/v1/sessions/sess_missing/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    api_srv.abort();
    model_srv.abort();

    // 5. MCP scan_device embeds `session_status` while preserving the 6-tool surface.
    let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_out) = tokio::io::duplex(64 * 1024);
    let mcp_task = tokio::spawn(async move {
        serve_mcp_io(factory, server_in, server_out).await.unwrap();
    });
    let mut lines = BufReader::new(client_out).lines();
    let created_mcp = mcp_call(
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "create_session",
                "arguments": {
                    "endpoint": { "kind": "local_desktop" },
                    "model": {
                        "provider": "openai_compatible", "model": "qwen2.5vl:7b",
                        "base_url": "http://127.0.0.1:11434/v1", "coord_space": "pixel_resized",
                        "image_max_long_edge": 1280, "stream": true,
                        "context_window": 16384, "compaction_mode": "deterministic"
                    }
                }
            }
        }),
        &mut client_in,
        &mut lines,
    )
    .await;
    let mcp_sid = created_mcp["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap();
    let scanned_mcp = mcp_call(
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "scan_device", "arguments": { "session_id": mcp_sid } }
        }),
        &mut client_in,
        &mut lines,
    )
    .await;
    assert_eq!(
        scanned_mcp["result"]["structuredContent"]["session_status"]["phase"],
        json!("idle")
    );
    drop(client_in);
    mcp_task.await.unwrap();
}
