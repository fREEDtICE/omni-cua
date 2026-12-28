use async_trait::async_trait;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use omni_cua_action::scanner::ScanError;
use omni_cua_action::{ActionDriver, ActionExecError, SystemScanner};
use omni_cua_capture::{
    BgraFrameProcessor, CaptureError, CapturedFrame, EncodedFrameImage, LatestFrameSlot,
    compute_scaled_dimensions,
};
use omni_cua_harness_tests::{DropFlag, GuardedLocalFactory, StaticScanner, make_bgra_frame};
use omni_cua_model::OpenAiCompatibleTransport;
use omni_cua_protocol::{
    AtomOp, CoordSpace, DeployMode, DeviceEndpoint, FramePacket, ModelConfig, ModelProvider,
    ScanRequest, ScanResult, SseEvent, StreamConfig,
};
use omni_cua_runtime::{
    DeviceFactory, DeviceFactoryError, DeviceNode, LocalDeviceNode, SessionBrain, TaskRequest,
    build_router,
};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, watch};

fn paint_bgra_rect(
    buf: &mut [u8],
    stride: usize,
    x_range: std::ops::Range<usize>,
    y_range: std::ops::Range<usize>,
    bgr: [u8; 3],
) {
    for y in y_range {
        let row = y * stride;
        for x in x_range.clone() {
            let off = row + x * 4;
            buf[off] = bgr[0];
            buf[off + 1] = bgr[1];
            buf[off + 2] = bgr[2];
            buf[off + 3] = 0xFF;
        }
    }
}

fn decode_png_rgb(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("valid PNG header");
    let mut out = vec![
        0u8;
        reader
            .output_buffer_size()
            .expect("PNG output size must fit in memory")
    ];
    let info = reader.next_frame(&mut out).expect("valid PNG frame");
    assert_eq!(info.color_type, png::ColorType::Rgb);
    out.truncate(info.buffer_size());
    (info.width, info.height, out)
}

#[test]
fn bgra_pipeline_scales_long_edge_suppresses_static_frames_and_encodes_valid_png() {
    assert_eq!(compute_scaled_dimensions(2560, 1600, 1280), Ok((1280, 800)));
    assert_eq!(compute_scaled_dimensions(1179, 2556, 1280), Ok((590, 1280)));
    assert_eq!(compute_scaled_dimensions(800, 600, 1280), Ok((800, 600)));
    assert!(matches!(
        compute_scaled_dimensions(0, 600, 1280),
        Err(CaptureError::InvalidFrame(_))
    ));

    let mut proc = BgraFrameProcessor::new(StreamConfig::default());
    // 1920x1080 BGRA with 128 bytes of row padding (blue=40, green=80, red=120).
    let (mut bgra, stride) = make_bgra_frame(1920, 1080, 128, [40, 80, 120]);

    // 1. Initial frame -> scaled 1280x720 keyframe + valid RGB PNG (BGR swapped to RGB).
    let f1 = proc
        .process_bgra(&bgra, 1920, 1080, stride, 100)
        .unwrap()
        .expect("initial frame must emit keyframe");
    assert!(f1.packet.is_keyframe);
    assert_eq!((f1.packet.width, f1.packet.height), (1280, 720));
    assert_eq!(f1.packet.frame_seq, 1);
    let img1 = f1.image.expect("emitted frame must carry encoded PNG");
    assert_eq!(img1.mime_type, "image/png");
    let (pw, ph, rgb1) = decode_png_rgb(&img1.bytes);
    assert_eq!((pw, ph), (1280, 720));
    assert_eq!(&rgb1[0..3], &[120, 80, 40]);

    // 2. Identical frame -> L1 stationary suppression (Ok(None), zero PNG encoding).
    assert!(
        proc.process_bgra(&bgra, 1920, 1080, stride, 166)
            .unwrap()
            .is_none()
    );

    // 3. Localized bottom-right change (bright yellow-orange dialog: B=20, G=220, R=240).
    paint_bgra_rect(&mut bgra, stride, 1440..1920, 756..1080, [20, 220, 240]);
    let f2 = proc
        .process_bgra(&bgra, 1920, 1080, stride, 233)
        .unwrap()
        .expect("localized visual change must emit delta");
    assert!(!f2.packet.is_keyframe);
    assert!(!f2.packet.dirty_rects.is_empty());
    let img2 = f2.image.expect("delta frame must carry encoded PNG");
    let (pw2, ph2, rgb2) = decode_png_rgb(&img2.bytes);
    assert_eq!((pw2, ph2), (1280, 720));
    assert_eq!(&rgb2[0..3], &[120, 80, 40]);
    let br_off = ((700 * 1280) + 1200) * 3;
    assert_eq!(&rgb2[br_off..br_off + 3], &[240, 220, 20]);

    // 4. Malformed stride must fail cleanly without corrupting gate state.
    assert!(matches!(
        proc.process_bgra(&bgra, 1920, 1080, 100, 250),
        Err(CaptureError::InvalidFrame(_))
    ));

    // 5. Resolution change resets TileDiffGate and emits keyframe at new dimensions.
    let (small, small_stride) = make_bgra_frame(800, 600, 64, [200, 100, 50]);
    let f3 = proc
        .process_bgra(&small, 800, 600, small_stride, 300)
        .unwrap()
        .expect("geometry change must force keyframe");
    assert!(f3.packet.is_keyframe);
    assert_eq!((f3.packet.width, f3.packet.height), (800, 600));
    let (pw3, ph3, _) = decode_png_rgb(&f3.image.unwrap().bytes);
    assert_eq!((pw3, ph3), (800, 600));
}

