use super::{TestDriver, TestScanner, make_frame, openai_delta, spawn_router};
use async_trait::async_trait;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_model::OpenAiCompatibleTransport;
use omni_cua_protocol::{
    AtomOp, CoordSpace, DeployMode, KeyCode, ModelConfig, ModelProvider, ScanRequest, ScanResult,
    SseEvent, StreamConfig,
};
use omni_cua_runtime::{
    DeviceNode, DeviceNodeError, FrameReceiver, LocalDeviceNode, SessionBrain, SessionPhase,
    TaskRequest,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

struct StopTrackingDevice {
    inner: Arc<dyn DeviceNode>,
    stops: Arc<AtomicUsize>,
}

#[async_trait]
impl DeviceNode for StopTrackingDevice {
    async fn subscribe_frames(&self, cfg: StreamConfig) -> Result<FrameReceiver, DeviceNodeError> {
        self.inner.subscribe_frames(cfg).await
    }

    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        self.inner.scan(req).await
    }

    async fn execute_atoms(
        &self,
        batch: Vec<AtomOp>,
    ) -> Result<Vec<omni_cua_protocol::AtomReceipt>, DeviceNodeError> {
        self.inner.execute_atoms(batch).await
    }

    async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.inner.emergency_stop().await
    }
}

async fn spawn_done_model(summary: &'static str) -> String {
    spawn_model_reply(json!({"done":true,"summary":summary})).await
}

async fn spawn_model_reply(reply: Value) -> String {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| async move {
            let content = reply.to_string();
            let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
            tokio::spawn(async move {
                let _ = tx.send(Ok(openai_delta(&content))).await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
            });
            Sse::new(ReceiverStream::new(rx))
        }),
    );
    spawn_router(router).await
}

fn model_config(base_url: String) -> ModelConfig {
    ModelConfig {
        provider: ModelProvider::OpenaiCompatible,
        model: "mock-vlm".to_string(),
        base_url: format!("{base_url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    }
}

fn task_request(goal: &str) -> TaskRequest {
    serde_json::from_value(json!({"goal": goal, "timeout_ms": 5000})).unwrap()
}

#[tokio::test]
async fn sdk_cancellation_during_failed_preflight_emits_only_cancelled() {
    use omni_cua_action::{ActionDriver, ActionExecError, macos::keymap::keycode_to_macos};

    struct CancelOnInvalidKey(watch::Sender<bool>);

    #[async_trait]
    impl ActionDriver for CancelOnInvalidKey {
        fn validate_batch(&self, batch: &[AtomOp]) -> Result<(), ActionExecError> {
            assert!(matches!(batch.first(), Some(AtomOp::TextInput { .. })));
            for op in batch {
                if let AtomOp::KeyDown { key } | AtomOp::KeyUp { key } = op
                    && let Err(err) = keycode_to_macos(key)
                {
                    // The SDK stop arrives while the driver's synchronous check is in flight.
                    self.0.send(true).unwrap();
                    return Err(err);
                }
            }
            Ok(())
        }

        async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
            panic!("cancelled batch reached the device: {op:?}")
        }
    }

    let (cancel, cancel_rx) = watch::channel(false);
    let driver = Arc::new(CancelOnInvalidKey(cancel));
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), driver.clone());
    slot.publish(make_frame(1, true, 1.0, vec![]));
    let url = spawn_model_reply(json!({"atoms":[
        {"op":"text_input","text":"never"},
        {"op":"key_down","key":{"char":"中"}},
        {"op":"key_up","key":{"char":"中"}}
    ]}))
    .await;
    let brain = SessionBrain::new(
        "cancel_failed_preflight",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(OpenAiCompatibleTransport::new(model_config(url)).unwrap()),
    );
    let (tx, mut rx) = mpsc::channel(32);
    brain
        .run_task(task_request("enter text"), tx, cancel_rx)
        .await;
    assert!(*driver.0.borrow());
    let mut terminals = Vec::new();
    while let Some(event) = rx.recv().await {
        assert!(!matches!(event, SseEvent::ActionExecuted { .. }));
        if event.is_terminal() {
            terminals.push(event);
        }
    }
    assert!(
        matches!(terminals.as_slice(), [SseEvent::TaskCancelled { .. }]),
        "unexpected terminals: {terminals:?}"
    );
}

