//! External HTTP fault injection for E2E-08, 13, 14, 15, 19, 21 and 22.
use crate::ChildKillGuard;
use crate::e2e_harness::*;
use axum::{
    Json, Router,
    extract::Request,
    middleware::{self, Next},
    response::{IntoResponse, Sse},
    routing::post,
};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);
type Turn = (Value, oneshot::Sender<String>);

#[derive(Clone)]
pub(super) struct Fault {
    pub(super) extra_delta: Option<&'static str>,
    pub(super) model_tail_delay: Duration,
    pub(super) delay: &'static str,
    pub(super) stop_error: Option<StatusCode>,
    pub(super) stopping: Arc<Notify>,
    pub(super) resume: Arc<tokio::sync::Semaphore>,
}

impl Default for Fault {
    fn default() -> Self {
        Self {
            extra_delta: None,
            model_tail_delay: Duration::ZERO,
            delay: "",
            stop_error: None,
            stopping: Arc::default(),
            resume: Arc::new(tokio::sync::Semaphore::new(0)),
        }
    }
}

pub(super) struct Session {
    pub(super) client: Client,
    pub(super) url: String,
    turns: mpsc::UnboundedReceiver<Turn>,
    _server: ChildKillGuard,
    node: tokio::task::JoinHandle<()>,
    model: tokio::task::JoinHandle<()>,
    pub(super) token: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.node.abort();
        self.model.abort();
    }
}

impl Session {
    async fn new(dev: MockRemoteDevice, fault: Fault) -> Self {
        Self::attach(build_external_device_router(dev), fault).await
    }

    pub(super) async fn attach(router: Router, fault: Fault) -> Self {
        Self::attach_model(router, fault, "normalized_1", json!({})).await
    }