#[test]
fn latest_frame_slot_ring_retains_recent_images_under_burst_publish() {
    let (slot, _rx) = LatestFrameSlot::new();
    let reader = slot.image_reader();

    for seq in 1u64..=4 {
        let pkt = FramePacket {
            frame_seq: seq,
            ts_ms: seq * 16,
            width: 320,
            height: 200,
            is_keyframe: seq == 1,
            changed_ratio: 1.0,
            dirty_rects: vec![],
        };
        let img = EncodedFrameImage {
            mime_type: "image/png",
            bytes: Arc::from(vec![seq as u8; 8]),
        };
        assert!(slot.publish_captured(CapturedFrame::with_image(pkt, img)));
    }

    for seq in 1u64..=4 {
        let fetched = reader
            .image_for_seq(seq)
            .expect("ring buffer must retain last 4 images");
        assert_eq!(fetched.bytes.as_ref(), &[seq as u8; 8]);
    }

    // 5th image evicts seq 1 so memory stays strictly bounded.
    let pkt5 = FramePacket {
        frame_seq: 5,
        ts_ms: 80,
        width: 320,
        height: 200,
        is_keyframe: false,
        changed_ratio: 0.2,
        dirty_rects: vec![],
    };
    assert!(slot.publish_captured(CapturedFrame::with_image(
        pkt5,
        EncodedFrameImage {
            mime_type: "image/png",
            bytes: Arc::from(vec![5u8; 8]),
        },
    )));
    assert!(reader.image_for_seq(1).is_none());
    assert_eq!(reader.image_for_seq(5).unwrap().bytes.as_ref(), &[5u8; 8]);
}

#[derive(Debug)]
struct NotifyDriver {
    on_exec: Arc<Notify>,
}

#[async_trait]
impl ActionDriver for NotifyDriver {
    async fn execute_atom(&self, _op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        self.on_exec.notify_one();
        Ok(None)
    }
}

#[derive(Clone)]
struct MockOpenAiState {
    captured_requests: Arc<Mutex<Vec<Value>>>,
    turn_counter: Arc<AtomicUsize>,
}

async fn mock_chat_completions(
    State(state): State<MockOpenAiState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.captured_requests.lock().unwrap().push(body);
    let turn = state.turn_counter.fetch_add(1, Ordering::SeqCst);
    let content = if turn == 0 {
        r#"{"op":"pointer_move","x":500,"y":500,"pointer_id":0}"#
    } else {
        r#"{"done":true,"summary":"multimodal ok"}"#
    };
    let chunk = serde_json::json!({
        "choices": [{ "delta": { "content": format!("{content}\n") } }]
    });
    let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
}

