use async_trait::async_trait;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_action::{ActionDriver, ActionExecError};
use omni_cua_capture::{CapturedFrame, EncodedFrameImage};
use omni_cua_harness_tests::{NoopDriver, StaticScanner, spawn_router};
use omni_cua_model::OpenAiCompatibleTransport;
use omni_cua_protocol::{
    AtomOp, AtomReceipt, CoordSpace, DeployMode, DisplayInfo, FramePacket, ModelConfig,
    ModelProvider, RectNorm, ScanRequest, ScanResult, SseEvent, StreamConfig,
};
use omni_cua_runtime::{
    ContextMode, DeviceNode, DeviceNodeError, FrameReceiver, LocalDeviceNode, SessionBrain,
    SteerError, SteerMode, SteerRequest, TaskRequest,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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

fn sse_turn_events(content: &str) -> Vec<Event> {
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
                    "prompt_tokens": 120,
                    "prompt_cache_hit_tokens": 60,
                    "completion_tokens": 16
                }
            })
            .to_string(),
        ),
        Event::default().data("[DONE]"),
    ]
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

/// Wrapper `DeviceNode` that pauses the first `emergency_stop()` call on a `Notify` barrier so
/// tests can deterministically exercise concurrent `steer()` during `finish_terminal()` or
/// `apply_urgent_steers()` `.await` windows.
struct BlockingStopDevice {
    inner: Arc<dyn DeviceNode>,
    second_image_read: Notify,
    arm_block: AtomicBool,
    stop_entered: Arc<Notify>,
    stop_release: Arc<Notify>,
}

#[async_trait]
impl DeviceNode for BlockingStopDevice {
    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        self.inner.scan(req).await
    }

    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError> {
        self.inner.list_displays().await
    }

    async fn select_display(&self, display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
        self.inner.select_display(display_id).await
    }

    async fn subscribe_frames(
        &self,
        config: StreamConfig,
    ) -> Result<FrameReceiver, DeviceNodeError> {
        self.inner.subscribe_frames(config).await
    }

    async fn latest_frame_image(&self, frame_seq: u64) -> Option<EncodedFrameImage> {
        if frame_seq == 2 {
            self.second_image_read.notify_one();
        }
        self.inner.latest_frame_image(frame_seq).await
    }

    async fn execute_atoms(&self, batch: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        self.inner.execute_atoms(batch).await
    }

    async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
        if self.arm_block.swap(false, Ordering::SeqCst) {
            self.stop_entered.notify_waiters();
            self.stop_release.notified().await;
        }
        self.inner.emergency_stop().await
    }

    async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}

struct NotifyOnMoveDriver {
    moved: Arc<Notify>,
}

#[async_trait]
impl ActionDriver for NotifyOnMoveDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        if matches!(op, AtomOp::PointerMove { .. }) {
            self.moved.notify_waiters();
        }
        Ok(None)
    }
}