    pub(super) async fn attach_model(
        router: Router,
        fault: Fault,
        coords: &str,
        options: Value,
    ) -> Self {
        let tail = fault.model_tail_delay;
        let extra = fault.extra_delta;
        let node_router = router.layer(middleware::from_fn(move |req: Request, next: Next| {
            let fault = fault.clone();
            async move {
                let path = req.uri().path().to_owned();
                // Always forward first: fault injection never suppresses a real input release.
                let response = next.run(req).await;
                if !fault.delay.is_empty() && path.ends_with(fault.delay) {
                    fault.stopping.notify_one();
                    if let Ok(Ok(permit)) =
                        timeout(Duration::from_secs(2), fault.resume.acquire()).await
                    {
                        permit.forget();
                    }
                }
                if path.ends_with("/stop")
                    && let Some(status) = fault.stop_error
                {
                    (status, Json(json!({"stopped":false}))).into_response()
                } else {
                    response
                }
            }
        }));
        let (node_url, node) = spawn_http_router(node_router).await;
        let (tx, turns) = mpsc::unbounded_channel::<Turn>();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    let (reply, rx) = oneshot::channel();
                    tx.send((body, reply)).unwrap();
                    let data = rx.await.unwrap_or_default();
                    use tokio_stream::StreamExt;
                    let mut events = openai_sse_events(&data, 1000);
                    if let Some(content) = extra {
                        events.insert(1, openai_sse_events(content, 0).remove(0));
                    }
                    let events = tokio_stream::iter(events.into_iter().enumerate());
                    Sse::new(events.then(move |(i, event)| async move {
                        if i == 2 && !tail.is_zero() {
                            tokio::time::sleep(tail).await;
                        }
                        Ok::<_, Infallible>(event)
                    }))
                }
            }),
        );
        let (model_url, model) = spawn_http_router(router).await;
        let token = format!(
            "fixture-{:?}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let (api, _server) = spawn_with_env(None, &[("TEST_SESSION_TOKEN", &token)]);
        let client = Client::builder().timeout(LIMIT).build().unwrap();
        let mut config = json!({
            "remote_node_url":node_url,
            "model":{"provider":"openai_compatible","model":"test","base_url":format!("{model_url}/v1"),
                "api_key_env":"TEST_SESSION_TOKEN","coord_space":coords,"image_max_long_edge":640,"stream":true}
        });
        for (key, value) in options.as_object().unwrap() {
            config["model"][key] = value.clone();
        }
        let session: Value = client
            .post(format!("{api}/v1/sessions"))
            .json(&config)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let url = format!(
            "{api}/v1/sessions/{}",
            session["session_id"].as_str().unwrap()
        );
        Self {
            url,
            client,
            turns,
            node,
            model,
            _server,
            token,
        }
    }

    pub(super) fn task(&self, goal: &str, timeout_ms: u64) -> tokio::task::JoinHandle<String> {
        let req = self
            .client
            .post(format!("{}/tasks", self.url))
            .json(&json!({"goal":goal,"timeout_ms":timeout_ms}));
        tokio::spawn(async move {
            req.send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap()
        })
    }

    pub(super) async fn turn(&mut self) -> Turn {
        timeout(LIMIT, self.turns.recv()).await.unwrap().unwrap()
    }

    pub(super) async fn steer(&self, mode: &str, instruction: &str) -> StatusCode {
        self.client
            .post(format!("{}/steer", self.url))
            .json(&json!({"mode":mode,"instruction":instruction}))
            .send()
            .await
            .unwrap()
            .status()
    }

    pub(super) async fn status(&self) -> Value {
        self.client
            .get(format!("{}/status", self.url))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

fn done() -> String {
    json!({"done":true,"summary":"ready"}).to_string()
}

// E2E-01 and 16 field failures. Even the valid prefix of a malformed batch
// must stay on the model side of the device boundary.
#[tokio::test]
async fn e2e_01_16_invalid_multi_character_keys_do_not_execute_a_partial_batch() {
    for key in ["end", "home"] {
        let dev = MockRemoteDevice::new();
        let mut session = Session::new(dev.clone(), Fault::default()).await;
        let task = session.task("use a shortcut", 4000);
        let batch = json!({"atoms":[
            {"op":"key_down","key":"primary"},
            {"op":"key_down","key":{"char":key}},
            {"op":"key_up","key":{"char":key}},
            {"op":"key_up","key":"primary"}
        ]});
        session.turn().await.1.send(batch.to_string()).unwrap();
        let events = assert_terminal(&task.await.unwrap(), "task_failed");
        assert!(
            events.last().unwrap()["reason"]
                .as_str()
                .unwrap()
                .contains("malformed action")
        );
        assert!(dev.received.lock().unwrap().is_empty());
        assert_eq!(session.status().await["completed_tasks"], 0);
    }
}

#[tokio::test]
async fn e2e_08_sse_scrubs_actions_and_completion_without_changing_device_input() {
    let dev = MockRemoteDevice::new();
    let mut session = Session::new(dev.clone(), Fault::default()).await;
    let task = session.task("type locally", 4000);
    let (_, reply) = session.turn().await;
    let marker = format!("{}syntheticPrefix123456", "sk-proj-");
    let text = format!("{} {marker}", session.token);
    let batch = json!({"atoms":[{"op":"text_input","text":text}],"raw_macro":text});
    let summary = json!({"done":true,"summary":text});
    reply.send(format!("{batch}\n{summary}")).unwrap();
    let (observed, decision) = session.turn().await;
    assert!(observed.to_string().contains("post_action_observation"));
    decision.send(summary.to_string()).unwrap();
    let stream = task.await.unwrap();
    assert_eq!(dev.executed_ops.lock().unwrap().as_slice(), ["text_input"]);
    assert_eq!(dev.received.lock().unwrap()[0]["text"], text);
    assert!(!stream.contains(&session.token) && !stream.contains(&marker));
    let events = assert_terminal(&stream, "task_completed");
    let planned = events
        .iter()
        .find(|e| e["event"] == "action_planned")
        .unwrap();
    for value in [
        &planned["atoms"][0]["text"],
        &planned["raw_macro"],
        &events.last().unwrap()["summary"],
    ] {
        assert_eq!(value, "[REDACTED] [REDACTED]");
    }
}

#[tokio::test]
async fn e2e_19_21_status_never_contains_inline_images_in_goal_steer_or_ledger() {
    let mut session = Session::new(MockRemoteDevice::new(), Fault::default()).await;
    let payload = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB";
    let goal = format!("识别 data:image/png;base64,{payload} 继续");
    let task = session.task(&goal, 4000);
    let (_, _pending) = session.turn().await;
    let before = session.status().await;
    assert_eq!(
        session
            .steer(
                "steer_amend",
                &format!("new DATA:IMAGE/JPEG;BASE64,{payload}")
            )
            .await,
        StatusCode::OK
    );
    let (_, reply) = session.turn().await;
    let during = session.status().await;
    reply
        .send(json!({"done":true,"summary":goal}).to_string())
        .unwrap();
    assert_terminal(&task.await.unwrap(), "task_completed");
    assert!(before["active_goal"].as_str().unwrap().contains("识别"));
    assert!(during["active_goal"].as_str().unwrap().contains("new"));
    for status in [before, during, session.status().await] {
        assert!(!status.to_string().contains(payload));
        assert!(
            !status
                .to_string()
                .to_ascii_lowercase()
                .contains("data:image/")
        );
    }
}

async fn check_deadline(stage: &'static str) {
    let fault = Fault {
        delay: stage,
        ..Default::default()
    };
    let mut session = Session::new(MockRemoteDevice::new(), fault.clone()).await;
    deadline(&mut session, &fault, 150).await;
}

pub(super) async fn deadline(session: &mut Session, fault: &Fault, ms: u64) {
    let task = session.task("deadline", ms);
    timeout(LIMIT, fault.stopping.notified()).await.unwrap();
    let stream = timeout(Duration::from_millis(ms + 600), task)
        .await
        .expect("initialization ignored timeout_ms")
        .unwrap();
    let events = assert_terminal(&stream, "task_failed");
    assert!(
        events.last().unwrap()["reason"]
            .as_str()
            .unwrap()
            .contains("timeout_ms")
    );
    assert!(!stream.contains("session_ready"));
    assert!(session.turns.try_recv().is_err());
}

#[tokio::test]
async fn e2e_15_scan_is_bounded_by_task_deadline() {
    check_deadline("/scan").await
}
#[tokio::test]
async fn e2e_15_subscribe_is_bounded_by_task_deadline() {
    check_deadline("/frames").await
}

#[tokio::test]
async fn e2e_21_stop_failure_aborts_replanning_and_never_completes() {
    for mode in ["preempt_reset", "steer_amend"] {
        let mut session = Session::new(
            MockRemoteDevice::new(),
            Fault {
                stop_error: Some(StatusCode::SERVICE_UNAVAILABLE),
                ..Default::default()
            },
        )
        .await;
        let mut task = session.task("first", 4000);
        let (_, _pending) = session.turn().await;
        assert_eq!(session.steer(mode, "pivot").await, StatusCode::OK);
        let stream = tokio::select! {
            s=&mut task=>s.unwrap(),
            _=session.turn()=>panic!("new model call after failed emergency_stop"),
        };
        let events = assert_terminal(&stream, "task_failed");
        assert!(
            events.last().unwrap()["reason"]
                .as_str()
                .unwrap()
                .contains("emergency_stop")
        );
        assert_eq!(session.status().await["completed_tasks"], 0);
    }
}

#[tokio::test]
async fn e2e_13_stop_must_be_acknowledged_before_success() {
    for code in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK] {
        let mut session = Session::new(
            MockRemoteDevice::new(),
            Fault {
                stop_error: Some(code),
                ..Default::default()
            },
        )
        .await;
        let task = session.task("finish", 4000);
        session.turn().await.1.send(done()).unwrap();
        assert_terminal(&task.await.unwrap(), "task_failed");
        assert_eq!(session.status().await["completed_tasks"], 0);
    }
}