#[tokio::test]
async fn multimodal_session_brain_forwards_base64_png_and_preserves_l2_prefix_across_turns() {
    let mock_state = MockOpenAiState {
        captured_requests: Arc::new(Mutex::new(Vec::new())),
        turn_counter: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(mock_state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let exec_notify = Arc::new(Notify::new());
    let guard_dropped = Arc::new(AtomicBool::new(false));
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 720, 2.0)),
        Arc::new(NotifyDriver {
            on_exec: Arc::clone(&exec_notify),
        }),
    );
    node.attach_capture_guard(Box::new(DropFlag(Arc::clone(&guard_dropped))));
    let slot = Arc::new(slot);

    // Produce two distinct real PNG frames through BgraFrameProcessor.
    let mut proc = BgraFrameProcessor::new(StreamConfig::default());
    let (bgra1, stride1) = make_bgra_frame(320, 200, 16, [20, 40, 60]);
    let cap1 = proc
        .process_bgra(&bgra1, 320, 200, stride1, 10)
        .unwrap()
        .unwrap();
    let png1_bytes = cap1.image.as_ref().unwrap().bytes.clone();

    let (bgra2, stride2) = make_bgra_frame(320, 200, 16, [200, 210, 220]);
    let cap2 = proc
        .process_bgra(&bgra2, 320, 200, stride2, 120)
        .unwrap()
        .unwrap();
    let png2_bytes = cap2.image.as_ref().unwrap().bytes.clone();

    assert!(slot.publish_captured(cap1));
    let slot_bg = Arc::clone(&slot);
    let feeder = tokio::spawn(async move {
        exec_notify.notified().await;
        let _ = slot_bg.publish_captured(cap2);
    });

    let transport = Arc::new(
        OpenAiCompatibleTransport::new(ModelConfig {
            provider: ModelProvider::OpenaiCompatible,
            model: "mock-vlm".to_string(),
            base_url: format!("http://{addr}/v1"),
            api_key_env: None,
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        })
        .unwrap(),
    );
    let brain = SessionBrain::new("sess_mm", DeployMode::Local, Arc::new(node), transport);
    let (sse_tx, mut sse_rx) = mpsc::channel(32);
    let (_cancel_tx, cancel_rx) = watch::channel(false);

    let req = TaskRequest {
        goal: "inspect screenshot and move pointer".to_string(),
        max_steps: 4,
        timeout_ms: 5_000,
        dry_run: false,
        max_stagnant_steps: 3,
        stream_config: StreamConfig::default(),
        context_mode: Default::default(),
    };
    brain.run_task(req, sse_tx, cancel_rx).await;
    feeder.await.unwrap();

    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    assert!(matches!(
        events.last(),
        Some(SseEvent::TaskCompleted { summary: Some(s), .. }) if s == "multimodal ok"
    ));

    let reqs = mock_state.captured_requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "expected exactly 2 multimodal model turns");

    let msgs0 = reqs[0]["messages"].as_array().unwrap();
    let msgs1 = reqs[1]["messages"].as_array().unwrap();
    assert_eq!(
        msgs0[0], msgs1[0],
        "L2 static prefix system message must remain byte-for-byte immutable"
    );
    assert!(msgs1.len() > msgs0.len());
    for i in 0..msgs0.len() {
        assert_eq!(
            msgs0[i], msgs1[i],
            "L2 append-only invariant violated at message index {i}"
        );
    }

    let extract_png = |msg: &Value| -> Vec<u8> {
        let parts = msg["content"].as_array().expect("multimodal content parts");
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        let url = parts[1]["image_url"]["url"].as_str().unwrap();
        let b64 = url.strip_prefix("data:image/png;base64,").unwrap();
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap()
    };
    assert_eq!(extract_png(msgs0.last().unwrap()), png1_bytes.as_ref());
    assert_eq!(extract_png(msgs1.last().unwrap()), png2_bytes.as_ref());

    assert!(!guard_dropped.load(Ordering::SeqCst));
    drop(brain);
    assert!(
        guard_dropped.load(Ordering::SeqCst),
        "dropping SessionBrain must drop attached capture guard"
    );
    server.abort();
}