/// Regression for Red-Team R1 BLOCK-1:
/// `PreemptReset` must linearize at `SteerHub::submit()` time (immediately clearing prior queued
/// items and reporting `pending_queue_len == 0`) so any `AddSubgoal`/`Enqueue` accepted AFTER
/// `PreemptReset` (including while `apply_urgent_steers` awaits `emergency_stop()`) is preserved.
#[tokio::test]
async fn preempt_reset_linearizes_at_submit_and_preserves_post_preempt_enqueue() {
    let (raw_node, slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(NoopDriver));
    slot.publish_captured(synthetic_frame(1, 1));
    let stop_entered = Arc::new(Notify::new());
    let stop_release = Arc::new(Notify::new());
    let dev = Arc::new(BlockingStopDevice {
        inner: Arc::new(raw_node),
        second_image_read: Notify::new(),
        arm_block: AtomicBool::new(true),
        stop_entered: Arc::clone(&stop_entered),
        stop_release: Arc::clone(&stop_release),
    });

    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turns = Arc::new(AtomicUsize::new(0));
    let t1_entered = Arc::new(Notify::new());
    let bodies_srv = Arc::clone(&bodies);
    let turns_srv = Arc::clone(&turns);
    let t1_srv = Arc::clone(&t1_entered);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = Arc::clone(&bodies_srv);
            let turns = Arc::clone(&turns_srv);
            let t1 = Arc::clone(&t1_srv);
            async move {
                bodies.lock().unwrap().push(body);
                let step = turns.fetch_add(1, Ordering::SeqCst) + 1;
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                if step == 1 {
                    t1.notify_waiters();
                    tokio::spawn(async move {
                        let _keep = tx;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    });
                } else {
                    for ev in
                        sse_turn_events(&format!(r#"{{"done":true,"summary":"step {step}"}}"#))
                    {
                        let _ = tx.send(Ok(ev)).await;
                    }
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (base_url, _server) = spawn_router(app).await.unwrap();
    let transport =
        Arc::new(OpenAiCompatibleTransport::new(model_cfg(format!("{base_url}/v1"))).unwrap());
    let brain = Arc::new(SessionBrain::new(
        "sess_b1",
        DeployMode::Local,
        dev,
        transport,
    ));

    let (sse_tx, mut sse_rx) = mpsc::channel(64);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let brain_bg = Arc::clone(&brain);
    let handle = tokio::spawn(async move {
        brain_bg
            .run_task(
                TaskRequest {
                    goal: "Goal A old".to_string(),
                    max_steps: 6,
                    timeout_ms: 10_000,
                    dry_run: false,
                    max_stagnant_steps: 3,
                    stream_config: StreamConfig::default(),
                    context_mode: ContextMode::Continue,
                },
                sse_tx,
                cancel_rx,
            )
            .await;
    });

    tokio::time::timeout(Duration::from_secs(5), t1_entered.notified())
        .await
        .expect("Turn 1 should reach model");

    // Pre-preempt queued goal MUST be wiped synchronously by PreemptReset.
    let old_enq = brain
        .steer(SteerRequest {
            instruction: "Old discarded follow-up".to_string(),
            mode: SteerMode::Enqueue,
        })
        .unwrap();
    assert_eq!(old_enq.pending_queue_len, 1);

    let preempt = brain
        .steer(SteerRequest {
            instruction: "Goal B preempt".to_string(),
            mode: SteerMode::PreemptReset,
        })
        .unwrap();
    assert_eq!(
        preempt.pending_queue_len, 0,
        "PreemptReset must atomically clear prior queue and report pending_queue_len == 0"
    );
    assert_eq!(brain.status().pending_queue_len, 0);

    // Wait until apply_urgent_steers is suspended inside emergency_stop().await, then enqueue Goal C.
    tokio::time::timeout(Duration::from_secs(5), stop_entered.notified())
        .await
        .expect("apply_urgent_steers should enter emergency_stop");
    let post_enq = brain
        .steer(SteerRequest {
            instruction: "Goal C after preempt".to_string(),
            mode: SteerMode::Enqueue,
        })
        .unwrap();
    assert_eq!(post_enq.pending_queue_len, 1);

    stop_release.notify_waiters();

    let mut terminal = None;
    while let Some(ev) = sse_rx.recv().await {
        if ev.is_terminal() {
            terminal = Some(ev);
        }
    }
    handle.await.unwrap();
    assert!(matches!(terminal, Some(SseEvent::TaskCompleted { .. })));

    assert_eq!(
        brain.status().completed_tasks,
        2,
        "Both Goal B (preempt) and Goal C (post-preempt Enqueue) must complete"
    );
    let captured = bodies.lock().unwrap();
    assert_eq!(captured.len(), 3, "expected Turn 1 + Goal B + Goal C");
    let t3_texts = all_message_texts(&captured[2]);
    assert!(
        t3_texts
            .iter()
            .any(|t| t.contains("goal: Goal C after preempt")),
        "Goal C enqueued after PreemptReset must NOT be wiped"
    );
    assert!(
        !t3_texts
            .iter()
            .any(|t| t.contains("Old discarded follow-up")),
        "Pre-preempt queued item must remain discarded"
    );
}

/// Regression for Red-Team R1 BLOCK-2:
/// Once the task commits to terminating (`finish_terminal`), any `steer()` arriving during
/// `emergency_stop().await` must be rejected with `Err(SteerError::NoActiveTask)` rather than
/// returning `Ok(accepted: true)` and silently dropping the command.
#[tokio::test]
async fn steer_during_finish_terminal_emergency_stop_is_rejected_not_silently_dropped() {
    let (raw_node, slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(NoopDriver));
    slot.publish_captured(synthetic_frame(1, 1));
    let stop_entered = Arc::new(Notify::new());
    let stop_release = Arc::new(Notify::new());
    let dev = Arc::new(BlockingStopDevice {
        inner: Arc::new(raw_node),
        second_image_read: Notify::new(),
        arm_block: AtomicBool::new(true),
        stop_entered: Arc::clone(&stop_entered),
        stop_release: Arc::clone(&stop_release),
    });

    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
            for ev in sse_turn_events(r#"{"done":true,"summary":"finished"}"#) {
                let _ = tx.send(Ok(ev)).await;
            }
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    let (base_url, _server) = spawn_router(app).await.unwrap();
    let transport =
        Arc::new(OpenAiCompatibleTransport::new(model_cfg(format!("{base_url}/v1"))).unwrap());
    let brain = Arc::new(SessionBrain::new(
        "sess_b2",
        DeployMode::Local,
        dev,
        transport,
    ));

    let (sse_tx, mut sse_rx) = mpsc::channel(64);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let brain_bg = Arc::clone(&brain);
    let handle = tokio::spawn(async move {
        brain_bg
            .run_task(
                TaskRequest {
                    goal: "Quick 1-turn task".to_string(),
                    max_steps: 4,
                    timeout_ms: 10_000,
                    dry_run: false,
                    max_stagnant_steps: 3,
                    stream_config: StreamConfig::default(),
                    context_mode: ContextMode::Continue,
                },
                sse_tx,
                cancel_rx,
            )
            .await;
    });

    // Wait until finish_terminal(TaskCompleted) is inside device.emergency_stop().await.
    tokio::time::timeout(Duration::from_secs(5), stop_entered.notified())
        .await
        .expect("finish_terminal should invoke emergency_stop");

    assert_eq!(
        brain.steer(SteerRequest {
            instruction: "Late enqueue".to_string(),
            mode: SteerMode::Enqueue,
        }),
        Err(SteerError::NoActiveTask),
        "steer(Enqueue) during finish_terminal must be rejected, never silently dropped"
    );
    assert_eq!(
        brain.steer(SteerRequest {
            instruction: "Late amend".to_string(),
            mode: SteerMode::SteerAmend,
        }),
        Err(SteerError::NoActiveTask),
        "steer(SteerAmend) during finish_terminal must be rejected, never silently dropped"
    );

    stop_release.notify_waiters();
    let mut terminal = None;
    while let Some(ev) = sse_rx.recv().await {
        if ev.is_terminal() {
            terminal = Some(ev);
        }
    }
    handle.await.unwrap();
    assert!(matches!(terminal, Some(SseEvent::TaskCompleted { .. })));
    assert_eq!(brain.status().completed_tasks, 1);
}

/// Regression for Red-Team R1 BLOCK-3:
/// `SteerAmend` interrupting `observe_post_turn_delta` during the 120ms coalesce window MUST NOT
/// lose a newly captured post-action frame (`frame_seq = 2`).
#[tokio::test]
async fn steer_amend_during_post_action_coalesce_preserves_newly_captured_frame() {
    let moved = Arc::new(Notify::new());
    let driver = Arc::new(NotifyOnMoveDriver {
        moved: Arc::clone(&moved),
    });
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver);
    slot.publish_captured(synthetic_frame(1, 1));

    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turns = Arc::new(AtomicUsize::new(0));
    let bodies_srv = Arc::clone(&bodies);
    let turns_srv = Arc::clone(&turns);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = Arc::clone(&bodies_srv);
            let turns = Arc::clone(&turns_srv);
            async move {
                bodies.lock().unwrap().push(body);
                let step = turns.fetch_add(1, Ordering::SeqCst) + 1;
                let content = if step == 1 {
                    r#"{"op":"pointer_move","x":500,"y":500}"#
                } else {
                    r#"{"done":true,"summary":"saw updated frame"}"#
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in sse_turn_events(content) {
                    let _ = tx.send(Ok(ev)).await;
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (base_url, _server) = spawn_router(app).await.unwrap();
    let transport =
        Arc::new(OpenAiCompatibleTransport::new(model_cfg(format!("{base_url}/v1"))).unwrap());
    let brain = Arc::new(SessionBrain::new(
        "sess_b3",
        DeployMode::Local,
        Arc::new(node),
        transport,
    ));

    let (sse_tx, mut sse_rx) = mpsc::channel(64);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let brain_bg = Arc::clone(&brain);
    let handle = tokio::spawn(async move {
        brain_bg
            .run_task(
                TaskRequest {
                    goal: "Click button then adjust".to_string(),
                    max_steps: 6,
                    timeout_ms: 10_000,
                    dry_run: false,
                    max_stagnant_steps: 3,
                    stream_config: StreamConfig::default(),
                    context_mode: ContextMode::Continue,
                },
                sse_tx,
                cancel_rx,
            )
            .await;
    });

    // Wait for Turn 1's mutating pointer_move to finish and enter post-action settle/coalesce.
    tokio::time::timeout(Duration::from_secs(5), moved.notified())
        .await
        .expect("Turn 1 should execute pointer_move");
    tokio::time::sleep(Duration::from_millis(25)).await;
    // Publish frame_seq=2 during settle, give wait_for_post_action_frame 25ms to observe it
    // and enter its 120ms coalesce sleep, then interrupt with SteerAmend!
    slot.publish_captured(synthetic_frame(2, 2));
    tokio::time::sleep(Duration::from_millis(25)).await;

    let resp = brain
        .steer(SteerRequest {
            instruction: "Click the updated modal".to_string(),
            mode: SteerMode::SteerAmend,
        })
        .unwrap();
    assert!(resp.accepted);

    let mut saw_frame_2_sse = false;
    let mut terminal = None;
    while let Some(ev) = sse_rx.recv().await {
        if let SseEvent::FrameDelta { frame_seq: 2, .. } = ev {
            saw_frame_2_sse = true;
        }
        if ev.is_terminal() {
            terminal = Some(ev);
        }
    }
    handle.await.unwrap();
    assert!(matches!(terminal, Some(SseEvent::TaskCompleted { .. })));
    assert!(
        saw_frame_2_sse,
        "FrameDelta(frame_seq=2) must NOT be dropped when SteerAmend interrupts coalesce wait"
    );

    let captured = bodies.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        count_images(&captured[1]),
        2,
        "Turn 2 must attach BOTH frame_1 and post-action frame_2"
    );
}

// E2E-14/21. Hold the only blocking worker until Shift is released. Reading
// the second frame and queueing the decode happen in the same async poll.
#[test]
fn urgent_steer_interrupts_queued_pixel_comparison_without_losing_frame() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    for mode in [SteerMode::SteerAmend, SteerMode::PreemptReset] {
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(4), interrupt_comparison(mode))
                .await
                .unwrap();
        });
    }
}

#[derive(Default)]
struct ShiftDriver {
    pressed: Notify,
    released: Notify,
}

#[async_trait]
impl ActionDriver for ShiftDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        match op {
            AtomOp::KeyDown { .. } => self.pressed.notify_one(),
            AtomOp::KeyUp { .. } => self.released.notify_one(),
            _ => {}
        }
        Ok(None)
    }
}

