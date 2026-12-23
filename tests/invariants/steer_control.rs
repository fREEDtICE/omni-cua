use async_trait::async_trait;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_action::{ActionDriver, ActionExecError};
use omni_cua_capture::{CapturedFrame, EncodedFrameImage};
use omni_cua_harness_tests::{FixedDeviceFactory, NoopDriver, StaticScanner, spawn_router};
use omni_cua_model::{CompactionMode, ContextConfig, OpenAiCompatibleTransport};
use omni_cua_protocol::{
    AtomOp, CoordSpace, DeployMode, FramePacket, KeyCode, ModelConfig, ModelProvider, RectNorm,
    SseEvent, StreamConfig,
};
use omni_cua_runtime::{
    ContextMode, LocalDeviceNode, SessionBrain, SessionPhase, SteerError, SteerMode, SteerRequest,
    TaskRequest, build_router, serve_mcp_io,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

fn synthetic_frame(seq: u64, changed_ratio: f32, tag: u8) -> CapturedFrame {
    let dirty_rects = if changed_ratio > 0.0 {
        vec![RectNorm {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        }]
    } else {
        vec![]
    };
    CapturedFrame {
        packet: FramePacket {
            frame_seq: seq,
            ts_ms: seq * 100,
            is_keyframe: seq == 1,
            width: 640,
            height: 400,
            changed_ratio,
            dirty_rects,
        },
        image: Some(EncodedFrameImage {
            mime_type: "image/jpeg",
            bytes: Arc::from(vec![0xFF, 0xD8, tag, 0xFF, 0xD9]),
        }),
        perf: None,
    }
}

fn sse_turn_events(content: &str, prompt_tokens: u64) -> Vec<Event> {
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
                    "prompt_tokens": prompt_tokens,
                    "prompt_cache_hit_tokens": prompt_tokens / 2,
                    "completion_tokens": 24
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

#[derive(Debug, Default)]
struct TrackingDriver {
    ops: Arc<Mutex<Vec<AtomOp>>>,
    block_started: Arc<Notify>,
    block_release: Arc<Notify>,
    block_on_move_x_lt: Option<f32>,
}

#[async_trait]
impl ActionDriver for TrackingDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        self.ops.lock().unwrap().push(op.clone());
        if let Some(threshold) = self.block_on_move_x_lt
            && let AtomOp::PointerMove { x, .. } = op
            && *x < threshold
        {
            self.block_started.notify_waiters();
            self.block_release.notified().await;
        }
        Ok(None)
    }
}

async fn collect_terminal(mut rx: mpsc::Receiver<SseEvent>) -> SseEvent {
    let mut terminal = None;
    while let Some(ev) = rx.recv().await {
        if ev.is_terminal() {
            terminal = Some(ev);
        }
    }
    terminal.expect("task must emit explicit terminal SSE event")
}

fn spawn_task_bg(
    brain: &Arc<SessionBrain>,
    goal: &str,
    max_steps: u32,
    max_stagnant_steps: u32,
) -> (mpsc::Receiver<SseEvent>, tokio::task::JoinHandle<()>) {
    let (sse_tx, sse_rx) = mpsc::channel(64);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let brain_bg = Arc::clone(brain);
    let req = TaskRequest {
        goal: goal.to_string(),
        max_steps,
        timeout_ms: 15_000,
        dry_run: false,
        max_stagnant_steps,
        stream_config: StreamConfig::default(),
        context_mode: ContextMode::Continue,
    };
    let handle = tokio::spawn(async move {
        brain_bg.run_task(req, sse_tx, cancel_rx).await;
    });
    (sse_rx, handle)
}