#[tokio::test]
async fn http_delete_session_stops_active_session_and_drops_capture_guard() {
    let dropped = Arc::new(AtomicBool::new(false));
    let app = build_router(Arc::new(GuardedLocalFactory {
        dropped: Some(Arc::clone(&dropped)),
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let create_resp = client
        .post(format!("http://{addr}/v1/sessions"))
        .json(&serde_json::json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "openai_compatible",
                "model": "mock-vlm",
                "base_url": "http://127.0.0.1:9999/v1",
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), reqwest::StatusCode::CREATED);
    let created: Value = create_resp.json().await.unwrap();
    let session_id = created["session_id"].as_str().unwrap();

    let scan_ok = client
        .get(format!("http://{addr}/v1/sessions/{session_id}/scan"))
        .send()
        .await
        .unwrap();
    assert_eq!(scan_ok.status(), reqwest::StatusCode::OK);
    assert!(!dropped.load(Ordering::SeqCst));

    let del_resp = client
        .delete(format!("http://{addr}/v1/sessions/{session_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
    let del_json: Value = del_resp.json().await.unwrap();
    assert_eq!(del_json["deleted"], true);
    assert!(
        dropped.load(Ordering::SeqCst),
        "DELETE /v1/sessions/{{id}} must drop capture guard to stop SCStream"
    );

    let scan_gone = client
        .get(format!("http://{addr}/v1/sessions/{session_id}/scan"))
        .send()
        .await
        .unwrap();
    assert_eq!(scan_gone.status(), reqwest::StatusCode::NOT_FOUND);

    let del_again = client
        .delete(format!("http://{addr}/v1/sessions/{session_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_again.status(), reqwest::StatusCode::NOT_FOUND);
    server.abort();
}

#[derive(Debug)]
struct BlockingScanProbe {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl SystemScanner for BlockingScanProbe {
    async fn scan(&self, req: &ScanRequest) -> Result<ScanResult, ScanError> {
        self.entered.notify_one();
        self.release.notified().await;
        StaticScanner::macos(1280, 720, 2.0).scan(req).await
    }
}

struct BlockingScanFactory {
    dropped: Arc<AtomicBool>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl DeviceFactory for BlockingScanFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        let (node, slot) = LocalDeviceNode::new(
            Arc::new(BlockingScanProbe {
                entered: Arc::clone(&self.entered),
                release: Arc::clone(&self.release),
            }),
            Arc::new(NotifyDriver {
                on_exec: Arc::new(Notify::new()),
            }),
        );
        // Hold `slot` inside the capture guard just like `MacosScreenCapture`.
        node.attach_capture_guard(Box::new((DropFlag(Arc::clone(&self.dropped)), slot)));
        Ok((Arc::new(node), DeployMode::Local))
    }
}

#[tokio::test]
async fn http_delete_session_during_active_task_drops_capture_guard_before_returning_200() {
    let dropped = Arc::new(AtomicBool::new(false));
    let scan_entered = Arc::new(Notify::new());
    let scan_release = Arc::new(Notify::new());
    let app = build_router(Arc::new(BlockingScanFactory {
        dropped: Arc::clone(&dropped),
        entered: Arc::clone(&scan_entered),
        release: Arc::clone(&scan_release),
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let create_resp = client
        .post(format!("http://{addr}/v1/sessions"))
        .json(&serde_json::json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "openai_compatible",
                "model": "mock-vlm",
                "base_url": "http://127.0.0.1:9999/v1",
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), reqwest::StatusCode::CREATED);
    let created: Value = create_resp.json().await.unwrap();
    let session_id = created["session_id"].as_str().unwrap().to_string();

    // Start an active `/scan` holding a cloned `Arc<SessionBrain>` (`strong_count >= 2`).
    let scan_client = client.clone();
    let scan_url = format!("http://{addr}/v1/sessions/{session_id}/scan");
    let scan_handle = tokio::spawn(async move { scan_client.get(scan_url).send().await.unwrap() });

    scan_entered.notified().await;
    assert!(!dropped.load(Ordering::SeqCst));

    // DELETE must shut down and drop `capture_guard` BEFORE returning 200 OK even while the
    // concurrent handler still holds `Arc<SessionBrain>`.
    let del_resp = client
        .delete(format!("http://{addr}/v1/sessions/{session_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
    assert!(
        dropped.load(Ordering::SeqCst),
        "DELETE /v1/sessions/{{id}} must drop capture guard before returning 200 even while Arc<SessionBrain> is held"
    );

    scan_release.notify_one();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), scan_handle).await;
    server.abort();
}

#[cfg(all(target_os = "macos", feature = "live-device"))]
#[tokio::test]
async fn live_macos_screencapturekit_captures_valid_png_frame_and_stops_cleanly() {
    use omni_cua_capture::MacosScreenCapture;
    use std::time::Duration;

    let (slot, mut rx) = LatestFrameSlot::new();
    let reader = slot.image_reader();
    let capture = MacosScreenCapture::start(slot, StreamConfig::default())
        .expect("live-device test requires macOS Screen Recording permission and awake display");

    tokio::time::timeout(Duration::from_secs(3), rx.changed())
        .await
        .expect("timed out waiting for first ScreenCaptureKit frame")
        .expect("capture channel closed unexpectedly");

    let pkt = rx.borrow().clone().expect("expected FramePacket");
    assert!(pkt.is_keyframe);
    assert!(pkt.width > 0 && pkt.width <= 1280);
    assert!(pkt.height > 0 && pkt.height <= 1280);

    let img = reader
        .image_for_seq(pkt.frame_seq)
        .expect("live captured frame must include encoded PNG");
    assert_eq!(img.mime_type, "image/png");
    let (pw, ph, _) = decode_png_rgb(&img.bytes);
    assert_eq!((pw, ph), (pkt.width, pkt.height));

    capture.stop();
    // A final frame can arrive while the PNG is decoded. Check the sender is already
    // gone before acknowledging that frame, then verify no further updates arrive.
    assert!(rx.has_changed().is_err(), "capture sender outlived stop");
    let last = rx.borrow_and_update().clone().expect("missing last frame");
    assert!(last.frame_seq >= pkt.frame_seq);
    eprintln!(
        "ScreenCaptureKit first={} last={}",
        pkt.frame_seq, last.frame_seq
    );
    let closed = tokio::time::timeout(Duration::from_secs(2), rx.changed())
        .await
        .expect("timed out waiting for channel closure after stop");
    assert!(closed.is_err(), "stopping capture must close FrameReceiver");
}

#[tokio::test]
async fn subscribed_threshold_controls_the_resident_reference() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 831, 1.0)),
        Arc::new(omni_cua_harness_tests::NoopDriver),
    );
    let mut p = BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), Default::default());
    let mut pixels = vec![255; 5120 * 831];
    let mut feed = |buf: &[u8], ts| p.process_bgra(buf, 1280, 831, 5120, ts).unwrap();
    assert!(slot.publish_captured(feed(&pixels, 0).unwrap()));
    let strict = StreamConfig {
        diff_threshold: 0.05,
        ..Default::default()
    };
    let rx = node.subscribe_frames(strict).await.unwrap();
    assert!(rx.borrow().as_ref().unwrap().is_keyframe);
    paint_bgra_rect(&mut pixels, 5120, 22..34, 22..34, [0; 3]);
    for ts in 1..=2 {
        assert!(feed(&pixels, ts).is_none());
    }
    paint_bgra_rect(&mut pixels, 5120, 0..1280, 82..124, [0; 3]);
    let end = feed(&pixels, 3).unwrap();
    assert_eq!(end.packet.changed_ratio, 129.0 / 2560.0);
    assert!(slot.publish_captured(end));
    assert_eq!(rx.borrow().as_ref().unwrap().frame_seq, 2);
    drop(rx);
    let next = node
        .subscribe_frames(StreamConfig::default())
        .await
        .unwrap();
    paint_bgra_rect(&mut pixels, 5120, 22..34, 22..34, [255; 3]);
    assert!(feed(&pixels, 4).is_none());
    assert!(slot.publish_captured(feed(&pixels, 5).unwrap()));
    assert_eq!(next.borrow().as_ref().unwrap().frame_seq, 3);
}

#[tokio::test]
async fn strict_task_can_start_from_a_preexisting_fine_image() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 831, 1.0)),
        Arc::new(omni_cua_harness_tests::NoopDriver),
    );
    let mut p = BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), Default::default());
    let mut buf = vec![255; 5120 * 831];
    assert!(slot.publish_captured(p.process_bgra(&buf, 1280, 831, 5120, 0).unwrap().unwrap()));
    paint_bgra_rect(&mut buf, 5120, 22..34, 22..34, [0; 3]);
    assert!(p.process_bgra(&buf, 1280, 831, 5120, 1).unwrap().is_none());
    let fine = p.process_bgra(&buf, 1280, 831, 5120, 2).unwrap().unwrap();
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(&fine.image.as_ref().unwrap().bytes);
    assert!(slot.publish_captured(fine));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/v1/chat/completions", post(mock_chat_completions))
        .with_state(MockOpenAiState {
            captured_requests: requests.clone(),
            turn_counter: Arc::new(AtomicUsize::new(1)),
        });
    run_screen_task(node, app, 0.05).await;
    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0]["messages"].to_string().contains(&encoded));
}

