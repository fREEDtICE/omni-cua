use async_trait::async_trait;
use axum::Router;
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use omni_cua_action::{ActionDriver, ActionExecError};
use omni_cua_capture::LatestFrameSlot;
use omni_cua_harness_tests::{
    FixedDeviceFactory as SingleDeviceFactory, StaticScanner, keyframe_packet, read_sse_events,
    spawn_router as spawn_router_with_handle,
};
use omni_cua_model::{ModelTransport, OpenAiCompatibleTransport};
use omni_cua_protocol::{
    AtomOp, CoordSpace, DeployMode, DeviceEndpoint, DisplayInfo, FramePacket, KeyCode, ModelConfig,
    ModelProvider, PointerButton, SseEvent,
};
use omni_cua_runtime::{
    DeviceNode, DeviceNodeError, LocalDeviceNode, RemoteDeviceNode, SessionBrain, TaskRequest,
    build_router,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;

#[derive(Debug, Default)]
struct HoldTrackingDriver {
    log: Mutex<Vec<AtomOp>>,
    last_release: Mutex<Option<Instant>>,
    close_on_down: Mutex<Option<LatestFrameSlot>>,
    released: Notify,
    entered_pointer_down: Arc<Notify>,
}

#[async_trait]
impl ActionDriver for HoldTrackingDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        self.log.lock().unwrap().push(op.clone());
        if matches!(op, AtomOp::KeyUp { .. } | AtomOp::PointerUp { .. }) {
            *self.last_release.lock().unwrap() = Some(Instant::now());
            self.released.notify_one();
        }
        if matches!(op, AtomOp::PointerDown { .. } | AtomOp::KeyDown { .. }) {
            drop(self.close_on_down.lock().unwrap().take());
            // `notify_one` stores a permit so callers awaiting `notified()` after `send().await`
            // never miss the wakeup under CI thread scheduling.
            self.entered_pointer_down.notify_one();
        }
        Ok(None)
    }
}

async fn spawn_router(router: Router) -> String {
    spawn_router_with_handle(router).await.unwrap().0
}

fn keyframe() -> FramePacket {
    keyframe_packet(1, 1280, 800)
}

async fn collect_sse_raw_and_events(resp: reqwest::Response) -> (String, Vec<SseEvent>) {
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let (raw, pairs) = read_sse_events(resp).await.unwrap();
    (raw, pairs.into_iter().map(|(_, ev)| ev).collect())
}

async fn create_session(api_url: &str, model: ModelConfig) -> String {
    let resp = reqwest::Client::new()
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "endpoint": DeviceEndpoint::LocalDesktop,
            "model": model,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let body: Value = resp.json().await.unwrap();
    body["session_id"].as_str().unwrap().to_string()
}

fn delta_event(content: &str) -> Event {
    Event::default().data(json!({"choices": [{"delta": {"content": content}}]}).to_string())
}

type TrackingNode = LocalDeviceNode<StaticScanner, HoldTrackingDriver>;
const DOWN: AtomOp = AtomOp::KeyDown {
    key: KeyCode::Shift,
};
const UP: AtomOp = AtomOp::KeyUp {
    key: KeyCode::Shift,
};
const LIMIT: Duration = Duration::from_secs(2);

fn tracking_device() -> (Arc<HoldTrackingDriver>, Arc<TrackingNode>, LatestFrameSlot) {
    let driver = Arc::new(HoldTrackingDriver::default());
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1512, 982, 2.0)),
        driver.clone(),
    );
    slot.publish(keyframe());
    (driver, Arc::new(node), slot)
}