#[tokio::test]
async fn steer_rejects_empty_idle_closed_and_unknown_session_via_sdk_and_http() {
    let (node, _slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(NoopDriver));
    let node: Arc<dyn omni_cua_runtime::DeviceNode> = Arc::new(node);
    let transport = Arc::new(
        OpenAiCompatibleTransport::new(model_cfg("http://127.0.0.1:9/v1".to_string())).unwrap(),
    );
    let brain = SessionBrain::new(
        "sess_reject",
        DeployMode::Local,
        Arc::clone(&node),
        transport,
    );

    // SDK: empty instruction rejected before state checks.
    assert_eq!(
        brain.steer(SteerRequest {
            instruction: "   ".to_string(),
            mode: SteerMode::SteerAmend,
        }),
        Err(SteerError::EmptyInstruction)
    );
    // SDK: Idle session rejects steer cleanly.
    assert_eq!(
        brain.steer(SteerRequest {
            instruction: "change target".to_string(),
            mode: SteerMode::SteerAmend,
        }),
        Err(SteerError::NoActiveTask)
    );
    // SDK: Closed session rejects steer with SessionClosed.
    brain.shutdown().await;
    assert_eq!(
        brain.steer(SteerRequest {
            instruction: "after close".to_string(),
            mode: SteerMode::PreemptReset,
        }),
        Err(SteerError::SessionClosed)
    );

    // HTTP: 404 unknown, 400 empty, 409 idle.
    let app = build_router(Arc::new(FixedDeviceFactory { device: node }));
    let (base_url, _server) = spawn_router(app).await.unwrap();
    let client = reqwest::Client::new();

    let missing = client
        .post(format!("{base_url}/v1/sessions/sess_missing/steer"))
        .json(&json!({ "instruction": "hi", "mode": "steer_amend" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    let created: Value = client
        .post(format!("{base_url}/v1/sessions"))
        .json(&json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "openai_compatible",
                "model": "qwen2.5vl:7b",
                "base_url": "http://127.0.0.1:9/v1",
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

    let empty = client
        .post(format!("{base_url}/v1/sessions/{sid}/steer"))
        .json(&json!({ "instruction": "  ", "mode": "steer_amend" }))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), reqwest::StatusCode::BAD_REQUEST);

    let idle = client
        .post(format!("{base_url}/v1/sessions/{sid}/steer"))
        .json(&json!({ "instruction": "new focus", "mode": "enqueue" }))
        .send()
        .await
        .unwrap();
    assert_eq!(idle.status(), reqwest::StatusCode::CONFLICT);
}

#[tokio::test]
async fn steer_amend_interrupts_held_keys_preserves_prefix_resets_stagnation_and_redacts() {
    let ops = Arc::new(Mutex::new(Vec::<AtomOp>::new()));
    let block_started = Arc::new(Notify::new());
    let block_release = Arc::new(Notify::new());
    let driver = TrackingDriver {
        ops: Arc::clone(&ops),
        block_started: Arc::clone(&block_started),
        block_release: Arc::clone(&block_release),
        block_on_move_x_lt: Some(0.2),
    };
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(driver));
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_frame(1, 0.5, 1));

    let captured_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let bodies_srv = Arc::clone(&captured_bodies);
    let turns_srv = Arc::clone(&turn_counter);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = Arc::clone(&bodies_srv);
            let turns = Arc::clone(&turns_srv);
            async move {
                bodies.lock().unwrap().push(body);
                let turn = turns.fetch_add(1, Ordering::SeqCst) + 1;
                // Turns 1..2: stationary clicks (stagnation reaches 2/3).
                // Turn 3: holds Shift + blocks on PointerMove(x=100) so SteerAmend interrupts mid-batch!
                // Turns 4..5: 2 more stationary clicks (must NOT trip stagnation at step 3!).
                // Turn 6: completes cleanly.
                let content = match turn {
                    1 | 2 | 4 | 5 => r#"{"op":"pointer_move","x":500,"y":500}"#,
                    3 => r#"{"atoms":[{"op":"key_down","key":"shift"},{"op":"pointer_move","x":100,"y":100}]}"#,
                    _ => r#"{"done":true,"summary":"amended goal completed"}"#,
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in sse_turn_events(content, 200) {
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
        "sess_amend",
        DeployMode::Local,
        Arc::new(node),
        transport,
    ));

    let (sse_rx, task_handle) = spawn_task_bg(&brain, "Original search task", 10, 3);

    // Wait until Turn 3 holds Shift and blocks inside PointerMove(x=100).
    tokio::time::timeout(Duration::from_secs(5), block_started.notified())
        .await
        .expect("Turn 3 should reach held-key blocked atom");

    let synthetic_secret = format!("{}steerRedactedSecret987654321", "sk-proj-");
    let steer_start = Instant::now();
    let resp = brain
        .steer(SteerRequest {
            instruction: format!("Switch filter using key {synthetic_secret}"),
            mode: SteerMode::SteerAmend,
        })
        .expect("steer_amend should be accepted during active task");
    assert!(resp.accepted);
    assert_eq!(resp.mode, SteerMode::SteerAmend);
    assert_eq!(resp.phase, SessionPhase::Running);

    // Wait until KeyUp(Shift) is emitted by <50ms emergency_stop.
    let key_up_seen = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if ops.lock().unwrap().iter().any(|op| {
                matches!(
                    op,
                    AtomOp::KeyUp {
                        key: KeyCode::Shift
                    }
                )
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        key_up_seen.is_ok(),
        "emergency_stop must release held Shift on steer_amend (0 stuck keys)"
    );
    assert!(
        steer_start.elapsed() < Duration::from_millis(250),
        "held key release should complete promptly"
    );

    let term = collect_terminal(sse_rx).await;
    task_handle.await.unwrap();
    assert!(
        matches!(term, SseEvent::TaskCompleted { .. }),
        "expected TaskCompleted (not TaskStagnated) after steer_amend reset, got {term:?}"
    );

    // Verify status + ledger redact synthetic secret.
    let status = brain.status();
    let status_json = serde_json::to_string(&status).unwrap();
    assert!(
        !status_json.contains(&synthetic_secret),
        "SessionStatus must redact secrets in steer instruction"
    );
    assert_eq!(status.completed_tasks, 1);

    // Verify L2 SealedPrefix stayed byte-identical and Turn 4 preserved history + appended markers.
    let bodies = captured_bodies.lock().unwrap();
    assert!(
        bodies.len() >= 6,
        "expected >=6 turns, got {}",
        bodies.len()
    );
    let sys_t1 = bodies[0]["messages"][0]["content"].as_str().unwrap();
    let sys_t4 = bodies[3]["messages"][0]["content"].as_str().unwrap();
    assert_eq!(sys_t1, sys_t4, "SealedPrefix must stay byte-identical");

    let t4_texts = all_message_texts(&bodies[3]);
    assert!(
        t4_texts
            .iter()
            .any(|t| t.contains("goal: Original search task")),
        "steer_amend must preserve original goal history"
    );
    assert!(
        t4_texts
            .iter()
            .any(|t| t.contains("action_interrupted: emergency_stop due to user_steer")),
        "steer_amend interrupting atoms must append action_interrupted feedback"
    );
    assert!(
        t4_texts.iter().any(|t| t.contains("user_steer:")),
        "steer_amend must append user_steer directive"
    );
}

#[tokio::test]
async fn preempt_reset_wipes_history_and_queues_keeps_sealed_prefix_and_reuses_stationary_frame() {
    let (node, slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(NoopDriver));
    // Publish ONLY ONE frame (seq=1) and never publish another — stationary desktop!
    slot.publish_captured(synthetic_frame(1, 0.5, 1));

    let captured_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let turn1_entered = Arc::new(Notify::new());
    let bodies_srv = Arc::clone(&captured_bodies);
    let turns_srv = Arc::clone(&turn_counter);
    let t1_notify = Arc::clone(&turn1_entered);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = Arc::clone(&bodies_srv);
            let turns = Arc::clone(&turns_srv);
            let t1_notify = Arc::clone(&t1_notify);
            async move {
                bodies.lock().unwrap().push(body);
                let turn = turns.fetch_add(1, Ordering::SeqCst) + 1;
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                if turn == 1 {
                    t1_notify.notify_waiters();
                    // Hold stream open until aborted by PreemptReset.
                    tokio::spawn(async move {
                        let _keep = tx;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    });
                } else {
                    for ev in
                        sse_turn_events(r#"{"done":true,"summary":"preempted goal finished"}"#, 180)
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
        "sess_preempt",
        DeployMode::Local,
        Arc::new(node),
        transport,
    ));

    let (sse_rx, task_handle) = spawn_task_bg(&brain, "Stale old topic A", 6, 3);

    tokio::time::timeout(Duration::from_secs(5), turn1_entered.notified())
        .await
        .expect("Turn 1 should reach mock model");

    // Stage deferred subgoal & enqueued follow-up that PreemptReset MUST wipe.
    brain
        .steer(SteerRequest {
            instruction: "Discarded subgoal".to_string(),
            mode: SteerMode::AddSubgoal,
        })
        .unwrap();
    let enq = brain
        .steer(SteerRequest {
            instruction: "Discarded queued follow-up".to_string(),
            mode: SteerMode::Enqueue,
        })
        .unwrap();
    assert_eq!(enq.pending_queue_len, 1);
    assert_eq!(brain.status().pending_queue_len, 1);

    // PreemptReset mid-stream.
    let preempt = brain
        .steer(SteerRequest {
            instruction: "Brand new urgent goal B".to_string(),
            mode: SteerMode::PreemptReset,
        })
        .unwrap();
    assert!(preempt.accepted);
    assert_eq!(preempt.mode, SteerMode::PreemptReset);

    let term = collect_terminal(sse_rx).await;
    task_handle.await.unwrap();
    assert!(matches!(term, SseEvent::TaskCompleted { .. }));

    let status = brain.status();
    assert_eq!(status.completed_tasks, 1);
    assert_eq!(status.pending_queue_len, 0);

    let bodies = captured_bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        2,
        "PreemptReset should wipe discarded queue and finish on Turn 2"
    );
    assert_eq!(
        bodies[0]["messages"][0]["content"], bodies[1]["messages"][0]["content"],
        "PreemptReset must keep SealedPrefix byte-identical"
    );
    let t2_texts = all_message_texts(&bodies[1]);
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("goal: Brand new urgent goal B"))
    );
    assert!(!t2_texts.iter().any(|t| t.contains("Stale old topic A")));
    assert!(!t2_texts.iter().any(|t| t.contains("Discarded subgoal")));
    assert!(
        !t2_texts
            .iter()
            .any(|t| t.contains("Discarded queued follow-up"))
    );
    assert_eq!(
        count_images(&bodies[1]),
        1,
        "PreemptReset must immediately re-attach current stationary frame"
    );
}