#[tokio::test]
async fn invalid_ratios_cannot_wake_static_pixels() {
    let (node, _slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(omni_cua_harness_tests::NoopDriver),
    );
    for invalid in [-1e-8, 1.1, f32::INFINITY, f32::NAN] {
        for cfg in [
            StreamConfig {
                diff_threshold: invalid,
                ..Default::default()
            },
            StreamConfig {
                keyframe_ratio_threshold: invalid,
                ..Default::default()
            },
        ] {
            assert!(node.subscribe_frames(cfg).await.is_err());
        }
    }
}

#[tokio::test]
async fn idle_capture_resumes_after_local_and_remote_subscription_drop() {
    use omni_cua_harness_tests::{FixedDeviceFactory, NoopDriver, spawn_router};
    use omni_cua_node_server::build_node_router;
    use omni_cua_runtime::RemoteDeviceNode;
    for remote in [false, true] {
        let (node, slot) = LocalDeviceNode::new(
            Arc::new(StaticScanner::macos(1280, 800, 1.0)),
            Arc::new(NoopDriver),
        );
        let local = Arc::new(node);
        let (url, server) = spawn_router(build_node_router(Arc::new(FixedDeviceFactory {
            device: local.clone(),
        })))
        .await
        .unwrap();
        let device: Arc<dyn DeviceNode> = if remote {
            Arc::new(
                RemoteDeviceNode::connect(&url, &DeviceEndpoint::LocalDesktop)
                    .await
                    .unwrap(),
            )
        } else {
            local
        };
        let mut p =
            BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), Default::default());
        let mut buf = vec![255; 5120 * 800];
        assert!(slot.publish_captured(p.process_bgra(&buf, 1280, 800, 5120, 0).unwrap().unwrap()));
        let mut strict = device
            .subscribe_frames(StreamConfig {
                diff_threshold: 0.05,
                ..Default::default()
            })
            .await
            .unwrap();
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            strict.wait_for(Option::is_some),
        )
        .await
        .unwrap()
        .unwrap()
        .clone()
        .unwrap();
        assert_eq!(first.frame_seq, 1);
        paint_bgra_rect(&mut buf, 5120, 0..160, 0..80, [0; 3]);
        assert!(p.process_bgra(&buf, 1280, 800, 5120, 1).unwrap().is_none());
        drop(strict);
        for ts in 2..62 {
            if let Some(image) = p.process_bgra(&buf, 1280, 800, 5120, ts).unwrap() {
                assert!(slot.publish_captured(image));
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(slot.latest().unwrap().frame_seq, 2, "remote={remote}");
        let mut next = device
            .subscribe_frames(StreamConfig::default())
            .await
            .unwrap();
        let image = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            next.wait_for(Option::is_some),
        )
        .await
        .unwrap()
        .unwrap()
        .clone()
        .unwrap();
        assert_eq!(image.frame_seq, 2);
        assert_eq!(image.changed_ratio, 32.0 / 2560.0);
        assert!(device.latest_frame_image(2).await.is_some());
        device.shutdown().await;
        server.abort();
    }
}