fn tagged_png(seq: u64) -> CapturedFrame {
    let mut frame = synthetic_frame(seq, 0);
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 640, 400);
    encoder
        .add_text_chunk("frame".into(), seq.to_string())
        .unwrap();
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&vec![0; 640 * 400])
        .unwrap();
    frame.image = Some(EncodedFrameImage {
        mime_type: "image/png",
        bytes: bytes.into(),
    });
    frame
}

async fn interrupt_comparison(mode: SteerMode) {
    let driver = Arc::new(ShiftDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let dev = Arc::new(BlockingStopDevice {
        inner: Arc::new(node),
        second_image_read: Notify::new(),
        arm_block: AtomicBool::new(false),
        stop_entered: Arc::default(),
        stop_release: Arc::default(),
    });
    slot.publish_captured(tagged_png(1));
    let (requests, mut received) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let requests = requests.clone();
            async move {
                let first = !all_message_texts(&body)
                    .iter()
                    .any(|s| s.contains("new goal"));
                requests.send(body).unwrap();
                let content = if first {
                    r#"{"op":"key_down","key":"shift"}"#
                } else {
                    r#"{"done":true,"summary":"saw frame 2"}"#
                };
                Sse::new(tokio_stream::iter(
                    sse_turn_events(content)
                        .into_iter()
                        .map(Ok::<_, Infallible>),
                ))
            }
        }),
    );
    let (url, _server) = spawn_router(app).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(model_cfg(format!("{url}/v1"))).unwrap();
    let brain = Arc::new(SessionBrain::new(
        "queued",
        DeployMode::Local,
        dev.clone(),
        Arc::new(transport),
    ));
    let (tx, mut events) = mpsc::channel(64);
    let (_cancel, rx) = watch::channel(false);
    let request: TaskRequest =
        serde_json::from_value(json!({"goal":"hold Shift","timeout_ms":3000})).unwrap();
    let session = brain.clone();
    let task = tokio::spawn(async move { session.run_task(request, tx, rx).await });
    driver.pressed.notified().await;
    let (resume, wait) = std::sync::mpsc::channel::<()>();
    let worker = tokio::task::spawn_blocking(move || wait.recv_timeout(Duration::from_secs(2)));
    slot.publish_captured(tagged_png(2));
    dev.second_image_read.notified().await;
    let start = std::time::Instant::now();
    brain
        .steer(SteerRequest {
            mode,
            instruction: "new goal".into(),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_millis(50), driver.released.notified())
        .await
        .expect("urgent steer must release Shift before decoding");
    assert!(start.elapsed() < Duration::from_millis(50));
    resume.send(()).unwrap();
    worker.await.unwrap().unwrap();
    task.await.unwrap();
    let mut frames = Vec::new();
    let mut terminal = None;
    while let Some(event) = events.recv().await {
        if let SseEvent::FrameDelta { frame_seq, .. } = event {
            frames.push(frame_seq);
        }
        if event.is_terminal() {
            terminal = Some(event);
        }
    }
    assert!(matches!(terminal, Some(SseEvent::TaskCompleted { .. })));
    assert_eq!(frames, [1, 2]);
    let first = received.recv().await.unwrap();
    let second = received.recv().await.unwrap();
    assert_eq!(count_images(&first), 1);
    assert_eq!(
        count_images(&second),
        if mode == SteerMode::SteerAmend { 2 } else { 1 }
    );
    assert!(
        all_message_texts(&second)
            .iter()
            .any(|s| s.contains("new goal"))
    );
}