#[tokio::test]
async fn add_subgoal_is_non_disruptive_relays_after_done_and_survives_l2_compaction() {
    let ops = Arc::new(Mutex::new(Vec::<AtomOp>::new()));
    let block_started = Arc::new(Notify::new());
    let block_release = Arc::new(Notify::new());
    let driver = TrackingDriver {
        ops: Arc::clone(&ops),
        block_started: Arc::clone(&block_started),
        block_release: Arc::clone(&block_release),
        block_on_move_x_lt: Some(0.2),
    };
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(driver));
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_frame(1, 0.5, 1));

    let captured_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let bodies_srv = Arc::clone(&captured_bodies);
    let turns_srv = Arc::clone(&turn_counter);
    let slot_srv = Arc::clone(&slot);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = Arc::clone(&bodies_srv);
            let turns = Arc::clone(&turns_srv);
            let slot = Arc::clone(&slot_srv);
            async move {
                bodies.lock().unwrap().push(body);
                let turn = turns.fetch_add(1, Ordering::SeqCst) + 1;
                let (content, prompt_toks) = match turn {
                    // Turn 1: executes KeyDown+blocked PointerMove+KeyUp then Done in same turn!
                    1 => (
                        r#"{"atoms":[{"op":"key_down","key":"shift"},{"op":"pointer_move","x":100,"y":100},{"op":"key_up","key":"shift"}]}
{"done":true,"summary":"main step done"}"#,
                        400,
                    ),
                    2 => (r#"{"done":true,"summary":"main step done"}"#,400),
                    // Generate enough history and usage to trigger L2 compaction.
                    3..=8 => {
                        slot.publish_captured(synthetic_frame(turn as u64, 0.5, turn as u8));
                        (r#"{"op":"pointer_move","x":400,"y":300}"#, 2600)
                    }
                    _ => (r#"{"done":true,"summary":"subgoal also done"}"#, 2600),
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                for ev in sse_turn_events(content, prompt_toks) {
                    let _ = tx.send(Ok(ev)).await;
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (base_url, _server) = spawn_router(app).await.unwrap();
    let transport = Arc::new(
        OpenAiCompatibleTransport::new(model_cfg(format!("{base_url}/v1")))
            .unwrap()
            .with_context_config(ContextConfig {
                context_window: Some(3200),
                max_context_images: Some(2),
                compaction_mode: CompactionMode::Deterministic,
                compaction_trigger_ratio: Some(0.75),
                keep_recent_images: Some(1),
            })
            .unwrap(),
    );
    let brain = Arc::new(SessionBrain::new(
        "sess_subgoal",
        DeployMode::Local,
        Arc::new(node),
        transport,
    ));

    let (sse_rx, task_handle) = spawn_task_bg(&brain, "Primary workflow", 12, 10);

    // Wait until Turn 1 is actively mid-batch inside blocked PointerMove.
    tokio::time::timeout(Duration::from_secs(5), block_started.notified())
        .await
        .expect("Turn 1 should enter blocked atom");

    // Submit non-disruptive AddSubgoal while Turn 1 batch is blocked.
    let sub_resp = brain
        .steer(SteerRequest {
            instruction: "Also check unread badge".to_string(),
            mode: SteerMode::AddSubgoal,
        })
        .unwrap();
    assert!(sub_resp.accepted);
    assert_eq!(sub_resp.mode, SteerMode::AddSubgoal);

    // Give runtime 80ms — AddSubgoal MUST NOT abort or trigger KeyUp(Shift) via emergency_stop!
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !ops.lock()
            .unwrap()
            .iter()
            .any(|op| matches!(op, AtomOp::KeyUp { .. })),
        "AddSubgoal must NEVER interrupt in-flight atoms or trigger emergency_stop"
    );

    // Release Turn 1's blocked atom so the model can confirm the action before subgoal handoff.
    block_release.notify_waiters();

    let term = collect_terminal(sse_rx).await;
    task_handle.await.unwrap();
    assert!(matches!(term, SseEvent::TaskCompleted { .. }));
    assert!(
        brain.status().compaction_count > 0,
        "L2 compaction should have triggered during Turns 2..8"
    );

    let bodies = captured_bodies.lock().unwrap();
    assert!(bodies[1].to_string().contains("post_action_observation"));
    let t2_texts = all_message_texts(&bodies[2]);
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("subtask_completed: main step done")),
        "Turn 3 should carry subtask_completed note"
    );
    assert!(
        t2_texts
            .iter()
            .any(|t| t.contains("user_subgoal: Also check unread badge")),
        "Turn 3 should carry user_subgoal"
    );
    // Final turn after L2 compaction must STILL keep pinned user_subgoal!
    let last_texts = all_message_texts(bodies.last().unwrap());
    assert!(
        last_texts
            .iter()
            .any(|t| t.contains("user_subgoal: Also check unread badge")),
        "pinned user_subgoal must survive L2 deterministic compaction"
    );
}

#[tokio::test]
async fn enqueue_relays_sequentially_in_continue_mode_and_stop_clears_pending_queue() {
    let (node, slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(NoopDriver));
    slot.publish_captured(synthetic_frame(1, 0.5, 1));

    let captured_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let turn_entered = Arc::new(Notify::new());
    let turn_release = Arc::new(Notify::new());
    let bodies_srv = Arc::clone(&captured_bodies);
    let turns_srv = Arc::clone(&turn_counter);
    let enter_srv = Arc::clone(&turn_entered);
    let rel_srv = Arc::clone(&turn_release);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = Arc::clone(&bodies_srv);
            let turns = Arc::clone(&turns_srv);
            let enter = Arc::clone(&enter_srv);
            let rel = Arc::clone(&rel_srv);
            async move {
                bodies.lock().unwrap().push(body);
                let turn = turns.fetch_add(1, Ordering::SeqCst) + 1;
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                if turn == 1 || turn == 3 {
                    enter.notify_waiters();
                    tokio::spawn(async move {
                        rel.notified().await;
                        for ev in sse_turn_events(
                            &format!(r#"{{"done":true,"summary":"turn {turn} complete"}}"#),
                            150,
                        ) {
                            let _ = tx.send(Ok(ev)).await;
                        }
                    });
                } else {
                    for ev in sse_turn_events(
                        &format!(r#"{{"done":true,"summary":"turn {turn} complete"}}"#),
                        150,
                    ) {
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
        "sess_enqueue",
        DeployMode::Local,
        Arc::new(node),
        transport,
    ));

    // Part A: Enqueue relays Task A -> Task B without disrupting Task A.
    let (sse_rx, h1) = spawn_task_bg(&brain, "Task A primary", 6, 3);
    tokio::time::timeout(Duration::from_secs(5), turn_entered.notified())
        .await
        .expect("Task A should reach model");

    let enq = brain
        .steer(SteerRequest {
            instruction: "Task B queued follow-up".to_string(),
            mode: SteerMode::Enqueue,
        })
        .unwrap();
    assert_eq!(enq.pending_queue_len, 1);
    assert_eq!(brain.status().pending_queue_len, 1);

    // Release Task A so it emits Done and relays cleanly into Task B.
    turn_release.notify_waiters();
    let term_a = collect_terminal(sse_rx).await;
    h1.await.unwrap();
    assert!(matches!(term_a, SseEvent::TaskCompleted { .. }));
    assert_eq!(brain.status().completed_tasks, 2);
    assert_eq!(brain.status().pending_queue_len, 0);

    // Verify Turn 2 (Task B) inherited Task A's context + task_outcome + new goal.
    {
        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let t2_texts = all_message_texts(&bodies[1]);
        assert!(t2_texts.iter().any(|t| t.contains("goal: Task A primary")));
        assert!(
            t2_texts
                .iter()
                .any(|t| t.contains("task_outcome(completed"))
        );
        assert!(
            t2_texts
                .iter()
                .any(|t| t.contains("goal: Task B queued follow-up"))
        );
    }

    // Part B: /stop cancels Task C and clears pending Task D so Task E never executes Task D.
    slot.publish_captured(synthetic_frame(2, 0.5, 2));
    let (sse_rx2, h2) = spawn_task_bg(&brain, "Task C cancelled", 6, 3);
    tokio::time::timeout(Duration::from_secs(5), turn_entered.notified())
        .await
        .expect("Task C should reach model");
    let enq2 = brain
        .steer(SteerRequest {
            instruction: "Task D must be cleared on stop".to_string(),
            mode: SteerMode::Enqueue,
        })
        .unwrap();
    assert_eq!(enq2.pending_queue_len, 1);

    brain.stop().await.unwrap();
    let term_c = collect_terminal(sse_rx2).await;
    h2.await.unwrap();
    assert!(matches!(term_c, SseEvent::TaskCancelled { .. }));
    assert_eq!(brain.status().phase, SessionPhase::Idle);
    assert_eq!(brain.status().pending_queue_len, 0);
}

#[tokio::test]
async fn mcp_run_task_with_steer_mode_steers_active_task_and_preserves_6_tool_surface() {
    let (node, slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(NoopDriver));
    slot.publish_captured(synthetic_frame(1, 0.5, 1));
    let device: Arc<dyn omni_cua_runtime::DeviceNode> = Arc::new(node);

    let turn_counter = Arc::new(AtomicUsize::new(0));
    let turn1_entered = Arc::new(Notify::new());
    let turns_srv = Arc::clone(&turn_counter);
    let t1_srv = Arc::clone(&turn1_entered);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let turns = Arc::clone(&turns_srv);
            let t1 = Arc::clone(&t1_srv);
            async move {
                let turn = turns.fetch_add(1, Ordering::SeqCst) + 1;
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                if turn == 1 {
                    t1.notify_waiters();
                    tokio::spawn(async move {
                        let _keep = tx;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    });
                } else {
                    let has_steer = all_message_texts(&body)
                        .iter()
                        .any(|t| t.contains("user_steer: Pivot via MCP"));
                    assert!(
                        has_steer,
                        "MCP steer_amend must inject user_steer directive"
                    );
                    for ev in sse_turn_events(r#"{"done":true,"summary":"mcp steer ok"}"#, 120) {
                        let _ = tx.send(Ok(ev)).await;
                    }
                }
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (model_url, _server) = spawn_router(app).await.unwrap();

    let (mut client_w, server_r) = tokio::io::duplex(16 * 1024);
    let (server_w, client_r) = tokio::io::duplex(16 * 1024);
    let factory = Arc::new(FixedDeviceFactory { device });
    let srv_handle = tokio::spawn(async move {
        serve_mcp_io(factory, BufReader::new(server_r), server_w)
            .await
            .unwrap();
    });
    let mut reader = BufReader::new(client_r);

    // 1. Verify 6-tool surface lock & steer_mode schema.
    client_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
        .await
        .unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let tools_resp: Value = serde_json::from_str(&line).unwrap();
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6);
    let run_tool = tools.iter().find(|t| t["name"] == "run_task").unwrap();
    let modes = run_tool["inputSchema"]["properties"]["steer_mode"]["enum"]
        .as_array()
        .unwrap();
    assert_eq!(modes.len(), 4);

    // 2. Create session.
    let create_req = json!({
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
                    "base_url": format!("{model_url}/v1"),
                    "coord_space": "normalized_1000",
                    "image_max_long_edge": 1280,
                    "stream": true
                }
            }
        }
    });
    client_w
        .write_all(format!("{create_req}\n").as_bytes())
        .await
        .unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let create_resp: Value = serde_json::from_str(&line).unwrap();
    let sid_payload: Value = serde_json::from_str(
        create_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let sid = sid_payload["session_id"].as_str().unwrap().to_string();

    // 3. Start Task 1 (blocks on Turn 1).
    let run_req = json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tools/call",
        "params": {
            "name": "run_task",
            "arguments": { "session_id": sid, "goal": "Initial MCP goal", "timeout_ms": 10000 }
        }
    });
    client_w
        .write_all(format!("{run_req}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), turn1_entered.notified())
        .await
        .expect("MCP Task 1 should enter model stream");

    // 4. Concurrent run_task WITHOUT steer_mode -> isError: true.
    let dup_req = json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tools/call",
        "params": {
            "name": "run_task",
            "arguments": { "session_id": sid, "goal": "Duplicate without steer_mode" }
        }
    });
    client_w
        .write_all(format!("{dup_req}\n").as_bytes())
        .await
        .unwrap();

    // 5. Concurrent run_task WITH steer_mode: "steer_amend" -> steers Task 1 to completion!
    let steer_req = json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "tools/call",
        "params": {
            "name": "run_task",
            "arguments": {
                "session_id": sid,
                "goal": "Pivot via MCP",
                "steer_mode": "steer_amend"
            }
        }
    });
    client_w
        .write_all(format!("{steer_req}\n").as_bytes())
        .await
        .unwrap();

    // Collect responses for ids 10, 11, 12 in any order.
    let mut responses = std::collections::HashMap::<u64, Value>::new();
    for _ in 0..3 {
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let val: Value = serde_json::from_str(&line).unwrap();
        responses.insert(val["id"].as_u64().unwrap(), val);
    }

    assert_eq!(responses[&11]["result"]["isError"], true);
    assert_eq!(responses[&12]["result"]["isError"], false);
    let steer_body: Value = serde_json::from_str(
        responses[&12]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(steer_body["accepted"], true);
    assert_eq!(steer_body["mode"], "steer_amend");

    assert_eq!(responses[&10]["result"]["isError"], false);
    let task_body: Value = serde_json::from_str(
        responses[&10]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(task_body["terminal_event"]["event"], "task_completed");

    drop(client_w);
    srv_handle.await.unwrap();
}
