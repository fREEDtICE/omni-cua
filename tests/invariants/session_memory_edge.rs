use async_trait::async_trait;
use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_action::SystemScanner;
use omni_cua_action::scanner::ScanError;
use omni_cua_capture::{CapturedFrame, EncodedFrameImage};
use omni_cua_harness_tests::{NoopDriver, StaticScanner, spawn_router};
use omni_cua_model::{CompactionMode, ContextConfig, OpenAiCompatibleTransport};
use omni_cua_protocol::{
    AppInfo, CoordSpace, DeployMode, FramePacket, ModelConfig, ModelProvider, RectNorm,
    ScanRequest, ScanResult, SseEvent, StreamConfig,
};
use omni_cua_runtime::{ContextMode, LocalDeviceNode, SessionBrain, SessionPhase, TaskRequest};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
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

fn sse_events(content: &str, prompt_tokens: u64) -> Vec<Event> {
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
                    "completion_tokens": 20
                }
            })
            .to_string(),
        ),
        Event::default().data("[DONE]"),
    ]
}

fn extract_texts(body: &Value) -> Vec<String> {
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

fn base_model_cfg(base_url: String, api_key_env: Option<String>) -> ModelConfig {
    ModelConfig {
        provider: ModelProvider::OpenaiCompatible,
        model: "qwen2.5vl:7b".to_string(),
        base_url,
        api_key_env,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    }
}

async fn run_task(brain: &SessionBrain, goal: &str, mode: ContextMode, max_steps: u32) -> SseEvent {
    let (sse_tx, mut sse_rx) = mpsc::channel(32);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    brain
        .run_task(
            TaskRequest {
                goal: goal.to_string(),
                max_steps,
                timeout_ms: 10_000,
                dry_run: false,
                max_stagnant_steps: 3,
                stream_config: StreamConfig::default(),
                context_mode: mode,
            },
            sse_tx,
            cancel_rx,
        )
        .await;
    let mut terminal = None;
    while let Some(ev) = sse_rx.recv().await {
        if ev.is_terminal() {
            terminal = Some(ev);
        }
    }
    terminal.expect("task must emit explicit terminal SSE event")
}

struct QueryBigAppsScanner {
    base: StaticScanner,
}

#[async_trait]
impl SystemScanner for QueryBigAppsScanner {
    async fn scan(&self, req: &ScanRequest) -> Result<ScanResult, ScanError> {
        let mut profile = self.base.profile.clone();
        if req.app_query.as_deref() == Some("large") {
            profile.installed_apps = (0..120)
                .map(|i| AppInfo {
                    id: format!("com.example.largeapp{i:03}.bundle.identifier"),
                    name: format!("Large Example Application Number {i:03}"),
                    category: Some("productivity".to_string()),
                })
                .collect();
        }
        Ok(ScanResult { profile })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_scan_apps_after_send_is_counted_in_next_turn_budget_and_triggers_compaction() {
    // Initial profile is compact (~2200 tokens on Turn 1); streaming `scan_apps("large")` appends
    // ~14 KB JSON (~4800 tokens) mid-stream BEFORE `Usage(1500)` arrives.
    let scanner = QueryBigAppsScanner {
        base: StaticScanner::macos(640, 400, 1.0),
    };
    let (node, slot) = LocalDeviceNode::new(Arc::new(scanner), Arc::new(NoopDriver));
    slot.publish_captured(synthetic_frame(1, 1));

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    if step == 0 {
                        // Emit read-only scan_apps("large"), pause briefly so runtime appends
                        // 14KB scan feedback during streaming BEFORE Usage(1500) arrives.
                        let _ = tx
                            .send(Ok(Event::default().data(
                                json!({
                                    "choices": [{
                                        "delta": { "content": r#"{"atoms":[{"op":"scan_apps","query":"large"}]}"# }
                                    }]
                                })
                                .to_string(),
                            )))
                            .await;
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        let _ = tx
                            .send(Ok(Event::default().data(
                                json!({
                                    "choices": [],
                                    "usage": {
                                        "prompt_tokens": 1500,
                                        "prompt_cache_hit_tokens": 500,
                                        "completion_tokens": 18
                                    }
                                })
                                .to_string(),
                            )))
                            .await;
                        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                    } else {
                        for ev in sse_events(r#"{"done":true,"summary":"scan-compacted-ok"}"#, 1800)
                        {
                            let _ = tx.send(Ok(ev)).await;
                        }
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let (url, srv) = spawn_router(router).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(base_model_cfg(format!("{url}/v1"), None))
        .unwrap()
        .with_context_config(ContextConfig {
            context_window: Some(4_800),
            max_context_images: None,
            compaction_mode: CompactionMode::Deterministic,
            compaction_trigger_ratio: Some(0.75),
            keep_recent_images: Some(1),
        })
        .unwrap();
    let brain = SessionBrain::new(
        "sess_stream_anchor",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    let term = run_task(&brain, "scan installed apps", ContextMode::Continue, 4).await;
    srv.abort();

    // Even though Turn 1's Usage reported only 1500 tokens, the ~4000-token `scan_apps_result`
    // appended mid-stream BEFORE Usage arrived MUST be counted on Turn 2 (`1500 + ~4000 > 4800`),
    // tripping the hard guard instead of blindly posting an oversized Turn 2 request.
    match term {
        SseEvent::TaskFailed { reason, .. } => {
            assert!(
                reason.contains("context_window") && reason.contains("too small"),
                "expected context_window hard-guard failure, got: {reason}"
            );
        }
        other => {
            panic!("expected TaskFailed from hard guard on oversized scan_apps, got: {other:?}")
        }
    }
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(
        bodies.len(),
        1,
        "oversized Turn 2 must be blocked before hitting upstream model"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn noop_l1_preserves_upstream_usage_anchor_to_trigger_l2_ledger_compaction() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_frame(1, 1));

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);
    let slot_srv = Arc::clone(&slot);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            let slot_srv = Arc::clone(&slot_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                let (content, prompt_tokens) = match step {
                    0 => (
                        r#"{"atoms":[{"op":"text_input","text":"a"}],"raw_macro":"s1"}"#,
                        2200,
                    ),
                    // Turn 1 reports 3800 (>= 0.75 * 4096 = 3072) while only 2 images exist
                    // (so L1 with keep_recent_images=2 drops 0 images!).
                    1 => (r#"{"atoms":[{"op":"scan_device"}],"raw_macro":"s2"}"#, 3800),
                    _ => (r#"{"done":true,"summary":"noop-l1-folded"}"#, 2100),
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    for ev in sse_events(content, prompt_tokens) {
                        let _ = tx.send(Ok(ev)).await;
                    }
                    if step == 0 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        slot_srv.publish_captured(synthetic_frame(2, 2));
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let (url, srv) = spawn_router(router).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(base_model_cfg(format!("{url}/v1"), None))
        .unwrap()
        .with_context_config(ContextConfig {
            context_window: Some(4_096),
            max_context_images: None,
            compaction_mode: CompactionMode::Deterministic,
            compaction_trigger_ratio: Some(0.75),
            keep_recent_images: Some(2),
        })
        .unwrap();
    let brain = SessionBrain::new(
        "sess_noop_l1",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    assert!(matches!(
        run_task(&brain, "short goal", ContextMode::Continue, 6).await,
        SseEvent::TaskCompleted { .. }
    ));
    srv.abort();

    assert!(
        brain.status().compaction_count >= 1,
        "no-op L1 must keep usage_anchor and trigger L2 ledger compaction"
    );
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 3);
    let turn3_texts = extract_texts(&bodies[2]);
    assert!(
        turn3_texts
            .iter()
            .any(|t| t.starts_with("compacted_session_ledger(")),
        "expected Turn 3 to contain compacted_session_ledger after no-op L1, got: {turn3_texts:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_epoch_l2_compaction_carries_forward_prior_ledger_milestones() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_frame(1, 1));

    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);
    let slot_srv = Arc::clone(&slot);

    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            let turn_srv = Arc::clone(&turn_srv);
            let slot_srv = Arc::clone(&slot_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                let pad = "p".repeat(1200);
                let (content, prompt_tokens, emit_frame) = match step {
                    0 => (
                        format!(
                            r#"{{"atoms":[{{"op":"text_input","text":"1"}}],"raw_macro":"e1_{pad}"}}"#
                        ),
                        3400,
                        Some(2_u64),
                    ),
                    1 => (
                        r#"{"done":true,"summary":"epoch1-milestone-alpha"}"#.to_string(),
                        3400,
                        None,
                    ),
                    2 => (
                        format!(
                            r#"{{"atoms":[{{"op":"text_input","text":"2"}}],"raw_macro":"e2_{pad}"}}"#
                        ),
                        3400,
                        Some(4_u64),
                    ),
                    _ => (
                        r#"{"done":true,"summary":"epoch2-milestone-beta"}"#.to_string(),
                        2200,
                        None,
                    ),
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    for ev in sse_events(&content, prompt_tokens) {
                        let _ = tx.send(Ok(ev)).await;
                    }
                    if let Some(seq) = emit_frame {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        slot_srv.publish_captured(synthetic_frame(seq, seq as u8));
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let (url, srv) = spawn_router(router).await.unwrap();
    let transport = OpenAiCompatibleTransport::new(base_model_cfg(format!("{url}/v1"), None))
        .unwrap()
        .with_context_config(ContextConfig {
            context_window: Some(4_096),
            max_context_images: None,
            compaction_mode: CompactionMode::Deterministic,
            compaction_trigger_ratio: Some(0.75),
            keep_recent_images: Some(1),
        })
        .unwrap();
    let brain = SessionBrain::new(
        "sess_multi_epoch",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );

    assert!(matches!(
        run_task(&brain, "epoch1 goal", ContextMode::Continue, 4).await,
        SseEvent::TaskCompleted { .. }
    ));
    slot.publish_captured(synthetic_frame(3, 3));
    assert!(matches!(
        run_task(&brain, "epoch2 goal", ContextMode::Continue, 4).await,
        SseEvent::TaskCompleted { .. }
    ));
    srv.abort();

    assert!(
        brain.status().compaction_count >= 2,
        "expected >=2 compaction epochs, got {}",
        brain.status().compaction_count
    );
    let bodies = seen.lock().unwrap().clone();
    let final_texts = extract_texts(bodies.last().unwrap());
    let ledger = final_texts
        .iter()
        .find(|t| t.starts_with("compacted_session_ledger("))
        .expect("final turn must contain Epoch 2 ledger");
    assert!(
        ledger.contains("epoch1-milestone-alpha"),
        "Epoch 2 ledger must carry forward Epoch 1 milestone, got: {ledger}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_status_redacts_secrets_in_goal_and_macro_and_stays_closed_after_shutdown() {
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        Arc::new(NoopDriver),
    );
    let slot = Arc::new(slot);
    slot.publish_captured(synthetic_frame(1, 1));

    // Construct synthetic test tokens dynamically so no secret-shaped literal is tracked in git.
    let goal_tok = format!("{}leakedGoalSecret123456", "sk-proj-");
    let macro_tok = format!("{}leaked_macro_tok_987654321", "Bearer ");
    let summary_tok = format!("{}leakedSummarySecret99999", "sk-proj-");
    let macro_tok_srv = macro_tok.clone();
    let summary_tok_srv = summary_tok.clone();

    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);
    let slot_srv = Arc::clone(&slot);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let turn_srv = Arc::clone(&turn_srv);
            let slot_srv = Arc::clone(&slot_srv);
            let macro_tok_srv = macro_tok_srv.clone();
            let summary_tok_srv = summary_tok_srv.clone();
            async move {
                let step = turn_srv.fetch_add(1, Ordering::SeqCst);
                let content = if step == 0 {
                    format!(
                        r#"{{"atoms":[{{"op":"text_input","text":"hi"}}],"raw_macro":"{macro_tok_srv}"}}"#
                    )
                } else {
                    format!(r#"{{"done":true,"summary":"used {summary_tok_srv}"}}"#)
                };
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                tokio::spawn(async move {
                    for ev in sse_events(&content, 1200) {
                        let _ = tx.send(Ok(ev)).await;
                    }
                    if step == 0 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        slot_srv.publish_captured(synthetic_frame(2, 2));
                    }
                });
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );

    let (url, srv) = spawn_router(router).await.unwrap();
    let transport =
        OpenAiCompatibleTransport::new(base_model_cfg(format!("{url}/v1"), None)).unwrap();
    let brain = SessionBrain::new(
        "sess_redact_status",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );

    let term = run_task(
        &brain,
        &format!("sign in with {goal_tok}"),
        ContextMode::Continue,
        4,
    )
    .await;
    srv.abort();
    assert!(matches!(term, SseEvent::TaskCompleted { .. }));

    let status_json = serde_json::to_string(&brain.status()).unwrap();
    assert!(!status_json.contains(&goal_tok));
    assert!(!status_json.contains("leaked_macro_tok_987654321"));
    assert!(!status_json.contains(&summary_tok));

    brain.shutdown().await;
    let closed_status = brain.status();
    assert_eq!(closed_status.phase, SessionPhase::Closed);
    assert!(closed_status.active_goal.is_none());
}