#[tokio::test]
async fn e2e_22_stop_clears_queue_and_terminal_cleanup_rejects_steer() {
    let fault = Fault {
        delay: "/stop",
        ..Default::default()
    };
    let mut session = Session::new(MockRemoteDevice::new(), fault.clone()).await;
    let task = session.task("cancel me", 4000);
    let (_, _pending) = session.turn().await;
    assert_eq!(
        session.steer("enqueue", "discard this queued goal").await,
        StatusCode::OK
    );
    let stop = session.client.post(format!("{}/stop", session.url)).send();
    let stop = tokio::spawn(stop);
    timeout(LIMIT, fault.stopping.notified()).await.unwrap();
    assert_eq!(
        session.steer("enqueue", "too late").await,
        StatusCode::CONFLICT
    );
    fault.resume.add_permits(2);
    assert_eq!(stop.await.unwrap().unwrap().status(), StatusCode::OK);
    assert_terminal(&task.await.unwrap(), "task_cancelled");
    assert_eq!(session.status().await["pending_queue_len"], 0);
    let _ = tokio::time::timeout(Duration::ZERO, fault.stopping.notified()).await;
    let task = session.task("new task", 4000);
    let (body, reply) = session.turn().await;
    assert!(!body.to_string().contains("discard this queued goal"));
    reply.send(done()).unwrap();
    timeout(LIMIT, fault.stopping.notified()).await.unwrap();
    assert_eq!(
        session.steer("enqueue", "also too late").await,
        StatusCode::CONFLICT
    );
    fault.resume.add_permits(1);
    assert_terminal(&task.await.unwrap(), "task_completed");
}

