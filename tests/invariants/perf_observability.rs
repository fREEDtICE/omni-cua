use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_capture::{
    BgraFrameProcessor, FrameEncoding, encode_bgra_to_jpeg, encode_bgra_to_png,
};
use omni_cua_harness_tests::{FixedDeviceFactory, NoopDriver, StaticScanner, spawn_router};
use omni_cua_model::OpenAiCompatibleTransport;
use omni_cua_protocol::{
    CoordSpace, DeployMode, ModelConfig, ModelProvider, SseEvent, StreamConfig,
};
use omni_cua_runtime::{LocalDeviceNode, PerfTracer, SessionBrain, TaskRequest, build_router};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

fn openai_delta(content: &str) -> Event {
    let payload = json!({
        "choices": [{ "delta": { "content": content } }]
    });
    Event::default().data(payload.to_string())
}

fn synthetic_gradient_bgra(w: u32, h: u32, seed: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let b = ((x.wrapping_mul(3) + y) as u8).wrapping_add(seed);
            let g = ((x + y.wrapping_mul(5)) as u8).wrapping_add(seed.wrapping_mul(2));
            let r = ((x ^ y) as u8).wrapping_add(seed.wrapping_mul(3));
            out.extend_from_slice(&[b, g, r, 255]);
        }
    }
    out
}

