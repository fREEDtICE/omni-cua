use async_trait::async_trait;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_action::scanner::ScanError;
use omni_cua_action::{ActionDriver, ActionExecError, SystemScanner};
use omni_cua_capture::LatestFrameSlot;
use omni_cua_harness_tests::{
    FixedDeviceFactory, read_sse_events, spawn_router as spawn_router_with_handle,
};
use omni_cua_protocol::{
    AppInfo, AtomErrorCode, AtomOp, CoordSpace, DeviceEndpoint, DeviceProfile, DisplayInfo,
    ForegroundInfo, FramePacket, ModelConfig, ModelProvider, RectNorm, Rotation, ScanRequest,
    ScanResult, SseEvent, TargetOs,
};
use omni_cua_runtime::{LocalDeviceNode, build_router, parse_model_config_toml};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;

mod terminal_delivery;

#[derive(Debug, Default)]
struct TestDriver {
    log: Mutex<Vec<AtomOp>>,
    on_first_text_input: Option<Arc<Notify>>,
    on_any_atom: Option<Arc<Notify>>,
    fail_app_not_found: Mutex<Option<String>>,
}

#[async_trait]
impl ActionDriver for TestDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        if let AtomOp::OsOpen {
            target: omni_cua_protocol::OpenTarget::AppId(app),
        } = op
        {
            let maybe_missing = self.fail_app_not_found.lock().unwrap().clone();
            if maybe_missing.as_deref() == Some(app.as_str()) {
                return Err(ActionExecError::Driver {
                    code: AtomErrorCode::AppNotFound,
                    message: format!("application '{app}' not installed"),
                });
            }
        }
        self.log.lock().unwrap().push(op.clone());
        if let Some(notify) = &self.on_any_atom {
            notify.notify_one();
        }
        if matches!(op, AtomOp::TextInput { .. })
            && let Some(notify) = &self.on_first_text_input
        {
            notify.notify_one();
        }
        Ok(None)
    }
}

#[derive(Debug)]
struct TestScanner;

#[async_trait]
impl SystemScanner for TestScanner {
    async fn scan(&self, _req: &ScanRequest) -> Result<ScanResult, ScanError> {
        Ok(ScanResult {
            profile: DeviceProfile {
                os: TargetOs::Macos,
                display: DisplayInfo {
                    id: Some("display_0".to_string()),
                    is_primary: true,
                    origin: [0, 0],
                    logical_size: [1512, 982],
                    physical_size: [3024, 1964],
                    scale_factor: 2.0,
                    rotation: Rotation::Deg0,
                },
                default_browser: Some(AppInfo {
                    id: "com.apple.Safari".to_string(),
                    name: "Safari".to_string(),
                    category: Some("browser".to_string()),
                }),
                foreground: Some(ForegroundInfo {
                    app_id: "com.apple.finder".to_string(),
                    title: "Live Volatile Window Title".to_string(),
                }),
                installed_apps: vec![AppInfo {
                    id: "com.apple.calculator".to_string(),
                    name: "Calculator".to_string(),
                    category: Some("utility".to_string()),
                }],
            },
        })
    }
}

async fn spawn_router(router: Router) -> String {
    spawn_router_with_handle(router).await.unwrap().0
}

fn make_frame(
    seq: u64,
    is_keyframe: bool,
    changed_ratio: f32,
    rects: Vec<RectNorm>,
) -> FramePacket {
    FramePacket {
        frame_seq: seq,
        ts_ms: seq * 33,
        width: 1280,
        height: 800,
        is_keyframe,
        changed_ratio,
        dirty_rects: rects,
    }
}

async fn collect_sse_events(resp: reqwest::Response) -> Vec<(String, SseEvent)> {
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    read_sse_events(resp).await.unwrap().1
}

async fn create_session(base_url: &str, model: ModelConfig) -> String {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base_url}/v1/sessions"))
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