#[tokio::test]
async fn e2e_19_strip_raw_images_but_preserve_following_conclusions_on_continue() {
    let mut session = Session::new(MockRemoteDevice::new(), Fault::default()).await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let goal = format!("image_base64: {png} and {png} 再识别");
    let task = session.task(&goal, 4000);
    let (_, reply) = session.turn().await;
    let before = session.status().await;
    let summary = format!("data:image/png;base64,{png} Result: OCR_CODE_4759");
    reply
        .send(json!({"done":true,"summary":summary}).to_string())
        .unwrap();
    assert_terminal(&task.await.unwrap(), "task_completed");
    for status in [before, session.status().await] {
        assert!(!status.to_string().contains("iVBORw0K"));
        assert!(!status.to_string().contains("ASUVORK5CYII"));
        assert!(status.to_string().contains("再识别"));
    }
    let task = session.task("read previous result", 4000);
    let (body, reply) = session.turn().await;
    assert!(
        message_texts(&body)
            .iter()
            .any(|s| s.contains("task_outcome(completed)") && s.contains("OCR_CODE_4759"))
    );
    reply.send(done()).unwrap();
    assert_terminal(&task.await.unwrap(), "task_completed");
}

#[tokio::test]
async fn e2e_19_raw_bmp_hidden_even_without_a_mime_marker() {
    let mut session = Session::new(MockRemoteDevice::new(), Fault::default()).await;
    let bmp =
        "Qk1CAAAAAAAAADYAAAAoAAAAAwAAAAEAAAABABgAAAAAAAwAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let task = session.task(bmp, 4000);
    let (_, reply) = session.turn().await;
    let before = session.status().await;
    reply.send(done()).unwrap();
    assert_terminal(&task.await.unwrap(), "task_completed");
    for status in [before, session.status().await] {
        assert!(!status.to_string().contains("Qk1CAAAA"));
        assert!(!status.to_string().contains("AAAAAwAA"));
    }
}

#[tokio::test]
async fn e2e_19_continue_retains_conclusion_after_unpadded_image_and_newline() {
    let mut session = Session::new(MockRemoteDevice::new(), Fault::default()).await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGQCAAAIAAQ24LCmAAAAAElFTkSuQmCC";
    let task = session.task("recognize", 4000);
    let summary = format!("data:image/png;base64,{png}\nOCR_CODE_4759");
    session
        .turn()
        .await
        .1
        .send(json!({"done":true,"summary":summary}).to_string())
        .unwrap();
    assert_terminal(&task.await.unwrap(), "task_completed");
    assert!(!session.status().await.to_string().contains("iVBORw0K"));
    let task = session.task("continue", 4000);
    let (body, reply) = session.turn().await;
    reply.send(done()).unwrap();
    assert_terminal(&task.await.unwrap(), "task_completed");
    assert!(
        message_texts(&body)
            .iter()
            .any(|s| s.contains("task_outcome(completed)") && s.contains("OCR_CODE_4759"))
    );
}