async fn run_screen_task(
    node: impl DeviceNode + 'static,
    app: Router,
    diff_threshold: f32,
) -> Vec<SseEvent> {
    let (url, server) = omni_cua_harness_tests::spawn_router(app).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(ModelConfig {
        provider: ModelProvider::OpenaiCompatible,
        model: "mock-vlm".into(),
        base_url: format!("{url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap();
    let brain = SessionBrain::new(
        "strict",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    let (tx, mut events) = mpsc::channel(32);
    let (_stop, cancel) = watch::channel(false);
    brain
        .run_task(
            TaskRequest {
                goal: "inspect screen".into(),
                max_steps: 1,
                timeout_ms: 1500,
                dry_run: true,
                max_stagnant_steps: 2,
                stream_config: StreamConfig {
                    diff_threshold,
                    ..Default::default()
                },
                context_mode: Default::default(),
            },
            tx,
            cancel,
        )
        .await;
    server.abort();
    let mut result = Vec::new();
    while let Some(event) = events.recv().await {
        result.push(event);
    }
    result
}

#[tokio::test]
async fn zero_threshold_repeated_images_do_not_invalidate_a_decision() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(omni_cua_harness_tests::NoopDriver),
    );
    let mut p = BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), Default::default());
    let buf = vec![255; 5120 * 800];
    assert!(slot.publish_captured(p.process_bgra(&buf, 1280, 800, 5120, 0).unwrap().unwrap()));
    let started = Arc::new(Notify::new());
    let reply = Arc::new(Notify::new());
    let handler = {
        let (start, ready) = (started.clone(), reply.clone());
        move |body: Json<Value>| async move {
            start.notify_one();
            ready.notified().await;
            mock_chat_completions(
                State(MockOpenAiState {
                    captured_requests: Default::default(),
                    turn_counter: Arc::new(AtomicUsize::new(1)),
                }),
                body,
            )
            .await
        }
    };
    let app = Router::new().route("/v1/chat/completions", post(handler));
    let run = tokio::spawn(run_screen_task(node, app, 0.0));
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    if let Some(sample) = p.process_bgra(&buf, 1280, 800, 5120, 1).unwrap() {
        assert!(slot.publish_captured(sample));
    }
    reply.notify_one();
    let events = run.await.unwrap();
    assert!(matches!(
        events.last(),
        Some(SseEvent::TaskCompleted { .. })
    ));
    assert_eq!(slot.latest().unwrap().frame_seq, 1);
}

