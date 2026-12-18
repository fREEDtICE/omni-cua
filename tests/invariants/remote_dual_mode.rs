use async_trait::async_trait;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use futures_util::StreamExt;
use omni_cua_action::scanner::ScanError;
use omni_cua_action::{ActionDriver, ActionExecError, AtomComposer, SystemScanner};
use omni_cua_capture::BgraFrameProcessor;
use omni_cua_node_server::build_node_router;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, DeployMode, DeviceEndpoint, DeviceProfile, DisplayInfo, KeyCode,
    NormalizedCoord, OpenTarget, PointerButton, Rotation, ScanRequest, ScanResult, SseEvent,
    StreamConfig, TargetOs,
};
use omni_cua_runtime::{
    DeviceFactory, DeviceFactoryError, DeviceNode, LocalDeviceNode, build_router,
};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::Notify;

async fn spawn_axum(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

fn make_bgra(width: u32, height: u32, bgr: [u8; 3]) -> (Vec<u8>, usize) {
    let w = usize::try_from(width).unwrap();
    let h = usize::try_from(height).unwrap();
    let stride = w * 4;
    let mut buf = vec![0u8; stride * h];
    for px in buf.chunks_exact_mut(4) {
        px[0] = bgr[0];
        px[1] = bgr[1];
        px[2] = bgr[2];
        px[3] = 0xFF;
    }
    (buf, stride)
}

#[derive(Debug)]
struct ParityScanner;

#[async_trait]
impl SystemScanner for ParityScanner {
    async fn scan(&self, _req: &ScanRequest) -> Result<ScanResult, ScanError> {
        Ok(ScanResult {
            profile: DeviceProfile {
                os: TargetOs::Macos,
                display: DisplayInfo {
                    origin: [0, 0],
                    logical_size: [1440, 900],
                    physical_size: [2880, 1800],
                    scale_factor: 2.0,
                    rotation: Rotation::Deg0,
                },
                default_browser: None,
                foreground: None,
                installed_apps: vec![],
            },
        })
    }
}

#[derive(Debug, Default)]
struct ParityDriver {
    executed: Mutex<Vec<AtomOp>>,
    on_batch_done: Arc<Notify>,
}

#[async_trait]
impl ActionDriver for ParityDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        if let AtomOp::OsOpen {
            target: OpenTarget::AppId(name),
        } = op
            && name == "nonexistent-app"
        {
            self.on_batch_done.notify_one();
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::AppNotFound,
                message: format!("app '{name}' not installed"),
            });
        }
        self.executed.lock().unwrap().push(op.clone());
        if matches!(op, AtomOp::KeyUp { .. } | AtomOp::PointerUp { .. }) {
            self.on_batch_done.notify_one();
        }
        Ok(None)
    }
}

struct SharedDeviceFactory {
    device: Arc<dyn DeviceNode>,
}

#[async_trait]
impl DeviceFactory for SharedDeviceFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        Ok((Arc::clone(&self.device), DeployMode::Local))
    }
}

#[derive(Clone)]
struct ScriptedModelState {
    requests: Arc<Mutex<Vec<Value>>>,
    turn: Arc<AtomicUsize>,
    drag_paste_json: String,
}

async fn scripted_completions(
    State(state): State<ScriptedModelState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.requests.lock().unwrap().push(body);
    let idx = state.turn.fetch_add(1, Ordering::SeqCst);
    let line = match idx {
        0 => serde_json::to_string(&AtomOp::OsOpen {
            target: OpenTarget::AppId("nonexistent-app".to_string()),
        })
        .unwrap(),
        1 => state.drag_paste_json.clone(),
        _ => r#"{"done":true,"summary":"dual-mode parity verified"}"#.to_string(),
    };
    let chunk = serde_json::json!({
        "choices": [{ "delta": { "content": format!("{line}\n") } }]
    });
    let payload = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        payload,
    )
}

async fn collect_sse_events(resp: reqwest::Response) -> Vec<SseEvent> {
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut events = Vec::new();
    while let Some(chunk) = stream.next().await {
        buf.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim().to_string();
            buf.drain(..=pos);
            if let Some(data) = line.strip_prefix("data:") {
                let trimmed = data.trim();
                if !trimmed.is_empty() {
                    events.push(serde_json::from_str::<SseEvent>(trimmed).unwrap());
                }
            }
        }
    }
    events
}

struct ModeRunResult {
    deploy_mode: DeployMode,
    events: Vec<SseEvent>,
    model_requests: Vec<Value>,
    executed_ops: Vec<AtomOp>,
    clean_state: bool,
}