fn openai_delta(content: &str) -> Event {
    let payload = json!({
        "choices": [{ "delta": { "content": content } }]
    });
    Event::default().data(payload.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_08_execute_while_streaming_executes_before_model_stream_ends() {
    let first_action_ran = Arc::new(Notify::new());
    let first_action_time = Arc::new(Mutex::new(None::<Instant>));
    let stream_end_time = Arc::new(Mutex::new(None::<Instant>));

    let driver = Arc::new(TestDriver {
        log: Mutex::new(Vec::new()),
        on_first_text_input: Some(Arc::clone(&first_action_ran)),
        on_any_atom: None,
        fail_app_not_found: Mutex::new(None),
    });
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
    slot.publish(make_frame(1, true, 1.0, vec![]));

    let notify_model = Arc::clone(&first_action_ran);
    let end_ts = Arc::clone(&stream_end_time);
    let first_ts = Arc::clone(&first_action_time);
    let mock_model = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body):Json<Value>| {
            let notify_model = Arc::clone(&notify_model);
            let end_ts = Arc::clone(&end_ts);
            let first_ts = Arc::clone(&first_ts);
            async move {
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(16);
                tokio::spawn(async move {
                    if body.to_string().contains("post_action_observation:") {
                        tx.send(Ok(openai_delta(r#"{"done":true,"summary":"typed alpha beta gamma"}"#))).await.unwrap();
                        tx.send(Ok(Event::default().data("[DONE]"))).await.unwrap();
                    } else {
                    let _ = tx
                        .send(Ok(openai_delta(
                            "{\"op\":\"text_input\",\"text\":\"alpha\"}\n",
                        )))
                        .await;
                    // Block model stream until action #1 has ACTUALLY executed on the device!
                    tokio::time::timeout(Duration::from_secs(3), notify_model.notified())
                        .await
                        .expect("action #1 must execute BEFORE model stream completes (E2E-08)");
                    *first_ts.lock().unwrap() = Some(Instant::now());
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = tx
                        .send(Ok(openai_delta(
                            "{\"op\":\"text_input\",\"text\":\"beta\"}\n\
                             {\"op\":\"text_input\",\"text\":\"gamma\"}\n\
                             {\"done\":true,\"summary\":\"typed alpha beta gamma\"}\n",
                        )))
                        .await;
                    let _ = tx
                        .send(Ok(Event::default().data(
                            json!({"choices": [], "usage": {"prompt_tokens": 500, "prompt_cache_hit_tokens": 400, "completion_tokens": 30}}).to_string(),
                        )))
                        .await;
                    *end_ts.lock().unwrap() = Some(Instant::now());
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let model_url = spawn_router(mock_model).await;
    let api_url = spawn_router(build_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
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
        .json(&json!({ "goal": "type alpha beta gamma" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(resp).await;

    assert!(first_action_time.lock().unwrap().unwrap() < stream_end_time.lock().unwrap().unwrap());
    let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names.first(), Some(&"session_ready"));
    assert_eq!(names.last(), Some(&"task_completed"));
    assert_eq!(names.iter().filter(|n| **n == "action_executed").count(), 3);

    let executed = driver.log.lock().unwrap().clone();
    assert_eq!(
        executed,
        vec![
            AtomOp::TextInput {
                text: "alpha".to_string()
            },
            AtomOp::TextInput {
                text: "beta".to_string()
            },
            AtomOp::TextInput {
                text: "gamma".to_string()
            },
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_06_l1_stationary_gate_suppresses_model_calls_until_dirty_frame() {
    let model_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&model_calls);
    let mock_model = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let calls_ref = Arc::clone(&calls_ref);
            async move {
                let turn = calls_ref.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    let _ = tx
                        .send(Ok(openai_delta(if turn == 0 {
                            r#"{"op":"pointer_move","x":800,"y":800}"#
                        } else {
                            r#"{"done":true,"summary":"clicked popup"}"#
                        })))
                        .await;
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let driver = Arc::new(TestDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
    let slot = Arc::new(slot);
    slot.publish(make_frame(1, false, 0.0, vec![]));

    let model_url = spawn_router(mock_model).await;
    let api_url = spawn_router(build_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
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

    let popup_rect = RectNorm::new(0.7, 0.7, 0.25, 0.2).unwrap();
    let slot_bg = Arc::clone(&slot);
    let calls_check = Arc::clone(&model_calls);
    let producer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        slot_bg.publish(make_frame(2, false, 0.001, vec![]));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            calls_check.load(Ordering::SeqCst),
            0,
            "L1 stationary gate must send 0 model requests while screen is unchanged"
        );
        slot_bg.publish(make_frame(3, false, 0.08, vec![popup_rect]));
    });

    let resp = reqwest::Client::new()
        .post(format!("{api_url}/v1/sessions/{session_id}/tasks"))
        .json(&json!({ "goal": "wait for popup then click confirm" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(resp).await;
    producer.await.unwrap();

    assert_eq!(
        model_calls.load(Ordering::SeqCst),
        2,
        "one action and one post-action decision"
    );
    let delta = events.iter().find_map(|(_, ev)| match ev {
        SseEvent::FrameDelta {
            frame_seq,
            dirty_rects,
            ..
        } => Some((*frame_seq, dirty_rects.clone())),
        _ => None,
    });
    assert_eq!(delta, Some((3, vec![popup_rect])));
    assert!(matches!(
        events.last().map(|(_, ev)| ev),
        Some(SseEvent::TaskCompleted { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_07_l2_append_only_prefix_stays_byte_identical_across_turns() {
    #[derive(Clone)]
    struct MultiTurnState {
        recorded_requests: Arc<Mutex<Vec<Vec<Value>>>>,
        responses: Arc<Mutex<VecDeque<(String, Value)>>>,
        slot: Arc<LatestFrameSlot>,
        next_seq: Arc<AtomicUsize>,
    }

    let driver = Arc::new(TestDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
    let slot = Arc::new(slot);
    slot.publish(make_frame(1, true, 1.0, vec![]));

    let responses = VecDeque::from(vec![
        (
            "{\"op\":\"sleep\",\"ms\":1}\n".to_string(),
            json!({"prompt_tokens": 1000, "prompt_cache_hit_tokens": 0, "completion_tokens": 12}),
        ),
        (
            "{\"op\":\"sleep\",\"ms\":1}\n".to_string(),
            json!({"prompt_tokens": 1200, "prompt_cache_hit_tokens": 960, "completion_tokens": 12}),
        ),
        (
            "{\"done\":true,\"summary\":\"3-turn done\"}\n".to_string(),
            json!({"prompt_tokens": 1400, "prompt_tokens_details": {"cached_tokens": 1150}, "completion_tokens": 10}),
        ),
    ]);
    let state = MultiTurnState {
        recorded_requests: Arc::new(Mutex::new(Vec::new())),
        responses: Arc::new(Mutex::new(responses)),
        slot: Arc::clone(&slot),
        next_seq: Arc::new(AtomicUsize::new(2)),
    };
    let recorded = Arc::clone(&state.recorded_requests);

    let mock_model = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(st): State<MultiTurnState>, Json(body): Json<Value>| async move {
                    let msgs = body["messages"].as_array().unwrap().clone();
                    st.recorded_requests.lock().unwrap().push(msgs);
                    let (line, usage) = st.responses.lock().unwrap().pop_front().unwrap();
                    let seq = st.next_seq.fetch_add(1, Ordering::SeqCst) as u64;
                    let slot = Arc::clone(&st.slot);
                    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                    tokio::spawn(async move {
                        let _ = tx.send(Ok(openai_delta(&line))).await;
                        let _ = tx
                            .send(Ok(Event::default()
                                .data(json!({"choices": [], "usage": usage}).to_string())))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        slot.publish(make_frame(seq, false, 0.2, vec![]));
                    });
                    Sse::new(ReceiverStream::new(rx))
                },
            ),
        )
        .with_state(state);

    let model_url = spawn_router(mock_model).await;
    let api_url = spawn_router(build_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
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
        .json(&json!({ "goal": "complete 3 step form" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(resp).await;

    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let prefix0 = reqs[0][0]["content"].as_str().unwrap();
    assert!(!prefix0.contains("Live Volatile Window Title"));
    assert_eq!(reqs[1][0]["content"].as_str().unwrap(), prefix0);
    assert_eq!(reqs[2][0]["content"].as_str().unwrap(), prefix0);
    assert!(reqs[1].len() > reqs[0].len());
    assert!(reqs[2].len() > reqs[1].len());
    assert_eq!(&reqs[1][..reqs[0].len()], &reqs[0][..]);
    assert_eq!(&reqs[2][..reqs[1].len()], &reqs[1][..]);

    let cache_hits: Vec<u64> = events
        .iter()
        .filter_map(|(_, ev)| match ev {
            SseEvent::UsageUpdate {
                prompt_cache_hit_tokens,
                ..
            } => Some(*prompt_cache_hit_tokens),
            _ => None,
        })
        .collect();
    assert_eq!(cache_hits, vec![0, 960, 1150]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_12_deepseek_qwen_byom_toml_zero_code_switch_equivalent() {
    let mock_model = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let model = body["model"].as_str().unwrap().to_string();
            let stream = body["stream"].as_bool().unwrap_or(true);
            let content = match model.as_str() {
                _ if body.to_string().contains("post_action_observation:")=>r#"{"done":true,"summary":"ok"}"#,
                "deepseek-flash" => {
                    "{\"op\":\"pointer_move\",\"x\":500,\"y\":250}\n{\"done\":true,\"summary\":\"ok\"}\n"
                }
                "qwen3-vl-flash" => {
                    "{\"op\":\"pointer_move\",\"x\":0.5,\"y\":0.25}\n{\"done\":true,\"summary\":\"ok\"}\n"
                }
                _ => {
                    "{\"op\":\"pointer_move\",\"x\":640,\"y\":200}\n{\"done\":true,\"summary\":\"ok\"}\n"
                }
            };
            if stream {
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                let content = content.to_string();
                tokio::spawn(async move {
                    let _ = tx.send(Ok(openai_delta(&content))).await;
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                });
                Sse::new(ReceiverStream::new(rx)).into_response()
            } else {
                Json(json!({
                    "choices": [{"message": {"content": content}}],
                    "usage": {"prompt_tokens": 100, "prompt_cache_hit_tokens": 80, "completion_tokens": 10}
                }))
                .into_response()
            }
        }),
    );
    let model_url = spawn_router(mock_model).await;

    let toml_configs = [
        format!(
            "[model]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\nbase_url = \"{model_url}/v1\"\ncoord_space = \"normalized_1000\"\nimage_max_long_edge = 1280\nstream = true\n"
        ),
        format!(
            "[model]\nprovider = \"qwen\"\nmodel = \"qwen3-vl-flash\"\nbase_url = \"{model_url}/v1\"\ncoord_space = \"normalized_1\"\nimage_max_long_edge = 1280\nstream = true\n"
        ),
        format!(
            "[model]\nprovider = \"openai_compatible\"\nmodel = \"local-byom-vl\"\nbase_url = \"{model_url}/v1\"\ncoord_space = \"pixel_resized\"\nimage_max_long_edge = 1280\nstream = false\n"
        ),
    ];

    for raw_toml in toml_configs {
        let cfg = parse_model_config_toml(&raw_toml).unwrap();
        let driver = Arc::new(TestDriver::default());
        let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
        slot.publish(make_frame(1, true, 1.0, vec![]));
        let api_url = spawn_router(build_router(Arc::new(FixedDeviceFactory {
            device: Arc::new(node),
        })))
        .await;
        let session_id = create_session(&api_url, cfg).await;

        let resp = reqwest::Client::new()
            .post(format!("{api_url}/v1/sessions/{session_id}/tasks"))
            .json(&json!({ "goal": "move pointer to target" }))
            .send()
            .await
            .unwrap();
        let events = collect_sse_events(resp).await;
        assert!(matches!(
            events.last().map(|(_, ev)| ev),
            Some(SseEvent::TaskCompleted { .. })
        ));
        let log = driver.log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![AtomOp::PointerMove {
                x: 0.5,
                y: 0.25,
                pointer_id: 0
            }]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_11_app_not_found_recovery_and_e2e_14_stagnation_and_atom_endpoints() {
    // 1) E2E-11: APP_NOT_FOUND receipt lets model recover on turn 2.
    let driver = Arc::new(TestDriver {
        log: Mutex::new(Vec::new()),
        on_first_text_input: None,
        on_any_atom: None,
        fail_app_not_found: Mutex::new(Some("FakeNonExistentApp999".to_string())),
    });
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
    let slot = Arc::new(slot);
    slot.publish(make_frame(1, true, 1.0, vec![]));

    let turns = Arc::new(Mutex::new(VecDeque::from(vec![
        "{\"op\":\"os_open\",\"target\":{\"kind\":\"app_id\",\"value\":\"FakeNonExistentApp999\"}}\n"
            .to_string(),
        "{\"op\":\"os_open\",\"target\":{\"kind\":\"app_id\",\"value\":\"com.apple.calculator\"}}\n\
         {\"done\":true,\"summary\":\"opened calculator\"}\n"
            .to_string(),
        r#"{"done":true,"summary":"opened calculator"}"#.to_string(),
    ])));
    let turns_ref = Arc::clone(&turns);
    let slot_ref = Arc::clone(&slot);
    let mock_recovery = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let turns_ref = Arc::clone(&turns_ref);
            let slot_ref = Arc::clone(&slot_ref);
            async move {
                let line = turns_ref.lock().unwrap().pop_front().unwrap();
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(openai_delta(&line))).await;
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    // Only the two launch attempts produce samples. A different
                    // image version must follow the successful fallback as well.
                    if line.contains("os_open") {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let mut capture =
                            omni_cua_capture::BgraFrameProcessor::new(Default::default());
                        let opened = line.contains("com.apple.calculator");
                        let pixels = vec![if opened { 255 } else { 0 }; 640 * 400 * 4];
                        let seq = if opened { 3 } else { 2 };
                        let mut frame = capture
                            .process_bgra(&pixels, 640, 400, 2560, seq * 50)
                            .unwrap()
                            .unwrap();
                        frame.packet.frame_seq = seq;
                        assert!(slot_ref.publish_captured(frame));
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let model_url = spawn_router(mock_recovery).await;
    let api_url = spawn_router(build_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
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

    let client = reqwest::Client::new();
    let scan_resp = client
        .get(format!("{api_url}/v1/sessions/{session_id}/scan"))
        .send()
        .await
        .unwrap();
    assert_eq!(scan_resp.status(), reqwest::StatusCode::OK);
    let scan_json: ScanResult = scan_resp.json().await.unwrap();
    assert_eq!(scan_json.profile.os, TargetOs::Macos);

    let atoms_resp = client
        .post(format!("{api_url}/v1/sessions/{session_id}/atoms"))
        .json(&json!({ "atoms": [{ "op": "sleep", "ms": 1 }] }))
        .send()
        .await
        .unwrap();
    assert_eq!(atoms_resp.status(), reqwest::StatusCode::OK);

    let bad_coord_resp = client
        .post(format!("{api_url}/v1/sessions/{session_id}/atoms"))
        .json(&json!({ "atoms": [{ "op": "pointer_move", "x": 2.5, "y": -0.1, "pointer_id": 0 }] }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_coord_resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let bad_coord_json: Value = bad_coord_resp.json().await.unwrap();
    assert_eq!(bad_coord_json["error_code"], "INVALID_COORDINATE");

    let resp = client
        .post(format!("{api_url}/v1/sessions/{session_id}/tasks"))
        .json(&json!({ "goal": "open FakeNonExistentApp999 or fallback to calculator" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(resp).await;
    let has_app_not_found = events.iter().any(|(_, ev)| match ev {
        SseEvent::ActionExecuted { receipts, .. } => receipts
            .iter()
            .any(|r| !r.ok && r.error_code == Some(AtomErrorCode::AppNotFound)),
        _ => false,
    });
    assert!(has_app_not_found);
    assert!(
        events
            .iter()
            .any(|(_, e)| matches!(e, SseEvent::FrameDelta { frame_seq: 3, .. }))
    );
    assert!(matches!(
        events.last().map(|(_, ev)| ev),
        Some(SseEvent::TaskCompleted { .. })
    ));

    // E2E-14. The model receives all three results and reports the obstacle.
    let stagnant_model = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
            let count = body.to_string().matches("post_action_observation:").count();
            let line = if count == 3 {
                r#"{"stagnated":"submit unavailable"}"#
            } else {
                r#"{"op":"sleep","ms":1}"#
            };
            tx.send(Ok(openai_delta(line))).await.unwrap();
            tx.send(Ok(Event::default().data("[DONE]"))).await.unwrap();
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    let stag_url = spawn_router(stagnant_model).await;
    let (stag_node, stag_slot) =
        LocalDeviceNode::new(Arc::new(TestScanner), Arc::new(TestDriver::default()));
    stag_slot.publish(make_frame(1, true, 1.0, vec![]));
    let stag_api = spawn_router(build_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(stag_node),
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

    let stag_resp = client
        .post(format!("{stag_api}/v1/sessions/{stag_sess}/tasks"))
        .json(&json!({ "goal": "click fake button", "max_stagnant_steps": 3 }))
        .send()
        .await
        .unwrap();
    let stag_events = collect_sse_events(stag_resp).await;
    assert!(matches!(
        stag_events.last().map(|(_, ev)| ev),
        Some(SseEvent::TaskStagnated { total_steps: 3,reason, .. }) if reason=="submit unavailable"
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuous_30fps_stream_ignores_stale_and_quiet_frames_no_false_stagnation() {
    let atom_ran = Arc::new(Notify::new());
    let driver = Arc::new(TestDriver {
        log: Mutex::new(Vec::new()),
        on_first_text_input: None,
        on_any_atom: Some(Arc::clone(&atom_ran)),
        fail_app_not_found: Mutex::new(None),
    });
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
    let slot = Arc::new(slot);
    let seq = Arc::new(AtomicUsize::new(1));
    slot.publish(make_frame(1, true, 1.0, vec![]));

    // Continuous 30fps quiet-frame background producer.
    let quiet_slot = Arc::clone(&slot);
    let quiet_seq = Arc::clone(&seq);
    let quiet_bg = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let n = quiet_seq.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            quiet_slot.publish(make_frame(n, false, 0.0, vec![]));
        }
    });

    // Post-action visual render completes 35ms after each action (after at least 1 quiet frame).
    let render_slot = Arc::clone(&slot);
    let render_seq = Arc::clone(&seq);
    let render_notify = Arc::clone(&atom_ran);
    let render_bg = tokio::spawn(async move {
        loop {
            render_notify.notified().await;
            tokio::time::sleep(Duration::from_millis(35)).await;
            let n = render_seq.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            render_slot.publish(make_frame(n, false, 0.35, vec![]));
        }
    });

    let turn_counter = Arc::new(AtomicUsize::new(0));
    let tc_ref = Arc::clone(&turn_counter);
    let mock_model = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let tc_ref = Arc::clone(&tc_ref);
            async move {
                // Simulate 50ms model thinking during which 30fps quiet frames arrive.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let turn = tc_ref.fetch_add(1, Ordering::SeqCst);
                let line = if turn < 4 {
                    "{\"op\":\"pointer_move\",\"x\":500,\"y\":500}\n"
                } else {
                    "{\"done\":true,\"summary\":\"all 4 steps rendered\"}\n"
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(openai_delta(line))).await;
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let model_url = spawn_router(mock_model).await;
    let api_url = spawn_router(build_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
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
        .json(&json!({ "goal": "4-step workflow under 30fps stream", "max_stagnant_steps": 3 }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(resp).await;
    quiet_bg.abort();
    render_bg.abort();

    assert!(
        matches!(
            events.last().map(|(_, ev)| ev),
            Some(SseEvent::TaskCompleted { total_steps: 4, .. })
        ),
        "working 4-step workflow under 30fps quiet frames must not false-stagnate, got: {:?}",
        events.last()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_vlm_multiline_json_think_isolation_and_static_atom_schema_prompt() {
    let driver = Arc::new(TestDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
    let slot = Arc::new(slot);
    slot.publish(make_frame(1, true, 1.0, vec![]));

    let captured_sys_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let sys_ref = Arc::clone(&captured_sys_prompts);
    let slot_bg = Arc::clone(&slot);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_ref = Arc::clone(&turn);

    let vlm_router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let sys_ref = Arc::clone(&sys_ref);
            let slot_bg = Arc::clone(&slot_bg);
            let turn_ref = Arc::clone(&turn_ref);
            async move {
                let sys = body["messages"][0]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                sys_ref.lock().unwrap().push(sys);
                let step = turn_ref.fetch_add(1, Ordering::SeqCst);
                let chunks: Vec<&'static str> = if step == 0 {
                    vec![
                        "<think>Let me consider {\"op\":\"key_down\",\"key\":\"shift\"} first.</think>\n",
                        "I will type Hello and press Enter:\n```json\n{\n",
                        "  \"atoms\": [\n",
                        "    {\"op\": \"text_input\", \"text\": \"Hello\"},\n",
                        "    {\"op\": \"key_down\", \"key\": \"enter\"},\n",
                        "    {\"op\": \"key_up\", \"key\": \"enter\"}\n",
                        "  ],\n  \"raw_macro\": \"type_enter\"\n}\n```\n",
                    ]
                } else {
                    vec!["```json\n{\n  \"done\": true,\n  \"summary\": \"sent Hello\"\n}\n```"]
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(16);
                tokio::spawn(async move {
                    for chunk in chunks {
                        let _ = tx.send(Ok(openai_delta(chunk))).await;
                    }
                    let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    if step == 0 {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        slot_bg.publish(make_frame(2, false, 0.25, vec![]));
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let model_url = spawn_router(vlm_router).await;
    let api_url = spawn_router(build_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
    })))
    .await;

    let session_id = create_session(
        &api_url,
        ModelConfig {
            provider: ModelProvider::Deepseek,
            model: "deepseek-vl".to_string(),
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
        .json(&json!({ "goal": "send Hello", "max_steps": 4 }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(resp).await;
    assert!(
        matches!(
            events.last().map(|(_, ev)| ev),
            Some(SseEvent::TaskCompleted { total_steps: 1, .. })
        ),
        "expected TaskCompleted after 1 pretty-printed VLM batch, got: {:?}",
        events.last()
    );

    // Ensure `<think>` JSON example was NOT executed, while real batch WAS executed.
    let ops: Vec<&str> = driver
        .log
        .lock()
        .unwrap()
        .iter()
        .map(omni_cua_protocol::AtomOp::op_name)
        .collect();
    assert_eq!(ops, vec!["text_input", "key_down", "key_up"]);

    // Static system prompt must include all 13 AtomOp schemas, KeyCode char syntax, and stay byte-identical.
    let prompts = captured_sys_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert_eq!(
        prompts[0], prompts[1],
        "L2 static prefix must stay byte-identical"
    );
    for op in omni_cua_protocol::AtomOp::ALL_OP_NAMES {
        assert!(
            prompts[0].contains(op),
            "static prompt missing AtomOp '{op}'"
        );
    }
    assert!(
        prompts[0].contains("\\\"char\\\""),
        "static prompt must document KeyCode::Char schema"
    );
    assert!(
        prompts[0].contains("[0, 1000]"),
        "static prompt must document Normalized1000 range"
    );
}