#[tokio::test]
async fn zero_threshold_preserves_unread_change_and_reversion() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(omni_cua_harness_tests::NoopDriver),
    );
    let mut p = BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), Default::default());
    let rx = node
        .subscribe_frames(StreamConfig {
            diff_threshold: 0.0,
            ..Default::default()
        })
        .await
        .unwrap();
    let white = vec![255; 5120 * 800];
    let mut digit = white.clone();
    paint_bgra_rect(&mut digit, 5120, 22..34, 22..34, [0; 3]);
    for (n, image) in [&white, &digit, &white].into_iter().enumerate() {
        for ts in 0..4 {
            if let Some(frame) = p
                .process_bgra(image, 1280, 800, 5120, (4 * n + ts) as u64)
                .unwrap()
            {
                assert!(slot.publish_captured(frame));
            }
        }
        let last = rx.borrow().clone().unwrap();
        assert_eq!(last.frame_seq, n as u64 + 1);
        assert!(last.changed_ratio > 0.0);
    }
}

#[tokio::test]
async fn subscription_cannot_split_reference_commit_from_publication() {
    use std::time::Duration;
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 831, 1.0)),
        Arc::new(omni_cua_harness_tests::NoopDriver),
    );
    let mut p = BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), Default::default());
    let mut pixels = vec![255; 5120 * 831];
    assert!(
        slot.publish_captured(
            p.process_bgra(&pixels, 1280, 831, 5120, 0)
                .unwrap()
                .unwrap()
        )
    );
    paint_bgra_rect(&mut pixels, 5120, 22..34, 22..34, [0; 3]);
    assert!(
        p.process_bgra(&pixels, 1280, 831, 5120, 1)
            .unwrap()
            .is_none()
    );
    let (ready, staged) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let producer = tokio::task::spawn_blocking(move || {
        slot.capture_and_publish(|| {
            let b = p.process_bgra(&pixels, 1280, 831, 5120, 2)?;
            assert!(b.is_some());
            ready.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(b)
        })
        .unwrap();
        (p, slot, pixels)
    });
    staged.await.unwrap();
    let sub = node.subscribe_frames(StreamConfig {
        diff_threshold: 0.05,
        ..Default::default()
    });
    tokio::pin!(sub);
    let early = tokio::time::timeout(Duration::from_millis(15), &mut sub).await;
    release.send(()).unwrap();
    let (mut p, slot, mut pixels) = producer.await.unwrap();
    assert!(early.is_err(), "subscription saw A while B was staged");
    let rx = sub.await.unwrap();
    assert_eq!(rx.borrow().as_ref().unwrap().frame_seq, 2);
    assert!(node.latest_frame_image(2).await.is_some());
    paint_bgra_rect(&mut pixels, 5120, 0..1280, 82..124, [0; 3]);
    assert!(
        p.process_bgra(&pixels, 1280, 831, 5120, 3)
            .unwrap()
            .is_none()
    );
    paint_bgra_rect(&mut pixels, 5120, 0..20, 124..146, [0; 3]);
    assert!(
        slot.publish_captured(
            p.process_bgra(&pixels, 1280, 831, 5120, 4)
                .unwrap()
                .unwrap()
        )
    );
    assert_eq!(rx.borrow().as_ref().unwrap().frame_seq, 3);
}

