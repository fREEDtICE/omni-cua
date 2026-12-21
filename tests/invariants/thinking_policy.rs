use axum::response::sse::{Event, Sse};
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_harness_tests::{NoopDriver, StaticScanner, spawn_router};
use omni_cua_model::{
    ModelEvent, ModelMessage, ModelTransport, ModelTurnRequest, OpenAiCompatibleTransport,
    ThinkingMode,
};
use omni_cua_protocol::{
    CoordSpace, DeployMode, DeviceEndpoint, FramePacket, ModelConfig, ModelProvider, RectNorm,
    SseEvent, StreamConfig,
};
use omni_cua_runtime::{
    DeviceFactory, DeviceFactoryError, DeviceNode, LocalDeviceNode, SessionBrain, TaskRequest,
    build_router,
};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

fn openai_sse_delta(content: &str) -> Event {
    Event::default().data(
        json!({
            "choices": [{ "delta": { "content": content } }]
        })
        .to_string(),
    )
}

async fn run_one_transport_turn(
    provider: ModelProvider,
    thinking: Option<ThinkingMode>,
    extra: Option<serde_json::Map<String, Value>>,
    extra_before_thinking: bool,
) -> Value {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen_srv = Arc::clone(&seen_srv);
            async move {
                seen_srv.lock().unwrap().push(body);
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                let _ = tx
                    .send(Ok(openai_sse_delta(r#"{"done":true,"summary":"ok"}"#)))
                    .await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (url, srv) = spawn_router(router).await.unwrap();
    let mut transport = OpenAiCompatibleTransport::new(ModelConfig {
        provider,
        model: "test-model".to_string(),
        base_url: format!("{url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap();
    if extra_before_thinking {
        if let Some(map) = extra {
            transport = transport.with_extra_body(map).unwrap();
        }
        if let Some(mode) = thinking {
            transport = transport.with_thinking(mode);
        }
    } else {
        if let Some(mode) = thinking {
            transport = transport.with_thinking(mode);
        }
        if let Some(map) = extra {
            transport = transport.with_extra_body(map).unwrap();
        }
    }
    let (tx, mut rx) = mpsc::channel::<ModelEvent>(8);
    let req = ModelTurnRequest {
        static_prefix_json: "{}".to_string(),
        messages: vec![ModelMessage {
            role: "user".to_string(),
            content: "hi".to_string(),
            image: None,
        }],
        resized_width: 1280,
        resized_height: 800,
    };
    transport.stream_turn(&req, tx).await.unwrap();
    while rx.recv().await.is_some() {}
    srv.abort();
    seen.lock().unwrap().remove(0)
}

#[tokio::test]
async fn thinking_mode_defaults_disabled_for_deepseek_and_qwen_leaves_byom_untouched_and_honors_overrides()
 {
    // 1. DeepSeek defaults to thinking disabled; explicit Enabled / ProviderDefault / extra_body work.
    let ds_default = run_one_transport_turn(ModelProvider::Deepseek, None, None, false).await;
    assert_eq!(ds_default["thinking"], json!({ "type": "disabled" }));

    let ds_enabled = run_one_transport_turn(
        ModelProvider::Deepseek,
        Some(ThinkingMode::Enabled),
        None,
        false,
    )
    .await;
    assert_eq!(ds_enabled["thinking"], json!({ "type": "enabled" }));

    let ds_prov_default = run_one_transport_turn(
        ModelProvider::Deepseek,
        Some(ThinkingMode::ProviderDefault),
        None,
        false,
    )
    .await;
    assert!(ds_prov_default.get("thinking").is_none());

    // User extra_body overrides ThinkingMode::Disabled regardless of builder call order.
    let mut override_map = serde_json::Map::new();
    override_map.insert("thinking".to_string(), json!({ "type": "enabled" }));
    let ds_override = run_one_transport_turn(
        ModelProvider::Deepseek,
        Some(ThinkingMode::Disabled),
        Some(override_map),
        true,
    )
    .await;
    assert_eq!(ds_override["thinking"], json!({ "type": "enabled" }));

    // 2. Qwen defaults to enable_thinking = false; explicit Enabled sets true.
    let qwen_default = run_one_transport_turn(ModelProvider::Qwen, None, None, false).await;
    assert_eq!(qwen_default["enable_thinking"], json!(false));

    let qwen_enabled = run_one_transport_turn(
        ModelProvider::Qwen,
        Some(ThinkingMode::Enabled),
        None,
        false,
    )
    .await;
    assert_eq!(qwen_enabled["enable_thinking"], json!(true));

    // 3. OpenaiCompatible (BYOM) never injects vendor-specific thinking keys (avoids HTTP 400).
    let byom_default =
        run_one_transport_turn(ModelProvider::OpenaiCompatible, None, None, false).await;
    assert!(byom_default.get("thinking").is_none());
    assert!(byom_default.get("enable_thinking").is_none());

    let byom_enabled = run_one_transport_turn(
        ModelProvider::OpenaiCompatible,
        Some(ThinkingMode::Enabled),
        None,
        false,
    )
    .await;
    assert!(byom_enabled.get("thinking").is_none());
    assert!(byom_enabled.get("enable_thinking").is_none());
}

struct StaticLocalFactory;

#[async_trait::async_trait]
impl DeviceFactory for StaticLocalFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        let (node, slot) = LocalDeviceNode::new(
            Arc::new(StaticScanner::macos(1280, 800, 2.0)),
            Arc::new(NoopDriver),
        );
        slot.publish(FramePacket {
            frame_seq: 1,
            ts_ms: 10,
            width: 1280,
            height: 800,
            is_keyframe: true,
            changed_ratio: 1.0,
            dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
        });
        node.attach_capture_guard(Box::new(slot));
        Ok((Arc::new(node), DeployMode::Local))
    }
}

#[tokio::test]
async fn empty_non_json_turn_retries_once_preserving_l2_prefix_and_fails_on_second_consecutive_empty_turn()
 {
    // Part A: Turn 1 emits plain prose (no JSON action); Turn 2 receives tail `protocol_reminder`
    // while `messages[0]` (L2 SealedPrefix) stays byte-for-byte identical, and completes cleanly.
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let seen_a = Arc::new(Mutex::new(Vec::<Value>::new()));
    let tc_a = Arc::clone(&turn_counter);
    let sa = Arc::clone(&seen_a);
    let vlm_a = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let tc = Arc::clone(&tc_a);
            let sa = Arc::clone(&sa);
            async move {
                let idx = tc.fetch_add(1, Ordering::SeqCst);
                sa.lock().unwrap().push(body);
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                let reply = if idx == 0 {
                    "Sure, I will open Freeform for you now."
                } else {
                    r#"{"done":true,"summary":"recovered after reminder"}"#
                };
                let _ = tx.send(Ok(openai_sse_delta(reply))).await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (vlm_url, vlm_srv) = spawn_router(vlm_a).await.unwrap();
    let (api_url, api_srv) = spawn_router(build_router(Arc::new(StaticLocalFactory)))
        .await
        .unwrap();
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "base_url": format!("{vlm_url}/v1"),
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true,
                "thinking": "enabled"
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap();
    let sse_text = client
        .post(format!("{api_url}/v1/sessions/{sid}/tasks"))
        .json(&json!({ "goal": "recover prose turn", "max_steps": 4, "timeout_ms": 10000 }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        sse_text.contains("event: task_completed"),
        "single empty prose turn must recover after 1 protocol_reminder, got:\n{sse_text}"
    );
    let calls = seen_a.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["thinking"], json!({ "type": "enabled" }));
    assert_eq!(calls[0]["messages"][0], calls[1]["messages"][0]);
    assert!(
        calls[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .starts_with("protocol_reminder:")
    );
    let _ = client
        .delete(format!("{api_url}/v1/sessions/{sid}"))
        .send()
        .await;
    api_srv.abort();
    vlm_srv.abort();

    // Part B: Two consecutive empty prose turns MUST terminate cleanly with TaskFailed (bounded).
    let seen_b = Arc::new(AtomicUsize::new(0));
    let sb = Arc::clone(&seen_b);
    let vlm_b = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let sb = Arc::clone(&sb);
            async move {
                sb.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(4);
                let _ = tx.send(Ok(openai_sse_delta("still plain prose"))).await;
                let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
                Sse::new(ReceiverStream::new(rx))
            }
        }),
    );
    let (vlm_b_url, vlm_b_srv) = spawn_router(vlm_b).await.unwrap();
    let (node, slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(1280, 800, 2.0)),
        Arc::new(NoopDriver),
    );
    slot.publish(FramePacket {
        frame_seq: 1,
        ts_ms: 10,
        width: 1280,
        height: 800,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
    });
    let transport = OpenAiCompatibleTransport::new(ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".to_string(),
        base_url: format!("{vlm_b_url}/v1"),
        api_key_env: None,
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    })
    .unwrap();
    let brain = SessionBrain::new(
        "sess_empty_fail",
        DeployMode::Local,
        Arc::new(node),
        Arc::new(transport),
    );
    let (sse_tx, mut sse_rx) = mpsc::channel(16);
    let (_ctx, crx) = watch::channel(false);
    brain
        .run_task(
            TaskRequest {
                goal: "fail on repeated prose".to_string(),
                max_steps: 4,
                timeout_ms: 10_000,
                dry_run: false,
                max_stagnant_steps: 3,
                stream_config: StreamConfig::default(),
                context_mode: Default::default(),
            },
            sse_tx,
            crx,
        )
        .await;
    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    assert_eq!(seen_b.load(Ordering::SeqCst), 2);
    assert!(matches!(events.last(), Some(SseEvent::TaskFailed { .. })));
    vlm_b_srv.abort();
}
