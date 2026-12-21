use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_capture::{CapturedFrame, EncodedFrameImage};
use omni_cua_harness_tests::{FixedDeviceFactory, NoopDriver, StaticScanner, spawn_router};
use omni_cua_model::{
    CompactionMode, ContextConfig, DEFAULT_REQUEST_TIMEOUT_SECS, MAX_REQUEST_TIMEOUT_SECS,
    ModelEvent, ModelMessage, ModelTransport, ModelTransportError, ModelTurnRequest,
    OpenAiCompatibleTransport,
};
use omni_cua_protocol::{
    CoordSpace, DeployMode, FramePacket, ModelConfig, ModelProvider, RectNorm, SseEvent,
    StreamConfig,
};
use omni_cua_runtime::{
    LocalDeviceNode, PerfTracer, SessionBrain, TaskRequest, build_router, parse_model_config_toml,
    serve_mcp_io,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

fn sample_model_config(provider: ModelProvider, base_url: String) -> ModelConfig {
    ModelConfig {
        provider,
        model: "test-vl".to_string(),
        base_url,
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    }
}

fn synthetic_captured_frame(seq: u64, tag: u8) -> CapturedFrame {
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

fn count_image_parts(body: &Value) -> usize {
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

fn count_frame_delta_messages(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .map(|msgs| {
            msgs.iter()
                .filter(|m| match &m["content"] {
                    Value::String(s) => s.starts_with("frame_delta:"),
                    Value::Array(parts) => parts.iter().any(|p| {
                        p["text"]
                            .as_str()
                            .is_some_and(|t| t.starts_with("frame_delta:"))
                    }),
                    _ => false,
                })
                .count()
        })
        .unwrap_or(0)
}

#[test]
fn timeout_and_context_defaults_and_validation_work_across_all_providers() {
    for provider in [
        ModelProvider::Deepseek,
        ModelProvider::Qwen,
        ModelProvider::OpenaiCompatible,
    ] {
        let cfg = sample_model_config(provider, "http://127.0.0.1:11434/v1".to_string());
        let default_t = OpenAiCompatibleTransport::new(cfg.clone()).unwrap();
        assert_eq!(
            default_t.request_timeout(),
            Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS)
        );
        assert_eq!(default_t.context_config(), ContextConfig::default());

        let custom_t = OpenAiCompatibleTransport::new(cfg.clone())
            .unwrap()
            .with_request_timeout(Duration::from_secs(180))
            .unwrap()
            .with_context_config(ContextConfig {
                context_window: Some(32_768),
                max_context_images: Some(4),
                ..ContextConfig::default()
            })
            .unwrap();
        assert_eq!(custom_t.request_timeout(), Duration::from_secs(180));
        assert_eq!(
            custom_t.context_config(),
            ContextConfig {
                context_window: Some(32_768),
                max_context_images: Some(4),
                ..ContextConfig::default()
            }
        );

        assert!(matches!(
            OpenAiCompatibleTransport::new(cfg.clone())
                .unwrap()
                .with_request_timeout(Duration::ZERO),
            Err(ModelTransportError::InvalidConfig(_))
        ));
        assert!(matches!(
            OpenAiCompatibleTransport::new(cfg.clone())
                .unwrap()
                .with_request_timeout(Duration::from_secs(MAX_REQUEST_TIMEOUT_SECS + 1)),
            Err(ModelTransportError::InvalidConfig(_))
        ));
        assert!(matches!(
            OpenAiCompatibleTransport::new(cfg.clone())
                .unwrap()
                .with_context_config(ContextConfig {
                    context_window: Some(0),
                    max_context_images: None,
                    ..ContextConfig::default()
                }),
            Err(ModelTransportError::InvalidConfig(_))
        ));
        assert!(matches!(
            OpenAiCompatibleTransport::new(cfg)
                .unwrap()
                .with_context_config(ContextConfig {
                    context_window: None,
                    max_context_images: Some(0),
                    ..ContextConfig::default()
                }),
            Err(ModelTransportError::InvalidConfig(_))
        ));
    }

    // TOML config accepts optional timeout/context fields for all providers and rejects invalid 0s.
    let valid_toml = "\
[model]
provider = \"openai_compatible\"
model = \"qwen2.5vl:7b\"
base_url = \"http://127.0.0.1:11434/v1\"
coord_space = \"pixel_resized\"
image_max_long_edge = 1280
stream = true
request_timeout_secs = 180
context_window = 32768
max_context_images = 3
";
    let parsed = parse_model_config_toml(valid_toml).unwrap();
    assert_eq!(parsed.provider, ModelProvider::OpenaiCompatible);
    assert_eq!(parsed.model, "qwen2.5vl:7b");

    for bad_line in [
        "request_timeout_secs = 0",
        "request_timeout_secs = 86401",
        "context_window = 0",
        "max_context_images = 0",
    ] {
        let bad_toml = format!(
            "[model]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\nbase_url = \"https://api.deepseek.com/v1\"\ncoord_space = \"normalized_1000\"\nimage_max_long_edge = 1280\nstream = true\n{bad_line}\n"
        );
        assert!(
            matches!(
                parse_model_config_toml(&bad_toml),
                Err(ModelTransportError::InvalidConfig(_))
            ),
            "expected invalid TOML rejection for '{bad_line}'"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_request_timeout_enforces_short_abort_and_allows_slow_completion() {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(220)).await;
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
            let _ = tx
                .send(Ok(Event::default().data(
                    json!({
                        "choices": [{ "delta": { "content": "{\"done\":true,\"summary\":\"slow-ok\"}" } }]
                    })
                    .to_string(),
                )))
                .await;
            let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    let (url, srv) = spawn_router(router).await.unwrap();
    let base_cfg = sample_model_config(ModelProvider::OpenaiCompatible, format!("{url}/v1"));
    let req = ModelTurnRequest {
        static_prefix_json: "{}".to_string(),
        messages: vec![ModelMessage {
            role: "user".to_string(),
            content: "ping".to_string(),
            image: None,
        }],
        resized_width: 640,
        resized_height: 400,
    };

    // 1. Short timeout aborts cleanly with StreamAborted (and via SessionBrain emits TaskFailed).
    let short_transport = OpenAiCompatibleTransport::new(base_cfg.clone())
        .unwrap()
        .with_request_timeout(Duration::from_millis(70))
        .unwrap();
    let (tx, _rx) = mpsc::channel::<ModelEvent>(4);
    let err = short_transport.stream_turn(&req, tx).await.unwrap_err();
    assert!(matches!(err, ModelTransportError::StreamAborted(_)));

    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    slot.publish_captured(synthetic_captured_frame(1, 1));
    let brain = SessionBrain::new(
        "sess_timeout",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(short_transport),
    );
    let (sse_tx, mut sse_rx) = mpsc::channel(16);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    brain
        .run_task(
            TaskRequest {
                goal: "wait for slow model".to_string(),
                max_steps: 4,
                timeout_ms: 5_000,
                dry_run: false,
                max_stagnant_steps: 3,
                stream_config: StreamConfig::default(),
                context_mode: Default::default(),
            },
            sse_tx,
            cancel_rx,
        )
        .await;
    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    assert!(
        matches!(events.last(), Some(SseEvent::TaskFailed { .. })),
        "expected explicit TaskFailed on model request timeout, got: {events:?}"
    );

    // 2. Longer configured timeout succeeds on the exact same slow upstream endpoint.
    let long_transport = OpenAiCompatibleTransport::new(base_cfg)
        .unwrap()
        .with_request_timeout(Duration::from_secs(2))
        .unwrap();
    let (tx2, mut rx2) = mpsc::channel::<ModelEvent>(4);
    long_transport.stream_turn(&req, tx2).await.unwrap();
    let mut seen_done = false;
    while let Some(ev) = rx2.recv().await {
        if matches!(ev, ModelEvent::Done { .. }) {
            seen_done = true;
        }
    }
    assert!(seen_done, "longer request_timeout should receive Done");
    srv.abort();
}

async fn run_three_frame_session(
    context: ContextConfig,
    trace_path: Option<&std::path::Path>,
) -> Vec<Value> {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_captured_frame(1, 1));

    let seen_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen_bodies);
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
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    let (content, prompt_tokens) = match step {
                        0 => (r#"{"atoms":[{"op":"text_input","text":"a"}]}"#, 500_u64),
                        1 => (r#"{"atoms":[{"op":"text_input","text":"b"}]}"#, 900_u64),
                        _ => (r#"{"done":true,"summary":"three-turns-ok"}"#, 1200_u64),
                    };
                    let _ = tx
                        .send(Ok(Event::default().data(
                            json!({
                                "choices": [{ "delta": { "content": content } }]
                            })
                            .to_string(),
                        )))
                        .await;
                    let _ = tx
                        .send(Ok(Event::default().data(
                            json!({
                                "choices": [],
                                "usage": {
                                    "prompt_tokens": prompt_tokens,
                                    "prompt_cache_hit_tokens": 200,
                                    "completion_tokens": 20
                                }
                            })
                            .to_string(),
                        )))
                        .await;
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    if step < 2 {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        let next_seq = (step + 2) as u64;
                        slot_srv
                            .publish_captured(synthetic_captured_frame(next_seq, next_seq as u8));
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let (url, srv) = spawn_router(router).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(sample_model_config(
        ModelProvider::Deepseek,
        format!("{url}/v1"),
    ))
    .unwrap()
    .with_request_timeout(Duration::from_secs(12))
    .unwrap()
    .with_context_config(context)
    .unwrap();

    let mut brain = SessionBrain::new(
        "sess_ctx",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    if let Some(path) = trace_path {
        brain = brain.with_perf_tracer(PerfTracer::to_path(path).unwrap());
    }

    let (sse_tx, mut sse_rx) = mpsc::channel(32);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    brain
        .run_task(
            TaskRequest {
                goal: "exercise context image retention".to_string(),
                max_steps: 6,
                timeout_ms: 8_000,
                dry_run: false,
                max_stagnant_steps: 3,
                stream_config: StreamConfig::default(),
                context_mode: Default::default(),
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
    srv.abort();
    assert!(matches!(terminal, Some(SseEvent::TaskCompleted { .. })));
    let bodies = seen_bodies.lock().unwrap().clone();
    drop(seen_bodies);
    bodies
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_config_preserves_default_images_and_prunes_oldest_when_capped() {
    // 1. Default (None) keeps all 3 screenshots across 3 turns to preserve L2 Prefix KV Cache.
    let unbounded_bodies = run_three_frame_session(ContextConfig::default(), None).await;
    assert_eq!(unbounded_bodies.len(), 3);
    assert_eq!(count_image_parts(&unbounded_bodies[0]), 1);
    assert_eq!(count_image_parts(&unbounded_bodies[1]), 2);
    assert_eq!(count_image_parts(&unbounded_bodies[2]), 3);
    assert_eq!(count_frame_delta_messages(&unbounded_bodies[2]), 3);

    // 2. Capped max_context_images = 2 keeps text history intact while keeping only newest 2 images.
    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let trace_path = std::env::temp_dir().join(format!("omni_cua_ctx_trace_{uniq}.jsonl"));
    let capped_bodies = run_three_frame_session(
        ContextConfig {
            context_window: Some(1_000),
            max_context_images: Some(2),
            compaction_mode: CompactionMode::Off,
            ..ContextConfig::default()
        },
        Some(&trace_path),
    )
    .await;
    assert_eq!(capped_bodies.len(), 3);
    assert_eq!(count_image_parts(&capped_bodies[0]), 1);
    assert_eq!(count_image_parts(&capped_bodies[1]), 2);
    assert_eq!(count_image_parts(&capped_bodies[2]), 2);
    assert_eq!(
        count_frame_delta_messages(&capped_bodies[2]),
        3,
        "all frame_delta text entries must remain ordered even when oldest image payload is dropped"
    );

    // Verify perf trace captured configured timeout/context bounds and context_window_exceeded.
    let trace_raw = std::fs::read_to_string(&trace_path).unwrap();
    let _ = std::fs::remove_file(&trace_path);
    let spans: Vec<Value> = trace_raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let init_span = spans.iter().find(|s| s["span"] == "task_init").unwrap();
    assert_eq!(init_span["request_timeout_ms"], json!(12_000));
    assert_eq!(init_span["context_window"], json!(1_000));
    assert_eq!(init_span["max_context_images"], json!(2));

    let turn_spans: Vec<&Value> = spans.iter().filter(|s| s["span"] == "model_turn").collect();
    assert_eq!(turn_spans.len(), 3);
    assert_eq!(turn_spans[0]["context_window_exceeded"], json!(false));
    assert_eq!(turn_spans[1]["context_window_exceeded"], json!(false));
    assert_eq!(turn_spans[2]["context_window_exceeded"], json!(true));
    assert_eq!(turn_spans[2]["images_in_context"], json!(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_and_mcp_session_creation_validate_timeout_and_context_fields() {
    let (node, _slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    let factory = Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
    });
    let (base_url, srv) = spawn_router(build_router(Arc::clone(&factory) as Arc<_>))
        .await
        .unwrap();
    let client = reqwest::Client::new();

    // Valid HTTP creation with timeout + context fields (Ollama-style openai_compatible).
    let ok_resp = client
        .post(format!("{base_url}/v1/sessions"))
        .json(&json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "openai_compatible",
                "model": "qwen2.5vl:7b",
                "base_url": "http://127.0.0.1:11434/v1",
                "coord_space": "pixel_resized",
                "image_max_long_edge": 1280,
                "stream": true,
                "request_timeout_secs": 180,
                "context_window": 32768,
                "max_context_images": 4
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), reqwest::StatusCode::CREATED);

    // Invalid HTTP timeout/context fields return 400 BAD_REQUEST.
    for bad_patch in [
        json!({ "request_timeout_secs": 0 }),
        json!({ "request_timeout_secs": 86401 }),
        json!({ "context_window": 0 }),
        json!({ "max_context_images": 0 }),
    ] {
        let mut model = json!({
            "provider": "qwen",
            "model": "qwen3-vl-flash",
            "base_url": "http://127.0.0.1:11434/v1",
            "coord_space": "normalized_1000",
            "image_max_long_edge": 1280,
            "stream": true
        });
        for (k, v) in bad_patch.as_object().unwrap() {
            model[k] = v.clone();
        }
        let resp = client
            .post(format!("{base_url}/v1/sessions"))
            .json(&json!({
                "endpoint": { "kind": "local_desktop" },
                "model": model
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    }
    srv.abort();

    async fn mcp_roundtrip(
        req: Value,
        w: &mut tokio::io::DuplexStream,
        r: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    ) -> Value {
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        w.write_all(line.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        let resp_line = r.next_line().await.unwrap().unwrap();
        serde_json::from_str::<Value>(&resp_line).unwrap()
    }

    // MCP create_session accepts valid timeout/context fields and rejects invalid zero values.
    let (mut client_in, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, client_out) = tokio::io::duplex(64 * 1024);
    let mcp_task = tokio::spawn(async move {
        serve_mcp_io(factory, server_in, server_out).await.unwrap();
    });
    let mut lines = BufReader::new(client_out).lines();

    let valid_mcp = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "create_session",
            "arguments": {
                "endpoint": { "kind": "local_desktop" },
                "model": {
                    "provider": "deepseek",
                    "model": "deepseek-flash",
                    "base_url": "http://127.0.0.1:11434/v1",
                    "coord_space": "normalized_1000",
                    "image_max_long_edge": 1280,
                    "stream": true,
                    "request_timeout_secs": 120,
                    "context_window": 16384,
                    "max_context_images": 3
                }
            }
        }
    });
    let ok_mcp_resp = mcp_roundtrip(valid_mcp, &mut client_in, &mut lines).await;
    assert_eq!(ok_mcp_resp["result"]["isError"], json!(false));

    let bad_mcp = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "create_session",
            "arguments": {
                "endpoint": { "kind": "local_desktop" },
                "model": {
                    "provider": "openai_compatible",
                    "model": "qwen2.5vl:7b",
                    "base_url": "http://127.0.0.1:11434/v1",
                    "coord_space": "pixel_resized",
                    "image_max_long_edge": 1280,
                    "stream": true,
                    "request_timeout_secs": 0
                }
            }
        }
    });
    let bad_mcp_resp = mcp_roundtrip(bad_mcp, &mut client_in, &mut lines).await;
    assert_eq!(bad_mcp_resp["result"]["isError"], json!(true));

    drop(client_in);
    mcp_task.await.unwrap();
}