#[tokio::test]
async fn e2e_14_bound_stream_samples_once_after_input_even_below_diff_threshold() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 1.0)),
        Arc::new(omni_cua_harness_tests::NoopDriver),
    );
    let mut p = BgraFrameProcessor::for_slot(&slot, StreamConfig::default(), Default::default());
    let mut pixels = vec![255; 5120 * 800];
    let mut sample = |pixels: &[u8], t| p.process_bgra(pixels, 1280, 800, 5120, t).unwrap();
    let _rx = node
        .subscribe_frames(StreamConfig::default())
        .await
        .unwrap();
    let first = sample(&pixels, 0).unwrap();
    let first_bytes = first.image.as_ref().unwrap().bytes.clone();
    assert!(slot.publish_captured(first));
    assert!(sample(&pixels, 1).is_none());
    for seq in 2..=3 {
        node.execute_atoms(vec![AtomOp::TextInput { text: "a".into() }])
            .await
            .unwrap();
        assert!(sample(&pixels, 2).is_none());
        if seq == 3 {
            pixels[0] = 0;
        }
        tokio::time::sleep(std::time::Duration::from_millis(105)).await;
        let observation = sample(&pixels, seq * 200).expect("post-action sample");
        assert!(!observation.packet.is_keyframe);
        assert_eq!(observation.packet.frame_seq, seq);
        assert_eq!(observation.packet.changed_ratio, 0.0);
        assert!(slot.publish_captured(observation));
        let image = node.latest_frame_image(seq).await.unwrap();
        assert_eq!(image.bytes == first_bytes, seq == 2);
        assert!(sample(&pixels, seq * 200 + 1).is_none());
    }
}