async fn wait_channel_len(rx: &mpsc::Receiver<SseEvent>, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while rx.len() != expected {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("event channel did not reach expected fill level");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_event_channel_stop_releases_slot_and_input_resources() {
    let driver = Arc::new(TestDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
    slot.publish(make_frame(1, true, 1.0, vec![]));
    let stops = Arc::new(AtomicUsize::new(0));
    let device: Arc<dyn DeviceNode> = Arc::new(StopTrackingDevice {
        inner: Arc::new(node),
        stops: Arc::clone(&stops),
    });
    let model_url = spawn_done_model("next ok").await;
    let transport = OpenAiCompatibleTransport::new(model_config(model_url)).unwrap();
    let brain = Arc::new(SessionBrain::new(
        "sess_full_channel_stop",
        DeployMode::Local,
        Arc::clone(&device),
        Arc::new(transport),
    ));

    let receipts = brain
        .execute_atoms(vec![AtomOp::KeyDown {
            key: KeyCode::Shift,
        }])
        .await
        .unwrap();
    assert_eq!(receipts.len(), 1);

    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(1);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let task_brain = Arc::clone(&brain);
    let handle = tokio::spawn(async move {
        task_brain
            .run_task(task_request("fill channel"), sse_tx, cancel_rx)
            .await;
    });
    wait_channel_len(&sse_rx, 1).await;

    let stop_started = Instant::now();
    brain.stop().await.unwrap();
    let joined = tokio::time::timeout(Duration::from_millis(800), handle).await;
    assert!(
        joined.is_ok(),
        "run_task held the slot after stop with a full event channel ({:?})",
        stop_started.elapsed()
    );
    joined.unwrap().unwrap();
    assert!(stop_started.elapsed() < Duration::from_millis(1200));
    assert!(
        brain.try_acquire_task_slot().is_some(),
        "task slot must be released promptly after stop"
    );
    assert!(
        stops.load(Ordering::SeqCst) >= 1,
        "stop cleanup must run emergency_stop"
    );
    let ops = driver.log.lock().unwrap().clone();
    assert!(ops.contains(&AtomOp::KeyDown {
        key: KeyCode::Shift
    }));
    assert!(
        ops.contains(&AtomOp::KeyUp {
            key: KeyCode::Shift
        }),
        "held input must be released: {ops:?}"
    );

    let old_events = tokio::time::timeout(Duration::from_secs(2), async {
        let mut events = Vec::new();
        while let Some(event) = sse_rx.recv().await {
            events.push(event);
        }
        events
    })
    .await
    .expect("the cancelled task's terminal must remain reachable");
    assert_eq!(
        old_events
            .iter()
            .filter(|event| event.is_terminal())
            .count(),
        1
    );
    assert!(matches!(
        old_events.last(),
        Some(SseEvent::TaskCancelled { .. })
    ));

    let (next_tx, mut next_rx) = mpsc::channel::<SseEvent>(8);
    let (_next_cancel_tx, next_cancel_rx) = watch::channel(false);
    brain
        .run_task(task_request("next task"), next_tx, next_cancel_rx)
        .await;
    let mut next_events = Vec::new();
    while let Some(event) = next_rx.recv().await {
        next_events.push(event);
    }
    assert!(matches!(
        next_events.last(),
        Some(SseEvent::TaskCompleted { summary: Some(summary), .. }) if summary == "next ok"
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_event_channel_slow_reader_gets_single_terminal_after_cleanup_and_record() {
    let driver = Arc::new(TestDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(TestScanner), Arc::clone(&driver));
    slot.publish(make_frame(1, true, 1.0, vec![]));
    let stops = Arc::new(AtomicUsize::new(0));
    let device: Arc<dyn DeviceNode> = Arc::new(StopTrackingDevice {
        inner: Arc::new(node),
        stops: Arc::clone(&stops),
    });
    let model_url = spawn_done_model("slow ok").await;
    let transport = OpenAiCompatibleTransport::new(model_config(model_url)).unwrap();
    let brain = Arc::new(SessionBrain::new(
        "sess_slow_reader",
        DeployMode::Local,
        Arc::clone(&device),
        Arc::new(transport),
    ));

    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(1);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let task_brain = Arc::clone(&brain);
    let handle = tokio::spawn(async move {
        task_brain
            .run_task(task_request("slow reader"), sse_tx, cancel_rx)
            .await;
    });
    wait_channel_len(&sse_rx, 1).await;
    let ready = tokio::time::timeout(Duration::from_secs(2), sse_rx.recv())
        .await
        .expect("session_ready must arrive")
        .expect("channel must stay open");
    assert!(matches!(ready, SseEvent::SessionReady { .. }));
    wait_channel_len(&sse_rx, 1).await;

    let joined = tokio::time::timeout(Duration::from_millis(800), handle).await;
    assert!(
        joined.is_ok(),
        "task held its slot waiting to deliver the terminal into a full channel"
    );
    joined.unwrap().unwrap();
    assert!(
        stops.load(Ordering::SeqCst) >= 1,
        "cleanup must run before terminal delivery"
    );
    let status = brain.status();
    assert_eq!(status.phase, SessionPhase::Idle);
    assert_eq!(status.completed_tasks, 1);
    assert!(
        status
            .recent_ledger
            .iter()
            .any(|entry| entry.contains("task_outcome(completed): slow ok")),
        "result must be recorded before the slow reader drains the terminal: {:?}",
        status.recent_ledger
    );

    let events = tokio::time::timeout(Duration::from_secs(2), async {
        let mut events = Vec::new();
        while let Some(event) = sse_rx.recv().await {
            events.push(event);
        }
        events
    })
    .await
    .expect("slow reader must receive the terminal and stream EOF");
    assert_eq!(
        events.iter().filter(|event| event.is_terminal()).count(),
        1,
        "exactly one terminal event expected: {events:?}"
    );
    assert!(
        matches!(events.first(), Some(SseEvent::FrameDelta { .. })),
        "earlier event must precede the terminal: {events:?}"
    );
    assert!(
        matches!(
            events.last(),
            Some(SseEvent::TaskCompleted { summary: Some(summary), .. }) if summary == "slow ok"
        ),
        "terminal must be last and correct: {events:?}"
    );
    assert!(
        brain.try_acquire_task_slot().is_some(),
        "slot must remain free after slow completion"
    );
}
