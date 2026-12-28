use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_capture::{
    BgraFrameProcessor, FrameEncoding, TileDiffConfig, TileDiffGate, encode_bgra_to_jpeg,
    encode_bgra_to_png,
};
use omni_cua_harness_tests::{FixedDeviceFactory, NoopDriver, StaticScanner, spawn_router};
use omni_cua_model::OpenAiCompatibleTransport;
use omni_cua_protocol::{
    AppInfo, AtomErrorCode, CoordSpace, DeployMode, FramePacket, ModelConfig, ModelProvider,
    RectNorm, ScanRequest, ScanResult, SseEvent, StreamConfig,
};
use omni_cua_runtime::{
    DeviceNode, DeviceNodeError, FrameReceiver, LocalDeviceNode, PerfTracer, SessionBrain,
    TaskRequest, build_router,
};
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

#[test]
fn l1_small_control_single_tile_change_wakes_without_waking_on_1px_noise() {
    let mut gate = TileDiffGate::new(TileDiffConfig::default());
    let (w, h) = (64usize, 40usize);
    let base = vec![40u8; w * h];
    assert!(gate.evaluate(w, h, &base).unwrap().is_keyframe);

    // 1-pixel blink (1/16 of tile = 6.25% < 25%) must remain suppressed as static.
    let mut one_px = base.clone();
    one_px[0] = 220;
    let out_1px = gate.evaluate(w, h, &one_px).unwrap();
    assert!(!out_1px.should_emit);

    // 4-pixel localized control change (e.g. Calculator LCD '46': 4/16 = 25% of one tile,
    // global ratio 4/2560 = 0.00156 < 0.0025) must wake with a covering local dirty_rect.
    let mut small_ctrl = base.clone();
    small_ctrl[..4].fill(220);
    let out_ctrl = gate.evaluate(w, h, &small_ctrl).unwrap();
    assert!(out_ctrl.should_emit);
    assert!(!out_ctrl.is_keyframe);
    assert!(out_ctrl.changed_ratio < 0.0025);
    assert_eq!(out_ctrl.dirty_rects.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_action_coalescing_delivers_final_frame_and_scan_apps_feeds_back_results() {
    let mut scanner = StaticScanner::macos(1512, 982, 2.0);
    scanner.profile.installed_apps = vec![
        AppInfo {
            name: "Freeform".to_string(),
            id: "com.apple.freeform".to_string(),
            category: Some("productivity".to_string()),
        },
        AppInfo {
            name: "Calculator".to_string(),
            id: "com.apple.calculator".to_string(),
            category: Some("utilities".to_string()),
        },
    ];
    let (node, slot) = LocalDeviceNode::new(Arc::new(scanner), Arc::new(NoopDriver));
    let slot = Arc::new(slot);
    slot.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 10,
        width: 1280,
        height: 831,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![],
    });

    let seen_msgs = Arc::new(Mutex::new(Vec::<Vec<Value>>::new()));
    let msgs_ref = Arc::clone(&seen_msgs);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_ref = Arc::clone(&turn);
    let slot_bg = Arc::clone(&slot);

    let vlm = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let msgs_ref = Arc::clone(&msgs_ref);
            let turn_ref = Arc::clone(&turn_ref);
            let slot_bg = Arc::clone(&slot_bg);
            async move {
                let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                msgs_ref.lock().unwrap().push(msgs);
                let step = turn_ref.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    if step == 0 {
                        // Turn 1: pure read-only ScanApps query (must NOT trip max_stagnant_steps=1).
                        let _ = tx
                            .send(Ok(openai_delta(
                                "{\"op\":\"scan_apps\",\"query\":\"Freeform\"}\n",
                            )))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    } else if step == 1 {
                        // Turn 2: mutating action during which partial seq=2 arrives, then settled seq=3 40ms later.
                        let _ = tx
                            .send(Ok(openai_delta(
                                "{\"atoms\":[{\"op\":\"sleep\",\"ms\":20},{\"op\":\"text_input\",\"text\":\"ok\"}]}\n",
                            )))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                        slot_bg.publish(FramePacket {
                            frame_seq: 2,
                            ts_ms: 50,
                            width: 1280,
                            height: 831,
                            is_keyframe: false,
                            changed_ratio: 0.01,
                            dirty_rects: vec![],
                        });
                        tokio::time::sleep(Duration::from_millis(55)).await;
                        slot_bg.publish(FramePacket {
                            frame_seq: 3,
                            ts_ms: 105,
                            width: 1280,
                            height: 831,
                            is_keyframe: false,
                            changed_ratio: 0.08,
                            dirty_rects: vec![],
                        });
                    } else {
                        let _ = tx
                            .send(Ok(openai_delta("{\"done\":true,\"summary\":\"done\"}\n")))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, vlm_srv) = spawn_router(vlm).await.unwrap();

    let transport = OpenAiCompatibleTransport::new(ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".to_string(),
        base_url: format!("{model_url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap();
    let brain = SessionBrain::new(
        "sess_5b",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(32);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let req: TaskRequest = serde_json::from_value(json!({
        "goal": "find Freeform and type ok",
        "max_stagnant_steps": 1
    }))
    .unwrap();
    brain.run_task(req, sse_tx, cancel_rx).await;

    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    assert!(
        matches!(events.last(), Some(SseEvent::TaskCompleted { .. })),
        "expected TaskCompleted, got {:?}",
        events.last()
    );

    let all_turns = seen_msgs.lock().unwrap().clone();
    assert_eq!(all_turns.len(), 3);
    // Turn 2 must have received real `scan_apps_result(Freeform)` + `action_receipts`
    // WITHOUT synthetic `assistant` messages that could poison model format or coord_space.
    assert!(
        all_turns[1]
            .iter()
            .all(|m| m["role"].as_str() != Some("assistant")),
        "runtime must not inject synthetic assistant turns that can poison coord_space/format"
    );
    let turn2_joined: String = all_turns[1]
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        turn2_joined.contains("scan_apps_result(Freeform)")
            && turn2_joined.contains("com.apple.freeform"),
        "ScanApps feedback missing in Turn 2: {turn2_joined}"
    );
    assert!(
        turn2_joined.contains("action_receipts step=1"),
        "action_receipts missing in Turn 2: {turn2_joined}"
    );

    // Turn 3 must receive the coalesced final frame seq=3 (NOT partial mid-action seq=2).
    let turn3_joined: String = all_turns[2]
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        turn3_joined.contains("\"frame_seq\":3") && !turn3_joined.contains("\"frame_seq\":2"),
        "post-action coalescing should emit final seq=3 instead of partial seq=2: {turn3_joined}"
    );
    vlm_srv.abort();
}

struct ScriptedScanDevice {
    base: LocalDeviceNode<StaticScanner, NoopDriver>,
    scan_calls: AtomicUsize,
    delay_second_scan: Option<Duration>,
    disconnect_second_scan: bool,
}

#[async_trait::async_trait]
impl DeviceNode for ScriptedScanDevice {
    async fn subscribe_frames(&self, cfg: StreamConfig) -> Result<FrameReceiver, DeviceNodeError> {
        self.base.subscribe_frames(cfg).await
    }
    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        let n = self.scan_calls.fetch_add(1, Ordering::SeqCst);
        if n >= 1 {
            if let Some(d) = self.delay_second_scan {
                tokio::time::sleep(d).await;
            }
            if self.disconnect_second_scan {
                return Err(DeviceNodeError::Disconnected {
                    code: AtomErrorCode::DeviceDisconnected,
                    message: "remote scan link lost".to_string(),
                });
            }
        }
        self.base.scan(req).await
    }
    async fn execute_atoms(
        &self,
        batch: Vec<omni_cua_protocol::AtomOp>,
    ) -> Result<Vec<omni_cua_protocol::AtomReceipt>, DeviceNodeError> {
        self.base.execute_atoms(batch).await
    }
    async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
        self.base.emergency_stop().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scan_feedback_respects_cancel_under_50ms_and_propagates_disconnect() {
    // 1. Cancel during slow append_scan_feedback must finish in <50ms with TaskCancelled.
    let (base, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(NoopDriver),
    );
    slot.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 1,
        width: 1280,
        height: 800,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![],
    });
    let dev = Arc::new(ScriptedScanDevice {
        base,
        scan_calls: AtomicUsize::new(0),
        delay_second_scan: Some(Duration::from_millis(600)),
        disconnect_second_scan: false,
    });
    let vlm = Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(openai_delta("{\"op\":\"scan_apps\",\"query\":\"x\"}\n")))
                    .await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
            });
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    let (model_url, vlm_srv) = spawn_router(vlm).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".to_string(),
        base_url: format!("{model_url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap();
    let brain = Arc::new(SessionBrain::new(
        "sess_scan_cancel",
        DeployMode::Local,
        dev,
        Arc::new(transport),
    ));
    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(32);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let req: TaskRequest = serde_json::from_value(json!({ "goal": "scan apps" })).unwrap();
    let brain_bg = Arc::clone(&brain);
    let handle = tokio::spawn(async move { brain_bg.run_task(req, sse_tx, cancel_rx).await });

    let mut cancel_started = None;
    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        if matches!(ev, SseEvent::ActionExecuted { .. }) && cancel_started.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel_started = Some(std::time::Instant::now());
            let _ = cancel_tx.send(true);
        }
        events.push(ev);
    }
    handle.await.unwrap();
    let elapsed = cancel_started.expect("expected ActionExecuted").elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "cancel during scan feedback took {elapsed:?} (>=50ms)"
    );
    assert!(matches!(
        events.last(),
        Some(SseEvent::TaskCancelled { .. })
    ));

    // 2. Disconnect during append_scan_feedback must fail with DEVICE_DISCONNECTED (no Turn 2).
    let (base2, slot2) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(NoopDriver),
    );
    slot2.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 1,
        width: 1280,
        height: 800,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![],
    });
    let dev2 = Arc::new(ScriptedScanDevice {
        base: base2,
        scan_calls: AtomicUsize::new(0),
        delay_second_scan: None,
        disconnect_second_scan: true,
    });
    let transport2 = OpenAiCompatibleTransport::new(ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".to_string(),
        base_url: format!("{model_url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap();
    let brain2 = SessionBrain::new(
        "sess_scan_disc",
        DeployMode::Local,
        dev2,
        Arc::new(transport2),
    );
    let (sse_tx2, mut sse_rx2) = mpsc::channel::<SseEvent>(32);
    let (_ctx2, crx2) = watch::channel(false);
    let req2: TaskRequest = serde_json::from_value(json!({ "goal": "scan apps" })).unwrap();
    brain2.run_task(req2, sse_tx2, crx2).await;
    let mut events2 = Vec::new();
    while let Some(ev) = sse_rx2.recv().await {
        events2.push(ev);
    }
    assert!(
        matches!(
            events2.last(),
            Some(SseEvent::TaskFailed {
                error_code: Some(AtomErrorCode::DeviceDisconnected),
                ..
            })
        ),
        "expected TaskFailed(DeviceDisconnected), got {:?}",
        events2.last()
    );
    vlm_srv.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_disconnect_during_coalesce_fails_with_device_disconnected_not_completed() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(NoopDriver),
    );
    slot.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 1,
        width: 1280,
        height: 800,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![],
    });
    let slot_cell = Arc::new(Mutex::new(Some(slot)));
    let slot_ref = Arc::clone(&slot_cell);
    let turns = Arc::new(AtomicUsize::new(0));
    let turns_ref = Arc::clone(&turns);

    let vlm = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let slot_ref = Arc::clone(&slot_ref);
            let turns_ref = Arc::clone(&turns_ref);
            async move {
                let n = turns_ref.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                tokio::spawn(async move {
                    if n == 0 {
                        let _ = tx
                            .send(Ok(openai_delta("{\"op\":\"text_input\",\"text\":\"a\"}\n")))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        if let Some(s) = slot_ref.lock().unwrap().as_ref() {
                            s.publish(FramePacket {
                                frame_seq: 2,
                                ts_ms: 20,
                                width: 1280,
                                height: 800,
                                is_keyframe: false,
                                changed_ratio: 0.05,
                                dirty_rects: vec![],
                            });
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        // Drop capture producer during the 120ms coalesce window!
                        let _ = slot_ref.lock().unwrap().take();
                    } else {
                        let _ = tx
                            .send(Ok(openai_delta(
                                "{\"done\":true,\"summary\":\"false ok\"}\n",
                            )))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, vlm_srv) = spawn_router(vlm).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".to_string(),
        base_url: format!("{model_url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap();
    let brain = SessionBrain::new(
        "sess_disc_coalesce",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(32);
    let (_ctx, crx) = watch::channel(false);
    let req: TaskRequest =
        serde_json::from_value(json!({ "goal": "disconnect mid coalesce" })).unwrap();
    brain.run_task(req, sse_tx, crx).await;
    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    assert_eq!(
        turns.load(Ordering::SeqCst),
        1,
        "Turn 2 must never fire on dead capture stream"
    );
    assert!(
        matches!(
            events.last(),
            Some(SseEvent::TaskFailed {
                error_code: Some(AtomErrorCode::DeviceDisconnected),
                ..
            })
        ),
        "expected DeviceDisconnected during coalesce, got {:?}",
        events.last()
    );
    vlm_srv.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_high_diff_threshold_is_not_bypassed_by_dirty_rects_or_small_tile() {
    // 1. TileDiffGate with higher static_ratio_threshold=0.05 must NOT wake on a 4px tile change.
    let mut gate = TileDiffGate::new(TileDiffConfig {
        static_ratio_threshold: 0.05,
        ..TileDiffConfig::default()
    });
    let base = vec![40u8; 64 * 40];
    assert!(gate.evaluate(64, 40, &base).unwrap().is_keyframe);
    let mut small_ctrl = base.clone();
    small_ctrl[..4].fill(220);
    assert!(!gate.evaluate(64, 40, &small_ctrl).unwrap().should_emit);

    // 2. SessionBrain with diff_threshold=0.05 must treat changed_ratio=0.004 + dirty_rects as stagnant.
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 1,
        width: 1280,
        height: 800,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![],
    });
    let slot_bg = Arc::clone(&slot);
    let seq = Arc::new(AtomicUsize::new(2));
    let seq_ref = Arc::clone(&seq);
    let vlm = Router::new().route(
        "/v1/chat/completions",
        post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let messages = body["messages"].to_string();
            let count = messages.matches("post_action_observation:").count();
            assert_eq!(
                messages
                    .matches("Several actions without new screen evidence")
                    .count(),
                usize::from(count >= 2)
            );
            let slot_bg = Arc::clone(&slot_bg);
            let seq_ref = Arc::clone(&seq_ref);
            async move {
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                tokio::spawn(async move {
                    let _ = tx
                        .send(Ok(openai_delta(
                            "{\"op\":\"pointer_move\",\"x\":500,\"y\":500}\n",
                        )))
                        .await;
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let s = seq_ref.fetch_add(1, Ordering::SeqCst) as u64;
                    slot_bg.publish(FramePacket {
                        frame_seq: s,
                        ts_ms: s * 50,
                        width: 1280,
                        height: 800,
                        is_keyframe: false,
                        changed_ratio: 0.004,
                        dirty_rects: vec![RectNorm::new(0.0, 0.0, 0.0625, 0.1).unwrap()],
                    });
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, vlm_srv) = spawn_router(vlm).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".to_string(),
        base_url: format!("{model_url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap();
    let brain = SessionBrain::new(
        "sess_thresh",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(32);
    let (_ctx, crx) = watch::channel(false);
    let req = TaskRequest {
        goal: "stagnate under custom threshold".to_string(),
        max_steps: 4,
        timeout_ms: 15_000,
        dry_run: false,
        max_stagnant_steps: 2,
        stream_config: StreamConfig {
            diff_threshold: 0.05,
            ..StreamConfig::default()
        },
        context_mode: Default::default(),
    };
    brain.run_task(req, sse_tx, crx).await;
    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    assert!(
        matches!(
            events.last(),
            Some(SseEvent::TaskFailed { total_steps: 4, reason,.. }) if reason.contains("max_steps")
        ),
        "The quiet threshold must not stop input before the step budget, got {:?}",
        events.last()
    );
    vlm_srv.abort();
}

#[test]
fn l1_downsample_detects_short_text_between_point_sample_rows_while_ignoring_single_caret() {
    // 1280x800 frame: each 64x40 signature cell is 20x20 px; cell-center row for dy=20 is y=410.
    // A 12px-tall word ("omni", ~44x12 px) placed at y=400..412, x=500..544 sits off-center of the
    // old single-pixel point-sampler yet spans 2 signature cells horizontally.
    let (w, h) = (1280u32, 800u32);
    let stride = (w as usize) * 4;
    let white = vec![255u8; stride * (h as usize)];
    let mut proc = BgraFrameProcessor::new(StreamConfig::default());
    assert!(
        proc.process_bgra(&white, w, h, stride, 100)
            .unwrap()
            .is_some()
    );

    // 1. Single 2x12 blinking text caret inside 1 cell MUST still be suppressed as static.
    let mut caret = white.clone();
    for y in 401..413 {
        for x in 502..504 {
            let off = y * stride + x * 4;
            caret[off..off + 3].fill(0);
        }
    }
    assert!(
        proc.process_bgra(&caret, w, h, stride, 150)
            .unwrap()
            .is_none(),
        "single-cell blinking caret must stay suppressed by L1 diff"
    );

    // 2. Short typed word (~44x10 px) placed strictly between old cell-center rows (y=391..401,
    //    between dy=19 center y=390 and dy=20 center y=410) MUST wake L1 diff!
    let mut typed = white.clone();
    for y in 391..401 {
        for x in 500..544 {
            if (x - 500) % 3 != 2 {
                let off = y * stride + x * 4;
                typed[off..off + 3].fill(20);
            }
        }
    }
    let out = proc
        .process_bgra(&typed, w, h, stride, 200)
        .unwrap()
        .expect("short typed word between point-sample rows must trigger L1 FrameDelta");
    assert!(!out.packet.dirty_rects.is_empty());
    assert!(out.packet.changed_ratio > 0.0);
}
