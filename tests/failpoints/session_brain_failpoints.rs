use async_trait::async_trait;
use axum::Router;
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use futures_util::StreamExt;
use omni_cua_action::scanner::ScanError;
use omni_cua_action::{ActionDriver, ActionExecError, SystemScanner};
use omni_cua_model::{ModelTransport, OpenAiCompatibleTransport};
use omni_cua_protocol::{
    AtomOp, CoordSpace, DeployMode, DeviceEndpoint, DeviceProfile, DisplayInfo, FramePacket,
    KeyCode, ModelConfig, ModelProvider, PointerButton, Rotation, ScanRequest, ScanResult,
    SseEvent, TargetOs,
};
use omni_cua_runtime::{
    DeviceFactory, DeviceFactoryError, DeviceNode, LocalDeviceNode, SessionBrain, TaskRequest,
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
    entered_pointer_down: Arc<Notify>,
}

#[async_trait]
impl ActionDriver for HoldTrackingDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        self.log.lock().unwrap().push(op.clone());
        if matches!(op, AtomOp::PointerDown { .. } | AtomOp::KeyDown { .. }) {
            // `notify_one` stores a permit so callers awaiting `notified()` after `send().await`
            // never miss the wakeup under CI thread scheduling.
            self.entered_pointer_down.notify_one();
        }
        Ok(None)
    }
}

#[derive(Debug)]
struct StaticScanner;

#[async_trait]
impl SystemScanner for StaticScanner {
    async fn scan(&self, _req: &ScanRequest) -> Result<ScanResult, ScanError> {
        Ok(ScanResult {
            profile: DeviceProfile {
                os: TargetOs::Macos,
                display: DisplayInfo {
                    origin: [0, 0],
                    logical_size: [1512, 982],
                    physical_size: [3024, 1964],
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

struct SingleDeviceFactory {
    device: Arc<dyn DeviceNode>,
}

#[async_trait]
impl DeviceFactory for SingleDeviceFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        Ok((Arc::clone(&self.device), DeployMode::Local))
    }
}

async fn spawn_router(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn keyframe() -> FramePacket {
    FramePacket {
        frame_seq: 1,
        ts_ms: 100,
        width: 1280,
        height: 800,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![],
    }
}

async fn collect_sse_raw_and_events(resp: reqwest::Response) -> (String, Vec<SseEvent>) {
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let mut stream = resp.bytes_stream();
    let mut raw = String::new();
    let mut buf = String::new();
    let mut events = Vec::new();
    while let Some(chunk) = stream.next().await {
        let s = String::from_utf8_lossy(&chunk.unwrap()).into_owned();
        raw.push_str(&s);
        buf.push_str(&s);
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim_end_matches('\r').to_string();
            buf.drain(..=pos);
            if let Some(data) = line.strip_prefix("data:") {
                let ev: SseEvent = serde_json::from_str(data.trim()).unwrap();
                events.push(ev);
            }
        }
    }
    (raw, events)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_13_http_stop_interrupts_in_flight_drag_and_releases_all_held_keys() {
    let driver = Arc::new(HoldTrackingDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner), Arc::clone(&driver));
    slot.publish(keyframe());
    let node = Arc::new(node);

    let batch_json = serde_json::to_string(&json!({
        "atoms": [
            { "op": "key_down", "key": "shift" },
            { "op": "pointer_down", "button": "left", "pointer_id": 0 },
            { "op": "sleep", "ms": 60000 },
            { "op": "pointer_up", "button": "left", "pointer_id": 0 },
            { "op": "key_up", "key": "shift" }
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
    let client = reqwest::Client::new();
    let task_url = format!("{api_url}/v1/sessions/{session_id}/tasks");
    let task_client = client.clone();
    let sse_handle = tokio::spawn(async move {
        let resp = task_client
            .post(task_url)
            .json(&json!({ "goal": "hold shift and drag" }))
            .send()
            .await
            .unwrap();
        collect_sse_raw_and_events(resp).await
    });

    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let stop_started = Instant::now();
    let stop_resp = client
        .post(format!("{api_url}/v1/sessions/{session_id}/stop"))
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
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner), Arc::clone(&driver));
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
        Arc::new(StaticScanner),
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
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner), Arc::clone(&driver));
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
    let (stag_node, stag_slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner), Arc::clone(&stag_driver));
    stag_slot.publish(keyframe());
    let stag_node = Arc::new(stag_node);
    let stag_model = Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(delta_event("{\"op\":\"key_down\",\"key\":\"ctrl\"}\n")))
                    .await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
            });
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
        Some(SseEvent::TaskStagnated { .. })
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
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner), Arc::clone(&driver));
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
                Arc::new(StaticScanner),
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