#[tokio::test]
async fn e2e_19_short_and_wrapped_images_hidden_in_goal_and_ledger() {
    let mut session = Session::new(MockRemoteDevice::new(), Fault::default()).await;
    let goal = "Compare UDYKMSAxCjI1NQr/AAA= iVBORw0KGgoAAAAN SUhEUgAAAAEAAAAB CAIAAACQd1PeAAAA DElEQVR4nGNgYGQC AAAIAAQ24LCmAAAA AElFTkSuQmCC";
    let task = session.task(goal, 4000);
    let (_, reply) = session.turn().await;
    let before = session.status().await;
    let summary = "result <iV BO\tRw0K\nGgoAAAAN SUhEUgAAAAEAAAAB CAIAAACQd1PeAAAA DElEQVR4nGNgYGQC AAAIAAQ24LCmAAAA AElFTkSuQmCC>";
    reply
        .send(json!({"done":true,"summary":summary}).to_string())
        .unwrap();
    assert_terminal(&task.await.unwrap(), "task_completed");
    for status in [before, session.status().await] {
        let public = status.to_string();
        assert!(public.contains("Compare"));
        for marker in ["UDYK", "NQr/", "iVBOR", "iV BO", "SUhEUg", "AElFTk"] {
            assert!(!public.contains(marker), "image fragment {marker}");
        }
    }
}

#[tokio::test]
async fn e2e_14_stop_error_keeps_stagnation_and_original_reason() {
    let dev = MockRemoteDevice::new();
    let mut session = Session::new(
        dev.clone(),
        Fault {
            stop_error: Some(StatusCode::OK),
            ..Default::default()
        },
    )
    .await;
    let task = session.task("repeat on stationary screen", 4500);
    for step in 0..3 {
        let (body, reply) = session.turn().await;
        let texts = message_texts(&body);
        let observations: Vec<_> = texts
            .iter()
            .filter(|s| s.starts_with("post_action_observation: latest_available"))
            .collect();
        assert_eq!(observations.len(), step);
        for observation in observations {
            assert!(observation.contains("may predate"));
            assert!(observation.contains("frame_seq=1"));
        }
        reply
            .send(json!({"op":"text_input","text":"try"}).to_string())
            .unwrap();
    }
    let (after, reply) = session.turn().await;
    assert_eq!(
        message_texts(&after)
            .iter()
            .filter(|s| s.starts_with("post_action_observation:"))
            .count(),
        3
    );
    reply
        .send(json!({"stagnated":"unchanged submit screen"}).to_string())
        .unwrap();
    let events = assert_terminal(&task.await.unwrap(), "task_stagnated");
    let end = events.last().unwrap();
    assert_eq!(end["total_steps"], 3);
    assert_eq!(
        dev.executed_ops.lock().unwrap().as_slice(),
        ["text_input"; 3]
    );
    let reason = end["reason"].as_str().unwrap();
    assert!(reason.contains("unchanged") && reason.contains("emergency_stop failed"));
    assert!(session.turns.try_recv().is_err());
    let status = session.status().await;
    assert_eq!(status["completed_tasks"], 0);
    assert!(
        status["recent_ledger"]
            .to_string()
            .contains("task_outcome(stagnated)")
    );
}

#[tokio::test]
async fn e2e_13_cancel_keeps_outcome_and_exposes_missing_release_confirmation() {
    let mut session = Session::new(
        MockRemoteDevice::new(),
        Fault {
            stop_error: Some(StatusCode::OK),
            ..Default::default()
        },
    )
    .await;
    let task = session.task("cancel while waiting", 4000);
    let (_, _pending) = session.turn().await;
    let stop = session
        .client
        .post(format!("{}/stop", session.url))
        .send()
        .await
        .unwrap();
    assert!(!stop.status().is_success());
    let events = assert_terminal(&task.await.unwrap(), "task_cancelled");
    assert!(
        events.last().unwrap()["reason"]
            .as_str()
            .unwrap()
            .contains("emergency_stop failed")
    );
    assert_eq!(session.status().await["completed_tasks"], 0);
}