async fn run_dual_mode_scenario(remote: bool) -> ModeRunResult {
    let driver = Arc::new(ParityDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(ParityScanner), Arc::clone(&driver));
    let node = Arc::new(node);
    let slot = Arc::new(slot);

    let mut drag_and_paste = AtomComposer::drag(
        (
            NormalizedCoord::new(0.2).unwrap(),
            NormalizedCoord::new(0.5).unwrap(),
        ),
        (
            NormalizedCoord::new(0.8).unwrap(),
            NormalizedCoord::new(0.5).unwrap(),
        ),
        80,
        PointerButton::Left,
    );
    drag_and_paste.extend(AtomComposer::paste_text("你好 omni-cua"));
    let drag_paste_json = serde_json::json!({ "atoms": drag_and_paste }).to_string();

    let model_state = ScriptedModelState {
        requests: Arc::new(Mutex::new(Vec::new())),
        turn: Arc::new(AtomicUsize::new(0)),
        drag_paste_json,
    };
    let (model_url, model_srv) = spawn_axum(
        Router::new()
            .route("/v1/chat/completions", post(scripted_completions))
            .with_state(model_state.clone()),
    )
    .await;

    let mut proc = BgraFrameProcessor::new(StreamConfig::default());
    let (b1, s1) = make_bgra(320, 200, [20, 40, 60]);
    let cap1 = proc.process_bgra(&b1, 320, 200, s1, 10).unwrap().unwrap();
    let (b2, s2) = make_bgra(320, 200, [100, 140, 180]);
    let cap2 = proc.process_bgra(&b2, 320, 200, s2, 100).unwrap().unwrap();
    let (b3, s3) = make_bgra(320, 200, [200, 220, 240]);
    let cap3 = proc.process_bgra(&b3, 320, 200, s3, 200).unwrap().unwrap();
    assert!(slot.publish_captured(cap1));

    let (node_url_opt, node_srv_opt) = if remote {
        let (url, srv) = spawn_axum(build_node_router(Arc::new(SharedDeviceFactory {
            device: Arc::clone(&node) as Arc<dyn DeviceNode>,
        })))
        .await;
        (Some(url), Some(srv))
    } else {
        (None, None)
    };

    let (api_url, api_srv) = spawn_axum(build_router(Arc::new(SharedDeviceFactory {
        device: Arc::clone(&node) as Arc<dyn DeviceNode>,
    })))
    .await;

    let client = reqwest::Client::new();
    let mut create_body = serde_json::json!({
        "model": {
            "provider": "openai_compatible",
            "model": "mock-vlm",
            "base_url": format!("{model_url}/v1"),
            "coord_space": "normalized_1000",
            "image_max_long_edge": 1280,
            "stream": true
        }
    });
    if let Some(ref node_url) = node_url_opt {
        create_body["remote_node_url"] = Value::String(node_url.clone());
    } else {
        create_body["endpoint"] = serde_json::json!({ "kind": "local_desktop" });
    }

    let create_resp = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&create_body)
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), reqwest::StatusCode::CREATED);
    let created: Value = create_resp.json().await.unwrap();
    let session_id = created["session_id"].as_str().unwrap().to_string();
    let deploy_mode: DeployMode = serde_json::from_value(created["deploy_mode"].clone()).unwrap();

    let notify = Arc::clone(&driver.on_batch_done);
    let slot_bg = Arc::clone(&slot);
    let feeder = tokio::spawn(async move {
        notify.notified().await;
        let _ = slot_bg.publish_captured(cap2);
        notify.notified().await;
        let _ = slot_bg.publish_captured(cap3);
    });

    let task_resp = client
        .post(format!("{api_url}/v1/sessions/{session_id}/tasks"))
        .json(&serde_json::json!({
            "goal": "recover app_not_found then drag slider and paste CJK",
            "max_steps": 6,
            "timeout_ms": 10000
        }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(task_resp).await;
    feeder.await.unwrap();

    let del_resp = client
        .delete(format!("{api_url}/v1/sessions/{session_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);

    api_srv.abort();
    if let Some(srv) = node_srv_opt {
        srv.abort();
    }
    model_srv.abort();

    let clean_state = node.is_action_state_clean().await;
    let model_requests = model_state.requests.lock().unwrap().clone();
    let executed_ops = driver.executed.lock().unwrap().clone();
    ModeRunResult {
        deploy_mode,
        events,
        model_requests,
        executed_ops,
        clean_state,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_16_local_and_remote_device_node_produce_equivalent_sse_and_multimodal_outputs() {
    let local = run_dual_mode_scenario(false).await;
    let remote = run_dual_mode_scenario(true).await;

    assert_eq!(local.deploy_mode, DeployMode::Local);
    assert_eq!(remote.deploy_mode, DeployMode::Remote);
    assert!(local.clean_state && remote.clean_state);
    assert_eq!(local.executed_ops, remote.executed_ops);
    assert!(
        remote.executed_ops.len() >= 10,
        "expected full drag + paste batch over single remote RTT"
    );

    assert!(matches!(
        local.events.first(),
        Some(SseEvent::SessionReady {
            deploy_mode: DeployMode::Local,
            ..
        })
    ));
    assert!(matches!(
        remote.events.first(),
        Some(SseEvent::SessionReady {
            deploy_mode: DeployMode::Remote,
            ..
        })
    ));
    assert!(matches!(
        local.events.last(),
        Some(SseEvent::TaskCompleted { .. })
    ));
    assert!(matches!(
        remote.events.last(),
        Some(SseEvent::TaskCompleted { .. })
    ));

    // Verify APP_NOT_FOUND receipt parity in both local and remote modes.
    let has_app_not_found = |events: &[SseEvent]| {
        events.iter().any(|ev| match ev {
            SseEvent::ActionExecuted { receipts, .. } => receipts
                .iter()
                .any(|r| r.error_code == Some(AtomErrorCode::AppNotFound)),
            _ => false,
        })
    };
    assert!(has_app_not_found(&local.events));
    assert!(has_app_not_found(&remote.events));

    // Verify exact byte-for-byte PNG image & L2 prefix parity between local and remote.
    assert_eq!(local.model_requests.len(), 3);
    assert_eq!(remote.model_requests.len(), 3);
    assert_eq!(
        local.model_requests[0]["messages"][0],
        remote.model_requests[0]["messages"][0]
    );
    let extract_png = |req: &Value| -> Vec<u8> {
        let msgs = req["messages"].as_array().unwrap();
        let parts = msgs.last().unwrap()["content"].as_array().unwrap();
        let url = parts[1]["image_url"]["url"].as_str().unwrap();
        let b64 = url.strip_prefix("data:image/png;base64,").unwrap();
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap()
    };
    for turn in 0..3 {
        assert_eq!(
            extract_png(&local.model_requests[turn]),
            extract_png(&remote.model_requests[turn]),
            "PNG frame bytes diverged between Local and Remote at turn {turn}"
        );
    }
}

#[derive(Debug, Default)]
struct HoldNotifyDriver {
    log: Mutex<Vec<AtomOp>>,
    entered_pointer_down: Arc<Notify>,
}

#[async_trait]
impl ActionDriver for HoldNotifyDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        self.log.lock().unwrap().push(op.clone());
        if matches!(op, AtomOp::PointerDown { .. }) {
            self.entered_pointer_down.notify_one();
        }
        Ok(None)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_13_e2e_17_remote_emergency_stop_interrupts_in_flight_drag_and_releases_keys() {
    let driver = Arc::new(HoldNotifyDriver::default());
    let (node, _slot) = LocalDeviceNode::new(Arc::new(ParityScanner), Arc::clone(&driver));
    let node = Arc::new(node);

    let (node_url, node_srv) = spawn_axum(build_node_router(Arc::new(SharedDeviceFactory {
        device: Arc::clone(&node) as Arc<dyn DeviceNode>,
    })))
    .await;
    let (api_url, api_srv) = spawn_axum(build_router(Arc::new(SharedDeviceFactory {
        device: Arc::clone(&node) as Arc<dyn DeviceNode>,
    })))
    .await;

    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&serde_json::json!({
            "remote_node_url": node_url,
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
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_string();

    let entered = Arc::clone(&driver.entered_pointer_down);
    let atoms_client = client.clone();
    let atoms_url = format!("{api_url}/v1/sessions/{sid}/atoms");
    let atoms_handle = tokio::spawn(async move {
        atoms_client
            .post(atoms_url)
            .json(&serde_json::json!({
                "atoms": [
                    { "op": "key_down", "key": "shift" },
                    { "op": "pointer_down", "button": "left", "pointer_id": 0 },
                    { "op": "sleep", "ms": 60000 },
                    { "op": "pointer_up", "button": "left", "pointer_id": 0 },
                    { "op": "key_up", "key": "shift" }
                ]
            }))
            .send()
            .await
            .unwrap()
    });

    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    let stop_started = Instant::now();
    let stop_resp = client
        .post(format!("{api_url}/v1/sessions/{sid}/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), reqwest::StatusCode::OK);
    let atoms_resp = tokio::time::timeout(Duration::from_secs(2), atoms_handle)
        .await
        .unwrap()
        .unwrap();
    let stop_elapsed = stop_started.elapsed();
    assert_eq!(atoms_resp.status(), reqwest::StatusCode::CONFLICT);
    assert!(
        stop_elapsed < Duration::from_millis(250),
        "remote emergency_stop took too long: {stop_elapsed:?}"
    );
    assert!(node.is_action_state_clean().await);
    let log = driver.log.lock().unwrap().clone();
    assert!(log.contains(&AtomOp::PointerUp {
        button: PointerButton::Left,
        pointer_id: 0,
    }));
    assert!(log.contains(&AtomOp::KeyUp {
        key: KeyCode::Shift,
    }));

    let _ = client
        .delete(format!("{api_url}/v1/sessions/{sid}"))
        .send()
        .await;
    api_srv.abort();
    node_srv.abort();
}

#[derive(Debug)]
struct GuardProbe(Arc<AtomicBool>);

impl Drop for GuardProbe {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct GuardedNodeFactory {
    dropped: Arc<AtomicBool>,
}

#[async_trait]
impl DeviceFactory for GuardedNodeFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        let (node, slot) =
            LocalDeviceNode::new(Arc::new(ParityScanner), Arc::new(ParityDriver::default()));
        node.attach_capture_guard(Box::new((GuardProbe(Arc::clone(&self.dropped)), slot)));
        Ok((Arc::new(node), DeployMode::Local))
    }
}

#[tokio::test]
async fn remote_delete_session_shuts_down_remote_capture_guard_before_200() {
    let dropped = Arc::new(AtomicBool::new(false));
    let (node_url, node_srv) = spawn_axum(build_node_router(Arc::new(GuardedNodeFactory {
        dropped: Arc::clone(&dropped),
    })))
    .await;
    let (api_url, api_srv) = spawn_axum(build_router(Arc::new(GuardedNodeFactory {
        dropped: Arc::new(AtomicBool::new(false)),
    })))
    .await;

    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&serde_json::json!({
            "remote_node_url": node_url,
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
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap();
    assert!(!dropped.load(Ordering::SeqCst));

    let del_resp = client
        .delete(format!("{api_url}/v1/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
    assert!(
        dropped.load(Ordering::SeqCst),
        "DELETE /v1/sessions/{{id}} must shut down remote node's capture guard before returning 200"
    );

    api_srv.abort();
    node_srv.abort();
}

#[cfg(all(target_os = "macos", feature = "live-device"))]
mod macos_real_remote {
    use super::*;
    use omni_cua_action::{MacosActionDriver, MacosSystemScanner};
    use omni_cua_capture::BgraFrameProcessor;
    use omni_cua_runtime::{NativeDesktopDeviceFactory, RemoteDeviceNode};

    struct RealMacosNoCaptureFactory;

    #[async_trait]
    impl DeviceFactory for RealMacosNoCaptureFactory {
        async fn create_device(
            &self,
            _endpoint: &DeviceEndpoint,
        ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
            let scanner = Arc::new(MacosSystemScanner::new());
            let displays =
                scanner
                    .list_displays()
                    .map_err(|err| DeviceFactoryError::Unavailable {
                        code: AtomErrorCode::DeviceDisconnected,
                        message: err.to_string(),
                    })?;
            let primary = displays
                .iter()
                .find(|d| d.origin == [0, 0])
                .cloned()
                .or_else(|| displays.into_iter().next())
                .ok_or_else(|| DeviceFactoryError::Unavailable {
                    code: AtomErrorCode::DeviceDisconnected,
                    message: "no active macOS display available".to_string(),
                })?;
            let driver = Arc::new(MacosActionDriver::new(primary).map_err(|err| {
                DeviceFactoryError::Unavailable {
                    code: AtomErrorCode::InternalError,
                    message: err.to_string(),
                }
            })?);
            let (node, slot) = LocalDeviceNode::new(scanner, driver);
            let mut proc = BgraFrameProcessor::new(StreamConfig::default());
            let (bgra, stride) = make_bgra(64, 40, [40, 80, 120]);
            if let Ok(Some(cap)) = proc.process_bgra(&bgra, 64, 40, stride, 1) {
                let _ = slot.publish_captured(cap);
            }
            node.attach_capture_guard(Box::new(slot));
            Ok((Arc::new(node), DeployMode::Local))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_macos_remote_node_server_real_scanner_and_clipboard_roundtrip() {
        let (node_url, node_srv) =
            spawn_axum(build_node_router(Arc::new(RealMacosNoCaptureFactory))).await;
        let (api_url, api_srv) =
            spawn_axum(build_router(Arc::new(NativeDesktopDeviceFactory))).await;

        let client = reqwest::Client::new();
        let create_resp = client
            .post(format!("{api_url}/v1/sessions"))
            .json(&serde_json::json!({
                "remote_node_url": node_url,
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
        assert_eq!(created["deploy_mode"], "remote");
        let sid = created["session_id"].as_str().unwrap();

        // 1. Real macOS SystemScanner over real TCP remote boundary.
        let scan_resp = client
            .get(format!("{api_url}/v1/sessions/{sid}/scan"))
            .send()
            .await
            .unwrap();
        assert_eq!(scan_resp.status(), reqwest::StatusCode::OK);
        let scan_json: Value = scan_resp.json().await.unwrap();
        assert_eq!(scan_json["profile"]["os"], "macos");
        assert!(
            scan_json["profile"]["display"]["logical_size"][0]
                .as_u64()
                .unwrap()
                > 0
        );
        assert!(
            !scan_json["profile"]["installed_apps"]
                .as_array()
                .unwrap()
                .is_empty(),
            "real MacosSystemScanner must discover installed macOS apps over remote node"
        );

        // 2. Real macOS pbcopy/pbpaste clipboard roundtrip over remote node (restoring prior value).
        let read_prior_resp = client
            .post(format!("{api_url}/v1/sessions/{sid}/atoms"))
            .json(&serde_json::json!({ "atoms": [{ "op": "clipboard_get" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(read_prior_resp.status(), reqwest::StatusCode::OK);
        let read_prior: Value = read_prior_resp.json().await.unwrap();
        let prior_text = read_prior["receipts"][0]["clipboard_text"]
            .as_str()
            .unwrap_or("")
            .to_string();

        let probe_text = "omni-cua-远端真机测试-🚀";
        let rw_resp = client
            .post(format!("{api_url}/v1/sessions/{sid}/atoms"))
            .json(&serde_json::json!({
                "atoms": [
                    { "op": "clipboard_set", "text": probe_text },
                    { "op": "clipboard_get" }
                ]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(rw_resp.status(), reqwest::StatusCode::OK);
        let rw_json: Value = rw_resp.json().await.unwrap();
        assert_eq!(rw_json["receipts"][1]["clipboard_text"], probe_text);

        // Restore original clipboard content cleanly.
        let _ = client
            .post(format!("{api_url}/v1/sessions/{sid}/atoms"))
            .json(&serde_json::json!({
                "atoms": [{ "op": "clipboard_set", "text": prior_text }]
            }))
            .send()
            .await;

        // 3. Real macOS APP_NOT_FOUND propagation over remote TCP boundary.
        let bad_open = client
            .post(format!("{api_url}/v1/sessions/{sid}/atoms"))
            .json(&serde_json::json!({
                "atoms": [{ "op": "os_open", "target": { "kind": "app_id", "value": "com.nonexistent.omni-cua-remote-xyz" } }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_open.status(), reqwest::StatusCode::NOT_FOUND);
        let bad_json: Value = bad_open.json().await.unwrap();
        assert_eq!(bad_json["error_code"], "APP_NOT_FOUND");

        let del_resp = client
            .delete(format!("{api_url}/v1/sessions/{sid}"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_resp.status(), reqwest::StatusCode::OK);

        api_srv.abort();
        node_srv.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_macos_remote_node_server_real_screencapturekit_session() {
        let (node_url, node_srv) =
            spawn_axum(build_node_router(Arc::new(NativeDesktopDeviceFactory))).await;

        let remote = RemoteDeviceNode::connect(&node_url, &DeviceEndpoint::LocalDesktop)
            .await
            .expect(
                "live-device ScreenCaptureKit remote test requires macOS Screen Recording permission",
            );
        let mut rx = remote
            .subscribe_frames(StreamConfig::default())
            .await
            .expect("subscribe remote frames");
        tokio::time::timeout(Duration::from_secs(3), rx.changed())
            .await
            .expect("timed out waiting for remote ScreenCaptureKit frame")
            .expect("remote frame stream closed unexpectedly");
        let pkt = rx.borrow().clone().expect("expected FramePacket");
        let img = remote
            .latest_frame_image(pkt.frame_seq)
            .await
            .expect("remote frame must carry PNG bytes");
        assert_eq!(img.mime_type, "image/png");
        assert!(img.bytes.starts_with(&[0x89, b'P', b'N', b'G']));

        remote.shutdown().await;
        node_srv.abort();
    }
}
