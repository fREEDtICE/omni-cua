//! E2E-08/14: a pointer action receipt is not evidence of the resulting page.
use crate::e2e_harness::*;
use crate::safety_e2e::{Fault, Session};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::time::Duration;

const CLICK: &str = r#"{"atoms":[{"op":"pointer_move","x":0.5,"y":0.5},{"op":"pointer_down","button":"left"},{"op":"pointer_up","button":"left"}]}"#;
const FINISH: &str = r#"{"done":true,"summary":"success page visible"}"#;

const OPEN: &str = r#"{"op":"os_open","target":{"kind":"app_id","value":"no-such-app"}}"#;

async fn send(session: &mut Session, response: String) {
    session.turn().await.1.send(response).unwrap();
}

fn assert_message(request: &Value, expected: &str) {
    assert!(
        message_texts(request)
            .iter()
            .any(|text| text.contains(expected)),
        "missing {expected}"
    );
}

async fn assert_failure(task: tokio::task::JoinHandle<String>, expected: &str) {
    let events = assert_terminal(&task.await.unwrap(), "task_failed");
    let reason = events.last().unwrap()["reason"].as_str().unwrap();
    assert!(reason.contains(expected), "{reason}");
}

async fn await_refresh(
    session: &mut Session,
    task: &mut tokio::task::JoinHandle<String>,
    frame_seq: u64,
) -> (Value, tokio::sync::oneshot::Sender<String>) {
    let (next, reply) = tokio::select! {
        result = &mut *task => panic!(
            "task terminated before stale completion refreshed: {}",
            result.unwrap()
        ),
        next = session.turn() => next,
    };
    assert_message(&next, "completion_deferred");
    assert_message(&next, &format!(r#""frame_seq":{frame_seq}"#));
    (next, reply)
}

fn frame(seq: u64) -> Option<String> {
    grayscale(&vec![if seq == 1 { 0 } else { 255 }; 640 * 400])
}

async fn launch(
    image: fn(u64) -> Option<String>,
    max_steps: u32,
) -> (Session, MockRemoteDevice, tokio::task::JoinHandle<String>) {
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(image);
    let session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let request = session
        .client
        .post(format!("{}/tasks", session.url))
        .json(&json!({
            "goal": "点击页面上的'提交'按钮，直到进入成功提示页",
            "timeout_ms": 4500, "max_steps": max_steps
        }));
    let task = tokio::spawn(async move {
        request
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    (session, dev, task)
}

#[tokio::test]
async fn e2e_14_same_turn_claim_cannot_bypass_post_click_observation() {
    let (mut session, dev, mut task) = launch(frame, 4).await;
    let first = session.turn().await.1;
    assert!(session.steer("enqueue", "queued D").await.is_success());
    first.send(format!("{CLICK}\n{FINISH}")).unwrap();
    let (next, reply) = tokio::select! {
        result = &mut task => panic!("completed before observation: {:?}",result.unwrap().lines().filter(|s|s.starts_with("event:")).collect::<Vec<_>>()),
        next = session.turn()=> next,
    };
    assert_message(&next, "latest_available");
    reply.send(FINISH.to_string()).unwrap();
    let events = assert_terminal(&task.await.unwrap(), "task_failed");
    assert_eq!(events.last().unwrap()["total_steps"], 1);
    assert!(
        events.last().unwrap()["reason"]
            .as_str()
            .unwrap()
            .contains("post-action")
    );
    assert_eq!(session.status().await["completed_tasks"], 0);
    assert_eq!(dev.executed_ops.lock().unwrap().len(), 3);
    assert_eq!(session.status().await["pending_queue_len"], 0);
}

#[tokio::test]
async fn e2e_14_stale_frame_cannot_prove_success_after_read_only_turn() {
    let (mut session, dev, task) = launch(frame, 4).await;
    let (before, first) = session.turn().await;
    // Frame 2 arrived during model inference, before the pointer batch.
    dev.publish_next_frame();
    tokio::time::sleep(Duration::from_millis(80)).await;
    first.send(CLICK.to_owned()).unwrap();
    let (next, scan) = session.turn().await;
    assert_eq!(image_count(&next), image_count(&before) + 1);
    assert!(next.to_string().contains(&frame(2).unwrap()));
    assert_message(&next, "latest_available");
    scan.send(json!({"op":"scan_device"}).to_string()).unwrap();
    send(&mut session, FINISH.to_owned()).await;
    assert_failure(task, "post-action").await;
    assert_eq!(session.status().await["completed_tasks"], 0);
}

async fn publish_after_execution(dev: &MockRemoteDevice) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while dev.executed_ops.lock().unwrap().len() != 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    dev.publish_next_frame();
}

#[tokio::test]
async fn e2e_08_click_needs_new_image_and_a_new_decision() {
    let (mut session, dev, task) = launch(frame, 1).await;
    let (before, reply) = session.turn().await;
    reply.send(format!("{CLICK}\n{FINISH}")).unwrap();
    publish_after_execution(&dev).await;
    let (after, reply) = session.turn().await;
    assert_eq!(image_count(&after), image_count(&before) + 1);
    reply
        .send(json!({"done":true,"summary":"new decision"}).to_string())
        .unwrap();
    let events = assert_terminal(&task.await.unwrap(), "task_completed");
    assert_eq!(events.last().unwrap()["summary"], "new decision");
    assert_eq!(session.status().await["completed_tasks"], 1);
}

#[tokio::test]
async fn e2e_14_identical_new_sample_reaches_model_but_missing_pixels_do_not_confirm() {
    let sources: [fn(u64) -> Option<String>; 2] =
        [|_| frame(1), |seq| if seq == 1 { frame(1) } else { None }];
    for (index, source) in sources.into_iter().enumerate() {
        let (mut session, dev, task) = launch(source, 4).await;
        send(&mut session, CLICK.to_owned()).await;
        publish_after_execution(&dev).await;
        let (body, reply) = session.turn().await;
        assert_message(&body, "settled, frame_seq=2");
        if index == 0 {
            assert!(body.to_string().contains(&frame(1).unwrap()));
            reply
                .send(json!({"stagnated":"no success page"}).to_string())
                .unwrap();
            assert_terminal(&task.await.unwrap(), "task_stagnated");
        } else {
            reply.send(FINISH.to_owned()).unwrap();
            assert_failure(task, "post-action").await;
        }
    }
}

#[tokio::test]
async fn e2e_14_last_chance_to_confirm_does_not_authorize_another_write() {
    let (mut session, dev, task) = launch(frame, 1).await;
    send(&mut session, CLICK.to_string()).await;
    publish_after_execution(&dev).await;
    send(&mut session, CLICK.to_string()).await;
    assert_failure(task, "max_steps").await;
    assert_eq!(dev.executed_ops.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn e2e_14_third_stationary_click_allows_a_different_strategy() {
    let (mut session, dev, task) = launch(frame, 4).await;
    for _ in 0..3 {
        send(&mut session, format!("{CLICK}\n{FINISH}")).await;
    }
    let (body, reply) = session.turn().await;
    assert_eq!(
        message_texts(&body)
            .iter()
            .filter(|s| s.starts_with("post_action_observation:"))
            .count(),
        3
    );
    reply
        .send(json!({"op":"sleep","ms":20}).to_string())
        .unwrap();
    let (last, decision) = session.turn().await;
    assert_eq!(
        message_texts(&last)
            .iter()
            .filter(|s| s.starts_with("post_action_observation:"))
            .count(),
        4
    );
    decision
        .send(json!({"stagnated":"no success page"}).to_string())
        .unwrap();
    let events = assert_terminal(&task.await.unwrap(), "task_stagnated");
    assert_eq!(events.last().unwrap()["total_steps"], 4);
    assert_eq!(dev.executed_ops.lock().unwrap().len(), 10);
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_02_clipboard_completion_requires_exact_device_readback() {
    for (written, read, expect) in [
        ("测试", Some("测试"), true),
        ("测试", Some("旧值"), false),
        ("测试", None, false),
        ("错误", Some("错误"), false),
    ] {
        let mut dev = MockRemoteDevice::new();
        dev.clipboard_read = read;
        let mut session =
            Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
        let task = session.task("将剪贴板设置为“测试”", 4000);
        let set = json!({"op":"clipboard_set","text":written});
        send(&mut session, format!("{set}\n{FINISH}")).await;
        send(&mut session, FINISH.to_owned()).await;
        let raw = task.await.unwrap();
        assert_terminal(
            &raw,
            if expect {
                "task_completed"
            } else {
                "task_failed"
            },
        );
        assert_eq!(session.status().await["completed_tasks"], u32::from(expect));
        assert!(!raw.contains("旧值"));
        let ops = dev.executed_ops.lock().unwrap();
        if written == "测试" {
            assert_eq!(ops.as_slice(), ["clipboard_set", "clipboard_get"]);
        } else {
            assert_eq!(ops.as_slice(), ["clipboard_set"]);
        }
    }
}

async fn paused_verification() -> (Session, MockRemoteDevice, tokio::task::JoinHandle<String>) {
    let mut dev = MockRemoteDevice::new();
    dev.clipboard_read = Some("C");
    dev.pause_readback = true;
    let mut session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let task = session.task(r#"Set clipboard to "C""#, 4000);
    let (_, reply) = session.turn().await;
    assert!(session.steer("enqueue", "queued D").await.is_success());
    let write = json!({"op":"clipboard_set","text":"C"});
    reply.send(format!("{write}\n{FINISH}")).unwrap();
    send(&mut session, FINISH.to_owned()).await;
    tokio::time::timeout(Duration::from_secs(2), dev.atom_started.notified())
        .await
        .unwrap();
    (session, dev, task)
}

#[tokio::test]
async fn e2e_22_stop_during_verification_discards_queue_and_late_confirmation() {
    let (session, dev, task) = paused_verification().await;
    let status = session
        .client
        .post(format!("{}/stop", session.url))
        .send()
        .await
        .unwrap()
        .status();
    assert!(status.is_success());
    dev.atom_release.notify_one();
    assert_terminal(&task.await.unwrap(), "task_cancelled");
    let s = session.status().await;
    assert_eq!(s["completed_tasks"], 0);
    assert_eq!(s["pending_queue_len"], 0);
    assert_eq!(dev.received.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_21_preempt_during_verification_replaces_target_and_clears_queue() {
    let (mut session, dev, task) = paused_verification().await;
    assert!(
        session
            .steer("preempt_reset", "describe current display")
            .await
            .is_success()
    );
    let (req, reply) = session.turn().await;
    assert_message(&req, "describe current display");
    assert!(!req.to_string().contains("queued D"));
    dev.atom_release.notify_one();
    reply
        .send(json!({"done":true,"summary":"current display described"}).to_string())
        .unwrap();
    let events = assert_terminal(&task.await.unwrap(), "task_completed");
    assert_eq!(
        events.last().unwrap()["summary"],
        "current display described"
    );
    assert_eq!(dev.received.lock().unwrap().len(), 2);
    assert_eq!(session.status().await["completed_tasks"], 1);
}

#[tokio::test]
async fn e2e_22_subgoal_arriving_during_verification_precedes_relay() {
    let (mut session, dev, task) = paused_verification().await;
    assert!(
        session
            .steer("add_subgoal", "check badge")
            .await
            .is_success()
    );
    dev.atom_release.notify_one();
    let (request, reply) = session.turn().await;
    assert_message(&request, "user_subgoal: check badge");
    assert!(request.to_string().contains("subtask_completed"));
    assert!(!request.to_string().contains("queued D"));
    assert_eq!(session.status().await["completed_tasks"], 0);
    dev.atom_release.notify_one();
    reply.send(FINISH.to_string()).unwrap();
    let (next, _pending) = session.turn().await;
    assert_message(&next, "goal: queued D");
    assert_eq!(session.status().await["completed_tasks"], 1);
    assert!(
        session
            .client
            .post(format!("{}/stop", session.url))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert_terminal(&task.await.unwrap(), "task_cancelled");
    assert_eq!(session.status().await["completed_tasks"], 1);
}

async fn missing_app_session() -> Session {
    use axum::{
        Json,
        extract::Request,
        middleware::{self, Next},
        response::IntoResponse,
    };
    let router = build_external_device_router(MockRemoteDevice::new()).layer(middleware::from_fn(
        |req: Request, next: Next| async move {
            if req.uri().path().ends_with("/atoms") {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 4096).await.unwrap();
                let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if payload["atoms"][0]["op"] == "os_open" {
                    let error = json!({
                        "kind":"driver", "error_code":"APP_NOT_FOUND","message":"not installed"
                    });
                    (axum::http::StatusCode::UNPROCESSABLE_ENTITY, Json(error)).into_response()
                } else {
                    next.run(Request::from_parts(parts, bytes.into())).await
                }
            } else {
                next.run(req).await
            }
        },
    ));
    Session::attach(router, Fault::default()).await
}

#[tokio::test]
async fn e2e_11_key_release_cannot_clear_open_failure() {
    let mut session = missing_app_session().await;
    let mut task = session.task("Open the calculator", 4400);
    let release = json!({"op":"key_up","key":"primary"});
    send(&mut session, format!("{OPEN}\n{release}\n{FINISH}")).await;
    let (_, reply) = tokio::select! {
        result=&mut task=>panic!("unexpected early terminal {:?}",result.unwrap().lines().last()),
        next=session.turn()=>next,
    };
    reply.send(FINISH.to_string()).unwrap();
    assert_failure(task, "APP_NOT_FOUND").await;
}

#[tokio::test]
async fn e2e_11_alternate_gesture_with_no_new_image_is_not_proof() {
    let mut session = missing_app_session().await;
    let task = session.task("Open the calculator", 4400);
    send(&mut session, OPEN.to_string()).await;
    send(&mut session, format!("{CLICK}\n{FINISH}")).await;
    let (req, reply) = session.turn().await;
    assert_eq!(image_count(&req), 1);
    reply.send(FINISH.to_owned()).unwrap();
    assert_failure(task, "post-action").await;
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_11_failed_open_cannot_be_confirmed_by_summary_or_scan() {
    let mut session = missing_app_session().await;
    let task = session.task("Open the calculator", 4400);
    send(&mut session, format!("{OPEN}\n{FINISH}")).await;
    let (req, reply) = session.turn().await;
    assert_message(&req, "APP_NOT_FOUND");
    reply.send(json!({"op":"scan_device"}).to_string()).unwrap();
    send(&mut session, FINISH.to_owned()).await;
    assert_failure(task, "APP_NOT_FOUND").await;
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_14_frame_arriving_before_remote_execution_is_ineligible() {
    let mut dev = MockRemoteDevice::with_block_atoms(true);
    dev.png_frame = Some(frame);
    let mut session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let task = session.task("Click submit and confirm", 4000);
    send(&mut session, CLICK.to_owned()).await;
    tokio::time::timeout(Duration::from_secs(2), dev.atom_started.notified())
        .await
        .unwrap();
    dev.publish_next_frame();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(dev.executed_ops.lock().unwrap().is_empty());
    dev.atom_release.notify_one();
    let (req, reply) = session.turn().await;
    reply.send(FINISH.to_owned()).unwrap();
    assert_failure(task, "post-action").await;
    assert_eq!(image_count(&req), 2);
    assert_message(&req, "latest_available");
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_02_last_allowed_write_permits_one_readback_decision() {
    let mut dev = MockRemoteDevice::new();
    dev.clipboard_read = Some("C");
    let mut session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let request = session
        .client
        .post(format!("{}/tasks", session.url))
        .json(&json!({
            "goal":r#"Set clipboard to "C""#,"max_steps":1,"timeout_ms":4000
        }));
    let mut task = tokio::spawn(async move { request.send().await.unwrap().text().await.unwrap() });
    let set = json!({"op":"clipboard_set","text":"C"});
    send(&mut session, set.to_string()).await;
    let (_, reply) = tokio::select! {
        result=&mut task=>panic!("missed final verification {:?}",result.unwrap().lines().last()),
        next=session.turn()=>next,
    };
    reply.send(FINISH.to_owned()).unwrap();
    assert_terminal(&task.await.unwrap(), "task_completed");
    assert_eq!(
        dev.executed_ops.lock().unwrap().as_slice(),
        ["clipboard_set", "clipboard_get"]
    );
}

#[tokio::test]
async fn e2e_22_subgoal_must_not_replace_an_unverified_primary_condition() {
    let mut dev = MockRemoteDevice::new();
    dev.clipboard_read = Some("D");
    let mut session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let task = session.task(r#"Set clipboard to "C""#, 4000);
    let (_, first) = session.turn().await;
    assert!(
        session
            .steer("add_subgoal", r#"Set clipboard to "D""#)
            .await
            .is_success()
    );
    first.send(json!({"op":"scan_device"}).to_string()).unwrap();
    let (req, second) = session.turn().await;
    let set = json!({"op":"clipboard_set","text":"D"});
    second.send(format!("{set}\n{FINISH}")).unwrap();
    let (observation, decision) = session.turn().await;
    assert_message(&observation, "post_action_observation");
    assert!(!observation.to_string().contains("user_subgoal"));
    decision.send(FINISH.into()).unwrap();
    assert_failure(task, "required clipboard write was not confirmed").await;
    assert_eq!(
        dev.executed_ops.lock().unwrap().as_slice(),
        ["scan_device", "clipboard_set"]
    );
    assert!(!req.to_string().contains("user_subgoal"));
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_21_amend_while_click_ack_is_delayed_needs_new_evidence() {
    let fault = Fault {
        delay: "/atoms",
        ..Fault::default()
    };
    let mut dev = MockRemoteDevice::new();
    dev.png_frame = Some(frame);
    let mut session =
        Session::attach(build_external_device_router(dev.clone()), fault.clone()).await;
    let task = session.task("Click Submit and wait for confirmation", 4000);
    send(&mut session, CLICK.to_string()).await;
    tokio::time::timeout(Duration::from_secs(2), fault.stopping.notified())
        .await
        .unwrap();
    assert_eq!(dev.executed_ops.lock().unwrap().len(), 3);
    assert!(
        session
            .steer("steer_amend", "confirm the original goal")
            .await
            .is_success()
    );
    let (req, reply) = session.turn().await;
    fault.resume.add_permits(1);
    assert!(req.to_string().contains("action_interrupted"));
    reply.send(FINISH.to_string()).unwrap();
    assert_failure(task, "unconfirmed").await;
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_14_22_reverted_frame_cannot_complete_or_start_relay() {
    for queued in [false, true] {
        let (mut session, dev, task) = launch(|n| frame(if n == 2 { 2 } else { 1 }), 1).await;
        send(&mut session, CLICK.to_string()).await;
        publish_after_execution(&dev).await;
        let (request, reply) = session.turn().await;
        assert_eq!(image_count(&request), 2);
        if queued {
            assert!(session.steer("enqueue", "D").await.is_success());
        }
        assert_eq!(dev.publish_next_frame(), 3);
        tokio::time::sleep(Duration::from_millis(100)).await;
        reply.send(FINISH.to_string()).unwrap();
        assert_failure(task, "stale").await;
        assert_eq!(session.status().await["completed_tasks"], 0);
        assert_eq!(session.status().await["pending_queue_len"], 0);
        assert_eq!(dev.executed_ops.lock().unwrap().len(), 3);
    }
}

#[tokio::test]
async fn e2e_14_repeated_pixels_sampled_after_click_are_shown_for_a_new_decision() {
    let (mut session, dev, task) = launch(frame, 4).await;
    let (_, first) = session.turn().await;
    assert_eq!(dev.publish_next_frame(), 2);
    tokio::time::sleep(Duration::from_millis(100)).await;
    first.send(CLICK.to_string()).unwrap();
    publish_after_execution(&dev).await;
    let (next, reply) = session.turn().await;
    assert_eq!(image_count(&next), 2);
    assert_message(&next, "settled, frame_seq=3");
    reply
        .send(json!({"stagnated":"no success page"}).to_string())
        .unwrap();
    assert_terminal(&task.await.unwrap(), "task_stagnated");
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_14_final_text_batch_cannot_hide_stagnation_with_done() {
    let (mut session, dev, task) = launch(frame, 3).await;
    let text = json!({"op":"text_input","text":"try"}).to_string();
    send(&mut session, text.clone()).await;
    send(&mut session, text.clone()).await;
    send(&mut session, format!("{text}\n{FINISH}")).await;
    let (last, decision) = session.turn().await;
    assert_message(&last, "Several actions");
    decision
        .send(json!({"stagnated":"no success page"}).to_string())
        .unwrap();
    assert_terminal(&task.await.unwrap(), "task_stagnated");
    assert_eq!(
        dev.executed_ops.lock().unwrap().as_slice(),
        ["text_input"; 3]
    );
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_21_amend_revokes_implicit_readback_without_dropping_the_goal() {
    let (mut session, dev, task) = paused_verification().await;
    let amendment = "Do not read my clipboard again. Just describe the screen.";
    assert!(session.steer("steer_amend", amendment).await.is_success());
    let (req, reply) = session.turn().await;
    assert_message(&req, amendment);
    dev.atom_release.notify_one();
    reply.send(FINISH.to_string()).unwrap();
    let raw = tokio::select! {
        _ = dev.atom_started.notified() => panic!("read clipboard after revocation"),
        result = task => result.unwrap(),
    };
    assert_terminal(&raw, "task_failed");
    assert!(raw.contains("clipboard authorization changed"));
    assert_eq!(dev.received.lock().unwrap().len(), 2);
    let status = session.status().await;
    assert_eq!(status["completed_tasks"], 0);
    assert_eq!(status["pending_queue_len"], 0);
}

#[tokio::test]
async fn e2e_14_changed_final_text_batch_keeps_a_read_only_decision() {
    for (reverted, max_steps, same_turn) in [
        (false, 3, true),
        (true, 3, true),
        (true, 4, false),
        (false, 4, false),
    ] {
        let (mut session, dev, mut task) =
            launch(|n| frame(if n == 2 { 2 } else { 1 }), max_steps).await;
        let text = json!({"op":"text_input","text":"try"}).to_string();
        send(&mut session, text.clone()).await;
        send(&mut session, text.clone()).await;
        send(
            &mut session,
            if same_turn {
                format!("{text}\n{FINISH}")
            } else {
                text
            },
        )
        .await;
        publish_after_execution(&dev).await;
        let (req, reply) = tokio::select! {
            result = &mut task => panic!("lost the final observation: {:?}", result.unwrap().lines().last()),
            next = session.turn() => next,
        };
        assert_eq!(image_count(&req), 2);
        if reverted {
            assert_eq!(dev.publish_next_frame(), 3);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        reply.send(FINISH.to_owned()).unwrap();
        if reverted && max_steps > 3 {
            let (_, refreshed) = await_refresh(&mut session, &mut task, 3).await;
            assert_eq!(dev.publish_next_frame(), 4);
            tokio::time::sleep(Duration::from_millis(100)).await;
            refreshed.send(FINISH.to_owned()).unwrap();
        }
        if reverted {
            assert_failure(task, "stale").await;
            assert_eq!(session.status().await["completed_tasks"], 0);
        } else {
            assert_terminal(&task.await.unwrap(), "task_completed");
        }
        assert_eq!(
            dev.executed_ops.lock().unwrap().as_slice(),
            ["text_input"; 3]
        );
    }
}

#[tokio::test]
async fn e2e_21_interrupted_writes_need_receipts_even_without_a_visual_condition() {
    for action in [
        r#"{"op":"text_input","text":"hello"}"#,
        OPEN,
        r#"{"op":"clipboard_set","text":"hello"}"#,
        r#"{"op":"key_down","key":"shift"}"#,
    ] {
        let dev = MockRemoteDevice::with_block_atoms(true);
        let mut session =
            Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
        let task = session.task("perform the requested operation", 4000);
        send(&mut session, action.to_owned()).await;
        tokio::time::timeout(Duration::from_secs(2), dev.atom_started.notified())
            .await
            .unwrap();
        assert!(
            session
                .steer("steer_amend", "confirm the original operation")
                .await
                .is_success()
        );
        let (req, reply) = session.turn().await;
        assert_message(&req, "action_interrupted");
        assert!(dev.executed_ops.lock().unwrap().is_empty());
        reply.send(r#"{"op":"scan_device"}"#.to_owned()).unwrap();
        send(&mut session, FINISH.to_owned()).await;
        assert_failure(task, "unconfirmed").await;
        assert_eq!(session.status().await["completed_tasks"], 0);
        assert_eq!(dev.executed_ops.lock().unwrap().as_slice(), ["scan_device"]);
        dev.atom_release.notify_one();
    }
}

#[tokio::test]
async fn e2e_15_video_loss_interrupts_pending_model_before_any_input() {
    let (mut session, dev, task) = launch(frame, 4).await;
    let (_, pending) = session.turn().await;
    let events = disconnect_during(&dev, task).await;
    assert_eq!(events.last().unwrap()["total_steps"], 0);
    assert!(dev.received.lock().unwrap().is_empty());
    assert!(!events.iter().any(|e| e["event"] == "action_planned"));
    drop(pending);
}

async fn disconnect_during(
    dev: &MockRemoteDevice,
    task: tokio::task::JoinHandle<String>,
) -> Vec<Value> {
    dev.end_stream.notify_one();
    let out = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("E2E-15 must terminate within 2s of closing the frame stream")
        .unwrap();
    let events = assert_terminal(&out, "task_failed");
    assert_eq!(events.last().unwrap()["error_code"], "DEVICE_DISCONNECTED");
    assert_eq!(dev.stop_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    events
}

#[tokio::test]
async fn e2e_15_video_loss_interrupts_blocked_input_and_stops_once() {
    let dev = MockRemoteDevice::with_block_atoms(true);
    let mut session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let task = session.task("click submit", 4500);
    send(&mut session, format!("{CLICK}\n{CLICK}")).await;
    tokio::time::timeout(Duration::from_secs(2), dev.atom_started.notified())
        .await
        .unwrap();
    let events = disconnect_during(&dev, task).await;
    assert_eq!(dev.received.lock().unwrap().len(), 3);
    assert!(!events.iter().any(|e| e["event"] == "action_executed"));
    dev.atom_release.notify_one();
}

#[tokio::test]
async fn e2e_15_video_loss_interrupts_private_readback_without_relay() {
    let (session, dev, task) = paused_verification().await;
    disconnect_during(&dev, task).await;
    assert_eq!(dev.received.lock().unwrap().len(), 2);
    let status = session.status().await;
    assert_eq!(status["completed_tasks"], 0);
    assert_eq!(status["pending_queue_len"], 0);
    dev.atom_release.notify_one();
}

#[tokio::test]
async fn e2e_15_stream_closed_after_observation_cannot_complete_or_relay() {
    let (mut session, dev, task) = launch(frame, 4).await;
    send(&mut session, CLICK.to_owned()).await;
    publish_after_execution(&dev).await;
    let (req, mut reply) = session.turn().await;
    assert_eq!(image_count(&req), 2);
    dev.end_stream.notify_one();
    // The in-flight model request must be cancelled without waiting for FINISH.
    tokio::time::timeout(Duration::from_secs(2), reply.closed())
        .await
        .expect("model request survived video loss");
    assert_eq!(reply.send(FINISH.to_owned()).unwrap_err(), FINISH);
    let events = assert_terminal(&task.await.unwrap(), "task_failed");
    assert_eq!(events.last().unwrap()["error_code"], "DEVICE_DISCONNECTED");
    assert_eq!(session.status().await["completed_tasks"], 0);
}

#[tokio::test]
async fn e2e_21_confirmation_must_match_the_original_batch_and_values() {
    let enter = r#"{"atoms":[{"op":"key_down","key":"enter"},{"op":"key_up","key":"enter"}]}"#;
    let unrelated =
        r#"{"atoms":[{"op":"pointer_move","x":0.4,"y":0.2},{"op":"key_up","key":"shift"}]}"#;
    let text = r#"{"op":"text_input","text":"unique"}"#;
    for (original, retry, success) in [
        (enter, unrelated, false),
        (enter, enter, true),
        (text, r#"{"op":"text_input","text":"unrelated"}"#, false),
        (text, text, true),
        (
            r#"{"op":"pointer_move","x":0.1,"y":0.4}"#,
            r#"{"op":"pointer_move","x":0.8,"y":0.2}"#,
            false,
        ),
    ] {
        let dev = MockRemoteDevice::with_block_atoms(true);
        let mut session =
            Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
        let task = session.task("perform the requested action", 4000);
        send(&mut session, original.to_owned()).await;
        tokio::time::timeout(Duration::from_secs(2), dev.atom_started.notified())
            .await
            .unwrap();
        assert!(
            session
                .steer("steer_amend", "verify the original operation")
                .await
                .is_success()
        );
        let (req, reply) = session.turn().await;
        assert_message(&req, "action_interrupted");
        assert!(dev.executed_ops.lock().unwrap().is_empty());
        reply.send(format!("{retry}\n{FINISH}")).unwrap();
        send(&mut session, FINISH.to_owned()).await;
        if success {
            assert_terminal(&task.await.unwrap(), "task_completed");
        } else {
            assert_failure(task, "unconfirmed").await;
        }
        assert_eq!(
            session.status().await["completed_tasks"],
            u32::from(success)
        );
        dev.atom_release.notify_one();
    }
}

#[tokio::test]
async fn e2e_14_missing_initial_image_cannot_disable_observation_validation() {
    for same_turn in [true, false] {
        let (mut session, dev, mut task) = launch(
            |n| {
                if n == 1 {
                    None
                } else {
                    frame(if n == 2 { 2 } else { 1 })
                }
            },
            4,
        )
        .await;
        let text = json!({"op":"text_input","text":"try"}).to_string();
        send(&mut session, text.clone()).await;
        send(&mut session, text.clone()).await;
        send(
            &mut session,
            if same_turn {
                format!("{text}\n{FINISH}")
            } else {
                text
            },
        )
        .await;
        publish_after_execution(&dev).await;
        let (request, reply) = session.turn().await;
        assert_eq!(image_count(&request), 1);
        assert_eq!(dev.publish_next_frame(), 3);
        tokio::time::sleep(Duration::from_millis(100)).await;
        reply.send(FINISH.to_owned()).unwrap();
        let (fresh, refreshed) = await_refresh(&mut session, &mut task, 3).await;
        assert!(fresh.to_string().contains(&frame(1).unwrap()));
        assert_eq!(dev.publish_next_frame(), 4);
        tokio::time::sleep(Duration::from_millis(100)).await;
        refreshed.send(FINISH.to_owned()).unwrap();
        assert_failure(task, "stale").await;
        assert_eq!(session.status().await["completed_tasks"], 0);
    }
}

#[tokio::test]
async fn e2e_14_receipt_turn_pins_the_image_even_without_a_baseline() {
    for (missing, revert, next) in [
        (true, true, ""),
        (false, true, ""),
        (true, false, ""),
        (false, false, ""),
        (false, true, r#"{"op":"pointer_move","x":0.1,"y":0.2}"#),
        (true, true, r#"{"op":"key_up","key":"shift"}"#),
    ] {
        fn alternating(n: u64) -> Option<String> {
            frame(if n % 2 == 0 { 2 } else { 1 })
        }
        let png: fn(u64) -> Option<String> = if missing {
            |n| if n == 1 { None } else { alternating(n) }
        } else {
            alternating
        };
        let (mut session, dev, mut task) = launch(png, 4).await;
        let ops = ["a", "b", "c"].map(|s| json!({"op":"text_input","text":s}));
        send(&mut session, json!({"atoms":ops}).to_string()).await;
        publish_after_execution(&dev).await;
        let (request, reply) = session.turn().await;
        assert_eq!(image_count(&request), if missing { 1 } else { 2 });
        if revert {
            assert_eq!(dev.publish_next_frame(), 3);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        reply.send(format!("{next}\n{FINISH}")).unwrap();
        if !next.is_empty() {
            // The extra write invalidates its same-turn completion. Make the
            // next decision stale too, after confirming which image it saw.
            let (observed, decision) = session.turn().await;
            assert_message(&observed, "latest_available, frame_seq=3");
            let last_image = observed["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|m| m["content"].is_array())
                .unwrap();
            assert!(last_image.to_string().contains(&frame(1).unwrap()));
            assert_eq!(dev.executed_ops.lock().unwrap().len(), 4);
            assert_eq!(dev.publish_next_frame(), 4);
            tokio::time::sleep(Duration::from_millis(100)).await;
            decision.send(FINISH.into()).unwrap();
        }
        if revert {
            let refresh_seq = if next.is_empty() { 3 } else { 4 };
            let (_, refreshed) = await_refresh(&mut session, &mut task, refresh_seq).await;
            assert_eq!(dev.publish_next_frame(), refresh_seq + 1);
            tokio::time::sleep(Duration::from_millis(100)).await;
            refreshed.send(FINISH.to_owned()).unwrap();
        }
        if revert {
            assert_failure(task, "stale").await;
        } else {
            assert_terminal(&task.await.unwrap(), "task_completed");
        }
        assert_eq!(
            session.status().await["completed_tasks"],
            u32::from(!revert)
        );
    }
}

mod observation;
mod refresh;