impl HoldTrackingDriver {
    fn assert_prompt_release(&self, at: Instant) {
        let released = self.last_release.lock().unwrap().unwrap();
        assert!(
            released >= at && released.duration_since(at) < Duration::from_millis(50),
            "release at {released:?}, lost at {at:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_15_video_loss_releases_held_key_and_pointer_under_50ms() {
    let (driver, node, slot) = tracking_device();
    let request = json!({"goal":"hold shift and drag","timeout_ms":4500});
    let (_, stream) = start_drag(node.clone(), request).await;
    tokio::time::timeout(LIMIT, async {
        while driver.log.lock().unwrap().len() < 2 {
            driver.entered_pointer_down.notified().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(driver.log.lock().unwrap().len(), 2);
    let at = Instant::now();
    drop(slot);
    let (_, events) = tokio::time::timeout(LIMIT, stream).await.unwrap().unwrap();
    assert_disconnected(events.last());
    assert!(node.is_action_state_clean().await);
    driver.assert_prompt_release(at);
    let log = driver.log.lock().unwrap();
    assert!(log.contains(&AtomOp::PointerUp {
        button: PointerButton::Left,
        pointer_id: 0
    }));
    assert!(log.contains(&UP));
}

fn assert_disconnected(event: Option<&SseEvent>) {
    assert!(matches!(
        event,
        Some(SseEvent::TaskFailed {
            error_code: Some(omni_cua_protocol::AtomErrorCode::DeviceDisconnected),
            ..
        })
    ));
}

#[tokio::test]
async fn e2e_15_video_race_full_sdk_queue_must_not_delay_release_or_model_abort() {
    sdk_video_race(false, DeployMode::Local).await;
}

#[tokio::test]
async fn e2e_15_video_race_between_synchronous_atoms_skips_input_but_releases_key() {
    sdk_video_race(true, DeployMode::Local).await;
}

#[tokio::test]
async fn e2e_15_video_remote_task_stops_between_synchronous_atoms() {
    sdk_video_race(true, DeployMode::Remote).await;
}

async fn remote_device(device: Arc<dyn DeviceNode>) -> RemoteDeviceNode {
    let url = spawn_router(omni_cua_node_server::build_node_router(Arc::new(
        SingleDeviceFactory { device },
    )))
    .await;
    RemoteDeviceNode::connect(&url, &DeviceEndpoint::LocalDesktop)
        .await
        .unwrap()
}

async fn subscribe_remote(
    node: Arc<TrackingNode>,
) -> (RemoteDeviceNode, omni_cua_runtime::FrameReceiver) {
    let remote = remote_device(node).await;
    let mut frames = remote.subscribe_frames(Default::default()).await.unwrap();
    tokio::time::timeout(LIMIT, frames.wait_for(Option::is_some))
        .await
        .unwrap()
        .unwrap();
    (remote, frames)
}

#[tokio::test]
async fn e2e_15_video_remote_node_stops_without_a_client_stop_round_trip() {
    let (driver, node, slot) = tracking_device();
    let (remote, _frames) = subscribe_remote(node.clone()).await;
    *driver.close_on_down.lock().unwrap() = Some(slot);
    let late = AtomOp::TextInput {
        text: "late".into(),
    };
    for batch in [vec![DOWN, late.clone(), UP], vec![late]] {
        let result = remote.execute_atoms(batch).await;
        assert_eq!(*driver.log.lock().unwrap(), [DOWN, UP]);
        assert!(matches!(
            result,
            Err(DeviceNodeError::Disconnected {
                code: omni_cua_protocol::AtomErrorCode::DeviceDisconnected,
                ..
            })
        ));
        assert!(node.is_action_state_clean().await);
    }
}

#[tokio::test]
async fn e2e_15_video_remote_loss_releases_held_input_before_client_stop() {
    for in_flight in [false, true] {
        let (driver, node, slot) = tracking_device();
        let (remote, _frames) = subscribe_remote(node.clone()).await;
        let disconnect = async {
            driver.entered_pointer_down.notified().await;
            let at = Instant::now();
            drop(slot);
            driver.released.notified().await;
            driver.assert_prompt_release(at);
        };
        tokio::time::timeout(LIMIT, async {
            if in_flight {
                let batch = vec![DOWN, AtomOp::Sleep { ms: 60000 }];
                let (result, ()) = tokio::join!(remote.execute_atoms(batch), disconnect);
                assert!(matches!(result, Err(DeviceNodeError::Disconnected { .. })));
            } else {
                remote.execute_atoms(vec![DOWN]).await.unwrap();
                disconnect.await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*driver.log.lock().unwrap(), [DOWN, UP]);
        assert!(node.is_action_state_clean().await);
    }
}

#[tokio::test]
async fn e2e_15_video_not_required_for_standalone_atoms() {
    let (driver, node, slot) = tracking_device();
    drop(slot);
    node.execute_atoms(vec![DOWN, UP]).await.unwrap();
    assert_eq!(*driver.log.lock().unwrap(), [DOWN, UP]);
    assert!(node.is_action_state_clean().await);
}

async fn sdk_video_race(mid_batch: bool, mode: DeployMode) {
    let (driver, node, slot) = tracking_device();
    let mut slot = Some(slot);
    if mid_batch {
        *driver.close_on_down.lock().unwrap() = slot.take();
    }
    let closed = Arc::new(Notify::new());
    let notify = closed.clone();
    let model = spawn_router(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let notify = notify.clone();
            async move {
                let down = json!({"op":"key_down","key":"shift"});
                let action = if mid_batch {
                    json!({"atoms":[down, {"op":"text_input","text":"late"}, {"op":"key_up","key":"shift"}]})
                } else {
                    down
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(1);
                tx.send(Ok(delta_event(&action.to_string()))).await.unwrap();
                tokio::spawn(async move {
                    tx.closed().await;
                    notify.notify_one();
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    )).await;
    let transport = OpenAiCompatibleTransport::new(test_model(&model)).unwrap();
    let device: Arc<dyn DeviceNode> = match mode {
        DeployMode::Local => node.clone(),
        DeployMode::Remote => Arc::new(remote_device(node.clone()).await),
    };
    let brain = SessionBrain::new("race", mode, device, Arc::new(transport));
    let (tx, mut events) = mpsc::channel(if mid_batch { 8 } else { 1 });
    let (_cancel, cancel) = tokio::sync::watch::channel(false);
    let req = serde_json::from_value(json!({"goal":"hold shift","timeout_ms":4500})).unwrap();
    let task = tokio::spawn(async move { brain.run_task(req, tx, cancel).await });
    assert!(matches!(
        events.recv().await,
        Some(SseEvent::SessionReady { .. })
    ));
    assert!(matches!(
        events.recv().await,
        Some(SseEvent::FrameDelta { .. })
    ));
    tokio::time::timeout(LIMIT, driver.entered_pointer_down.notified())
        .await
        .unwrap();
    if !mid_batch {
        assert_eq!(events.capacity(), 0, "ActionPlanned must fill the queue");
    }
    let at = Instant::now();
    drop(slot);
    tokio::time::timeout(LIMIT, driver.released.notified())
        .await
        .expect("Shift remained held");
    assert_eq!(*driver.log.lock().unwrap(), [DOWN, UP]);
    if !mid_batch {
        driver.assert_prompt_release(at);
    }
    tokio::time::timeout(LIMIT, closed.notified())
        .await
        .expect("model still streaming");
    assert!(node.is_action_state_clean().await);
    assert!(matches!(
        events.recv().await,
        Some(SseEvent::ActionPlanned { .. })
    ));
    assert_disconnected(events.recv().await.as_ref());
    task.await.unwrap();
    assert!(events.recv().await.is_none());
}

fn test_model(url: &str) -> ModelConfig {
    ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".into(),
        base_url: format!("{url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    }
}

async fn start_drag(
    node: Arc<TrackingNode>,
    request: Value,
) -> (String, tokio::task::JoinHandle<(String, Vec<SseEvent>)>) {
    let batch = json!({"atoms":[DOWN,
        {"op":"pointer_down","button":"left","pointer_id":0},
        {"op":"sleep","ms":60000},
        {"op":"pointer_up","button":"left","pointer_id":0}, UP]});
    start_batch(node, request, batch).await
}

struct RetryDisplay(Notify);

#[async_trait]
impl omni_cua_runtime::LocalDisplayController for RetryDisplay {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError> {
        Ok(vec![self.active_display()])
    }

    fn active_display(&self) -> DisplayInfo {
        StaticScanner::macos(1512, 982, 2.0).profile.display
    }

    async fn switch_display(&self, _: &str) -> Result<DisplayInfo, DeviceNodeError> {
        panic!("no new display was located")
    }

    async fn locate_app_display(&self, _: Option<&str>) -> Result<Option<String>, DeviceNodeError> {
        self.0.notify_one();
        Ok(None)
    }

    async fn shutdown(&self) {}
}

#[tokio::test]
async fn e2e_15_video_loss_interrupts_display_retry_while_shift_is_held() {
    let (driver, node, slot) = tracking_device();
    let display = Arc::new(RetryDisplay(Notify::new()));
    node.attach_display_controller(display.clone());
    let batch = json!({"atoms":[DOWN,{"op":"os_open","target":{"kind":"app_id","value":"app"}}]});
    let (_, stream) = start_batch(
        node.clone(),
        json!({"goal":"open app","timeout_ms":4500}),
        batch,
    )
    .await;
    tokio::time::timeout(LIMIT, driver.entered_pointer_down.notified())
        .await
        .unwrap();
    assert!(matches!(
        driver.log.lock().unwrap().last(),
        Some(AtomOp::OsOpen { .. })
    ));
    slot.publish(FramePacket {
        frame_seq: 2,
        changed_ratio: 0.01,
        is_keyframe: false,
        ..keyframe()
    });
    tokio::time::timeout(LIMIT, display.0.notified())
        .await
        .unwrap();
    let at = Instant::now();
    drop(slot);
    let (_, events) = tokio::time::timeout(LIMIT, stream).await.unwrap().unwrap();
    assert_disconnected(events.last());
    assert_eq!(driver.log.lock().unwrap().last(), Some(&UP));
    driver.assert_prompt_release(at);
    assert!(node.is_action_state_clean().await);
}

async fn start_batch(
    node: Arc<TrackingNode>,
    request: Value,
    batch_json: Value,
) -> (String, tokio::task::JoinHandle<(String, Vec<SseEvent>)>) {
    let mock_model = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let line = format!("{batch_json}\n");
            async move {
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(delta_event(&line))).await;
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let model_url = spawn_router(mock_model).await;
    let api_url = spawn_router(build_router(Arc::new(SingleDeviceFactory { device: node }))).await;
    let session_id = create_session(&api_url, test_model(&model_url)).await;
    let url = format!("{api_url}/v1/sessions/{session_id}");
    let task_url = format!("{url}/tasks");
    let stream = tokio::spawn(async move {
        let resp = reqwest::Client::new()
            .post(task_url)
            .json(&request)
            .send()
            .await
            .unwrap();
        collect_sse_raw_and_events(resp).await
    });
    (url, stream)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_13_http_stop_interrupts_in_flight_drag_and_releases_all_held_keys() {
    let (driver, node, _slot) = tracking_device();
    let (url, sse_handle) =
        start_drag(node.clone(), json!({ "goal": "hold shift and drag" })).await;
    let entered = Arc::clone(&driver.entered_pointer_down);
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let stop_started = Instant::now();
    let stop_resp = reqwest::Client::new()
        .post(format!("{url}/stop"))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), reqwest::StatusCode::OK);
    let (_, events) = tokio::time::timeout(Duration::from_secs(2), sse_handle)
        .await
        .unwrap()
        .unwrap();
    let stop_elapsed = stop_started.elapsed();

    assert!(
        stop_elapsed < Duration::from_millis(200),
        "HTTP /stop must terminate task promptly, elapsed={stop_elapsed:?}"
    );
    assert!(matches!(
        events.last(),
        Some(SseEvent::TaskCancelled { .. })
    ));
    assert!(node.is_action_state_clean().await);
    let log = driver.log.lock().unwrap().clone();
    assert!(log.contains(&AtomOp::PointerUp {
        button: PointerButton::Left,
        pointer_id: 0
    }));
    assert!(log.contains(&AtomOp::KeyUp {
        key: KeyCode::Shift
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_client_disconnect_mid_task_triggers_emergency_stop_zero_stuck_keys() {
    let driver = Arc::new(HoldTrackingDriver::default());
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1512, 982, 2.0)),
        Arc::clone(&driver),
    );
    slot.publish(keyframe());
    let node = Arc::new(node);

    let batch_json = serde_json::to_string(&json!({
        "atoms": [
            { "op": "key_down", "key": "ctrl" },
            { "op": "sleep", "ms": 60000 },
            { "op": "key_up", "key": "ctrl" }
        ]
    }))
    .unwrap();
    let mock_model = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let line = format!("{batch_json}\n");
            async move {
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(delta_event(&line))).await;
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let model_url = spawn_router(mock_model).await;
    let api_url = spawn_router(build_router(Arc::new(SingleDeviceFactory {
        device: Arc::clone(&node) as Arc<dyn DeviceNode>,
    })))
    .await;
    let session_id = create_session(
        &api_url,
        ModelConfig {
            provider: ModelProvider::Deepseek,
            model: "deepseek-flash".to_string(),
            base_url: format!("{model_url}/v1"),
            api_key_env: None,
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        },
    )
    .await;

    let entered = Arc::clone(&driver.entered_pointer_down);
    let resp = reqwest::Client::new()
        .post(format!("{api_url}/v1/sessions/{session_id}/tasks"))
        .json(&json!({ "goal": "hold ctrl then client disconnects" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();

    // Drop the SSE HTTP response stream mid-flight without calling /stop.
    drop(resp);

    // Wait briefly for Axum CancelOnDropStream Drop -> cancel_tx -> emergency_stop.
    let mut cleaned = false;
    for _ in 0..40 {
        if node.is_action_state_clean().await
            && driver
                .log
                .lock()
                .unwrap()
                .contains(&AtomOp::KeyUp { key: KeyCode::Ctrl })
        {
            cleaned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        cleaned,
        "dropping SSE connection mid-task must release held Ctrl key"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_model_error_emits_explicit_task_failed_and_double_redacts_secrets() {
    let env_secret = env!("CARGO_MANIFEST_DIR");
    let padding = "x".repeat(245);
    let leaked_upstream = format!(
        "{padding}{env_secret} Authorization: Bearer super_secret_token_987654321 \
         with key sk-leaksecret99999999"
    );

    let mock_model = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let body = leaked_upstream.clone();
            async move { (StatusCode::BAD_GATEWAY, body) }
        }),
    );
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1512, 982, 2.0)),
        Arc::new(HoldTrackingDriver::default()),
    );
    slot.publish(keyframe());

    let model_url = spawn_router(mock_model).await;
    let api_url = spawn_router(build_router(Arc::new(SingleDeviceFactory {
        device: Arc::new(node),
    })))
    .await;
    let session_id = create_session(
        &api_url,
        ModelConfig {
            provider: ModelProvider::Deepseek,
            model: "deepseek-flash".to_string(),
            base_url: format!("{model_url}/v1"),
            api_key_env: Some("CARGO_MANIFEST_DIR".to_string()),
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        },
    )
    .await;

    let resp = reqwest::Client::new()
        .post(format!("{api_url}/v1/sessions/{session_id}/tasks"))
        .json(&json!({ "goal": "trigger upstream error" }))
        .send()
        .await
        .unwrap();
    let (raw, events) = collect_sse_raw_and_events(resp).await;

    assert!(!raw.contains(env_secret));
    assert!(!raw.contains(&env_secret[..env_secret.len().min(10)]));
    assert!(!raw.contains("super_secret_token_987654321"));
    assert!(!raw.contains("sk-leaksecret99999999"));
    assert!(raw.contains("[REDACTED]"));
    assert!(matches!(events.last(), Some(SseEvent::TaskFailed { .. })));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_cancel_exits_mid_stream_abort_and_stagnation_release_held_keys() {
    // 1) Mid-stream malformed JSON after KeyDown(Shift) must release Shift before TaskFailed.
    let driver = Arc::new(HoldTrackingDriver::default());
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1512, 982, 2.0)),
        Arc::clone(&driver),
    );
    slot.publish(keyframe());
    let node = Arc::new(node);

    let abort_model = Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(delta_event("{\"op\":\"key_down\",\"key\":\"shift\"}\n")))
                    .await;
                let _ = tx.send(Ok(delta_event("{malformed_json\n"))).await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
            });
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    let model_url = spawn_router(abort_model).await;
    let api_url = spawn_router(build_router(Arc::new(SingleDeviceFactory {
        device: Arc::clone(&node) as Arc<dyn DeviceNode>,
    })))
    .await;
    let session_id = create_session(
        &api_url,
        ModelConfig {
            provider: ModelProvider::Deepseek,
            model: "deepseek-flash".to_string(),
            base_url: format!("{model_url}/v1"),
            api_key_env: None,
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        },
    )
    .await;
    let resp = reqwest::Client::new()
        .post(format!("{api_url}/v1/sessions/{session_id}/tasks"))
        .json(&json!({ "goal": "hold shift then stream aborts" }))
        .send()
        .await
        .unwrap();
    let (_, events) = collect_sse_raw_and_events(resp).await;
    assert!(matches!(events.last(), Some(SseEvent::TaskFailed { .. })));
    assert!(node.is_action_state_clean().await);
    assert!(driver.log.lock().unwrap().contains(&AtomOp::KeyUp {
        key: KeyCode::Shift
    }));

    // 2) TaskStagnated exit after KeyDown(Ctrl) must release Ctrl before TaskStagnated.
    let stag_driver = Arc::new(HoldTrackingDriver::default());
    let (stag_node, stag_slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1512, 982, 2.0)),
        Arc::clone(&stag_driver),
    );
    stag_slot.publish(keyframe());
    let stag_node = Arc::new(stag_node);
    let stag_model = Router::new().route(
        "/v1/chat/completions",
        post(|axum::Json(body): axum::Json<Value>| async move {
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
            let line = if body.to_string().contains("post_action_observation:") {
                r#"{"stagnated":"held control without progress"}"#
            } else {
                r#"{"op":"key_down","key":"ctrl"}"#
            };
            tx.send(Ok(delta_event(line))).await.unwrap();
            tx.send(Ok(Event::default().data("[DONE]"))).await.unwrap();
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    let stag_url = spawn_router(stag_model).await;
    let stag_api = spawn_router(build_router(Arc::new(SingleDeviceFactory {
        device: Arc::clone(&stag_node) as Arc<dyn DeviceNode>,
    })))
    .await;
    let stag_sess = create_session(
        &stag_api,
        ModelConfig {
            provider: ModelProvider::Deepseek,
            model: "deepseek-flash".to_string(),
            base_url: format!("{stag_url}/v1"),
            api_key_env: None,
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        },
    )
    .await;
    let stag_resp = reqwest::Client::new()
        .post(format!("{stag_api}/v1/sessions/{stag_sess}/tasks"))
        .json(&json!({ "goal": "hold ctrl then stagnate", "max_stagnant_steps": 1 }))
        .send()
        .await
        .unwrap();
    let (_, stag_events) = collect_sse_raw_and_events(stag_resp).await;
    assert!(matches!(
        stag_events.last(),
        Some(SseEvent::TaskStagnated { total_steps:1, reason, .. }) if reason=="held control without progress"
    ));
    assert!(stag_node.is_action_state_clean().await);
    assert!(
        stag_driver
            .log
            .lock()
            .unwrap()
            .contains(&AtomOp::KeyUp { key: KeyCode::Ctrl })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_turn_handles_over_32_events_without_channel_deadlock() {
    let mock_model = Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);
            tokio::spawn(async move {
                let mut payload = String::new();
                for _ in 0..40 {
                    payload.push_str("{\"op\":\"sleep\",\"ms\":1}\n");
                }
                payload.push_str("{\"done\":true,\"summary\":\"40 actions\"}\n");
                let _ = tx.send(Ok(delta_event(&payload))).await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
            });
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    let model_url = spawn_router(mock_model).await;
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

    let events = tokio::time::timeout(Duration::from_secs(2), transport.next_turn())
        .await
        .expect("next_turn must not deadlock on >32 events")
        .unwrap();
    assert_eq!(events.len(), 41);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_sdk_session_brain_stop_cancels_run_task_without_http_wrapper() {
    let driver = Arc::new(HoldTrackingDriver::default());
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1512, 982, 2.0)),
        Arc::clone(&driver),
    );
    slot.publish(keyframe());
    let node = Arc::new(node);

    let slow_model = Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(delta_event(
                        "{\"op\":\"text_input\",\"text\":\"must_not_run\"}\n",
                    )))
                    .await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
            });
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    let model_url = spawn_router(slow_model).await;
    let transport = Arc::new(
        OpenAiCompatibleTransport::new(ModelConfig {
            provider: ModelProvider::Deepseek,
            model: "deepseek-flash".to_string(),
            base_url: format!("{model_url}/v1"),
            api_key_env: None,
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        })
        .unwrap(),
    );
    let brain = Arc::new(SessionBrain::new(
        "sdk_sess_1",
        DeployMode::Local,
        Arc::clone(&node) as Arc<dyn DeviceNode>,
        transport,
    ));

    let (sse_tx, mut sse_rx) = mpsc::channel(32);
    let (_caller_tx, caller_rx) = tokio::sync::watch::channel(false);
    let brain_bg = Arc::clone(&brain);
    let handle = tokio::spawn(async move {
        let req = TaskRequest {
            goal: "sdk direct cancel test".to_string(),
            max_steps: 5,
            timeout_ms: 10_000,
            dry_run: false,
            max_stagnant_steps: 3,
            stream_config: Default::default(),
            context_mode: Default::default(),
        };
        brain_bg.run_task(req, sse_tx, caller_rx).await;
    });

    // Wait for SessionReady, then call direct SDK `brain.stop().await`.
    let first = tokio::time::timeout(Duration::from_secs(2), sse_rx.recv())
        .await
        .unwrap();
    assert!(matches!(first, Some(SseEvent::SessionReady { .. })));

    let started = Instant::now();
    brain.stop().await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("direct SDK stop() must cancel run_task promptly")
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(200));

    let mut tail = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        tail.push(ev);
    }
    assert!(matches!(tail.last(), Some(SseEvent::TaskCancelled { .. })));
    assert!(driver.log.lock().unwrap().is_empty());
}

#[cfg(feature = "failpoints")]
mod wave1_failpoints {
    use super::*;
    use omni_cua_failpoints::fail::FailScenario;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failpoint_model_stream_mid_abort_and_after_action_and_sse_emit_error() {
        for (fp_name, action) in [
            (
                "model::transport::stream_mid_abort",
                "1*off->return(injected_mid_stream_abort)",
            ),
            (
                "runtime::session::after_action_before_receipt",
                "return(injected_post_action_crash)",
            ),
            (
                "runtime::session::sse_emit_error",
                "3*off->return(injected_sse_emit_failure)",
            ),
        ] {
            let scenario = FailScenario::setup();
            omni_cua_failpoints::fail::cfg(fp_name, action).unwrap();

            let (node, slot) = LocalDeviceNode::new(
                Arc::new(StaticScanner::macos(1512, 982, 2.0)),
                Arc::new(HoldTrackingDriver::default()),
            );
            slot.publish(keyframe());
            let node = Arc::new(node);

            let mock_model = Router::new().route(
                "/v1/chat/completions",
                post(|| async move {
                    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                    tokio::spawn(async move {
                        let _ = tx
                            .send(Ok(delta_event("{\"op\":\"key_down\",\"key\":\"shift\"}\n")))
                            .await;
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        let _ = tx
                            .send(Ok(delta_event(
                                "{\"op\":\"sleep\",\"ms\":1}\n{\"done\":true}\n",
                            )))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    });
                    Sse::new(ReceiverStream::new(rx))
                }),
            );

            let model_url = spawn_router(mock_model).await;
            let api_url = spawn_router(build_router(Arc::new(SingleDeviceFactory {
                device: Arc::clone(&node) as Arc<dyn DeviceNode>,
            })))
            .await;
            let session_id = create_session(
                &api_url,
                ModelConfig {
                    provider: ModelProvider::Deepseek,
                    model: "deepseek-flash".to_string(),
                    base_url: format!("{model_url}/v1"),
                    api_key_env: None,
                    coord_space: CoordSpace::Normalized1000,
                    image_max_long_edge: 1280,
                    stream: true,
                },
            )
            .await;

            let resp = reqwest::Client::new()
                .post(format!("{api_url}/v1/sessions/{session_id}/tasks"))
                .json(&json!({ "goal": "failpoint probe" }))
                .send()
                .await
                .unwrap();
            let (_, events) = collect_sse_raw_and_events(resp).await;
            scenario.teardown();

            assert!(
                matches!(events.last(), Some(SseEvent::TaskFailed { .. })),
                "failpoint {fp_name} must terminate SSE with explicit TaskFailed, got: {events:?}"
            );
            assert!(node.is_action_state_clean().await);
        }
    }
}