#[test]
fn jpeg_encoding_is_compact_valid_and_records_capture_perf_metrics() {
    assert_eq!(
        FrameEncoding::parse("jpeg"),
        FrameEncoding::Jpeg { quality: 85 }
    );
    assert_eq!(
        FrameEncoding::parse("JPG:70"),
        FrameEncoding::Jpeg { quality: 70 }
    );
    assert_eq!(
        FrameEncoding::parse("jpeg:5"),
        FrameEncoding::Jpeg { quality: 30 }
    );
    assert_eq!(
        FrameEncoding::parse("jpeg:99"),
        FrameEncoding::Jpeg { quality: 95 }
    );
    assert_eq!(FrameEncoding::parse("png"), FrameEncoding::Png);
    assert_eq!(FrameEncoding::parse("unknown"), FrameEncoding::Png);

    let bgra1 = synthetic_gradient_bgra(640, 400, 1);
    let stride = 640 * 4;
    let (_, _, png_img) = encode_bgra_to_png(&bgra1, 640, 400, stride, 640).unwrap();
    let (jw, jh, jpg_img) = encode_bgra_to_jpeg(&bgra1, 640, 400, stride, 640, 85).unwrap();
    assert_eq!((jw, jh), (640, 400));
    assert_eq!(jpg_img.mime_type, "image/jpeg");
    assert!(jpg_img.bytes.starts_with(&[0xFF, 0xD8]));
    assert!(jpg_img.bytes.ends_with(&[0xFF, 0xD9]));
    assert!(
        jpg_img.bytes.len() < png_img.bytes.len(),
        "JPEG ({}B) should be smaller than PNG ({}B) on non-flat content",
        jpg_img.bytes.len(),
        png_img.bytes.len()
    );

    let mut proc = BgraFrameProcessor::with_encoding(
        StreamConfig::default(),
        FrameEncoding::Jpeg { quality: 85 },
    );
    let f1 = proc
        .process_bgra(&bgra1, 640, 400, stride, 10)
        .unwrap()
        .unwrap();
    assert_eq!(f1.image.as_ref().unwrap().mime_type, "image/jpeg");
    assert_eq!(f1.perf.unwrap().dropped_static_frames, 0);

    // Two identical frames must be suppressed and accounted for on the next dirty frame.
    assert!(
        proc.process_bgra(&bgra1, 640, 400, stride, 20)
            .unwrap()
            .is_none()
    );
    assert!(
        proc.process_bgra(&bgra1, 640, 400, stride, 30)
            .unwrap()
            .is_none()
    );

    let bgra2 = synthetic_gradient_bgra(640, 400, 99);
    let f2 = proc
        .process_bgra(&bgra2, 640, 400, stride, 40)
        .unwrap()
        .unwrap();
    assert_eq!(f2.perf.unwrap().dropped_static_frames, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn perf_tracer_emits_all_spans_without_secrets_and_normalizes_coord1_prompt() {
    assert!(!PerfTracer::disabled().is_enabled());
    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let trace_path = std::env::temp_dir().join(format!("omni_cua_perf_trace_{uniq}.jsonl"));
    let tracer = PerfTracer::to_path(&trace_path).unwrap();
    assert!(tracer.is_enabled());

    let mut proc = BgraFrameProcessor::with_encoding(
        StreamConfig::default(),
        FrameEncoding::Jpeg { quality: 85 },
    );
    let bgra1 = synthetic_gradient_bgra(320, 200, 3);
    let bgra2 = synthetic_gradient_bgra(320, 200, 77);
    let frame1 = proc
        .process_bgra(&bgra1, 320, 200, 320 * 4, 100)
        .unwrap()
        .unwrap();
    assert!(
        proc.process_bgra(&bgra1, 320, 200, 320 * 4, 110)
            .unwrap()
            .is_none()
    );
    let frame2 = proc
        .process_bgra(&bgra2, 320, 200, 320 * 4, 200)
        .unwrap()
        .unwrap();

    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1512, 982, 2.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish_captured(frame1);

    let seen_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_ref = Arc::clone(&seen_bodies);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_ref = Arc::clone(&turn);
    let slot_bg = Arc::clone(&slot);

    let vlm = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_ref = Arc::clone(&seen_ref);
            let turn_ref = Arc::clone(&turn_ref);
            let slot_bg = Arc::clone(&slot_bg);
            let frame2 = frame2.clone();
            async move {
                seen_ref.lock().unwrap().push(body);
                let step = turn_ref.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    if step == 0 {
                        let _ = tx
                            .send(Ok(openai_delta(
                                "{\"atoms\":[{\"op\":\"sleep\",\"ms\":25},{\"op\":\"text_input\",\"text\":\"Hi\"}]}\n",
                            )))
                            .await;
                        let usage = json!({
                            "choices": [],
                            "usage": {
                                "prompt_tokens": 500,
                                "prompt_cache_hit_tokens": 256,
                                "completion_tokens": 80,
                                "completion_tokens_details": { "reasoning_tokens": 42 }
                            }
                        });
                        let _ = tx.send(Ok(Event::default().data(usage.to_string()))).await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        slot_bg.publish_captured(frame2);
                    } else {
                        let _ = tx
                            .send(Ok(openai_delta("{\"done\":true,\"summary\":\"ok\"}\n")))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, vlm_srv) = spawn_router(vlm).await.unwrap();

    let mut extra = serde_json::Map::new();
    extra.insert("thinking".to_string(), json!({"type": "disabled"}));
    extra.insert("reasoning_effort".to_string(), json!("low"));
    let transport = OpenAiCompatibleTransport::new(ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".to_string(),
        base_url: format!("{model_url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap()
    .with_extra_body(extra)
    .unwrap();

    let brain = SessionBrain::new(
        "sess_trace",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    )
    .with_perf_tracer(tracer);
    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(32);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let req: TaskRequest = serde_json::from_value(json!({ "goal": "trace test" })).unwrap();
    brain.run_task(req, sse_tx, cancel_rx).await;

    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    assert!(matches!(
        events.last(),
        Some(SseEvent::TaskCompleted { .. })
    ));

    // Verify extra_body + Normalized1 prompt examples were sent cleanly.
    let bodies = seen_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["thinking"]["type"], "disabled");
    assert_eq!(bodies[0]["reasoning_effort"], "low");
    let sys = bodies[0]["messages"][0]["content"].as_str().unwrap();
    assert!(sys.contains("\\\"x\\\":0.5,\\\"y\\\":0.3"));
    assert!(!sys.contains("\\\"x\\\":500"));

    // Verify all 6 JSONL spans were recorded with real metrics.
    let raw = std::fs::read_to_string(&trace_path).unwrap();
    let _ = std::fs::remove_file(&trace_path);
    let records: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect();
    let spans: Vec<&str> = records.iter().filter_map(|r| r["span"].as_str()).collect();
    for expected in [
        "task_init",
        "frame_delta",
        "action_batch",
        "model_turn",
        "post_action_settle",
        "task_done",
    ] {
        assert!(
            spans.contains(&expected),
            "missing span '{expected}' in {spans:?}"
        );
    }
    let turn1 = records
        .iter()
        .find(|r| r["span"] == "model_turn" && r["turn"] == 1)
        .unwrap();
    assert_eq!(turn1["reasoning_tokens"], 42);
    assert!(turn1["first_action_ms"].is_u64());
    let fd2 = records
        .iter()
        .find(|r| r["span"] == "frame_delta" && r["frame_seq"] == 2)
        .unwrap();
    assert_eq!(fd2["mime_type"], "image/jpeg");
    assert_eq!(fd2["dropped_static_frames"], 1);
    assert!(fd2["image_bytes"].as_u64().unwrap() > 0);
    vlm_srv.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_create_session_rejects_reserved_extra_body_keys() {
    let (node, _slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(NoopDriver),
    );
    let (api_url, api_srv) = spawn_router(build_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
    })))
    .await
    .unwrap();

    let resp = reqwest::Client::new()
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "base_url": "http://127.0.0.1:9999/v1",
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true,
                "extra_body": { "model": "hijacked-model" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("reserved field 'model'")
    );
    api_srv.abort();
}
