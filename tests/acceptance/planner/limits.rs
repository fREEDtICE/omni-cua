use super::*;
use std::time::Duration;
use tokio::time::timeout;

#[tokio::test]
async fn e2e_14_stage_report_action_limit_text_is_not_a_hard_limit() {
    let mut f = Fixture::start().await;
    let response = f.task("查询").await;
    let (_, reply) = f.plan().await;
    let (_, agent) = f.delegate(&reply).await;
    finish(
        &agent,
        "{\"op\":\"report\",\"status\":\"blocked\",\"summary\":\"no progress\",\"reason\":\"action limit reached\"}\n",
    )
    .await;
    let (ctx, reply) = f.plan().await;
    assert_eq!(ctx["tool_result"]["status"], "blocked");
    assert_eq!(ctx["tool_result"]["summary"], "no progress");
    assert_eq!(ctx["tool_result"]["reason"], "action limit reached");
    assert_eq!(f.status().await["phase"], "running");
    answer(&reply, done(&ctx, "画面已显示组织信息")).await;
    terminal(response, "completed").await;
    f.no_write();
}

#[tokio::test]
async fn e2e_15_planner_frame_loss_during_model_wait_reports_device_disconnected_once() {
    let mut f = Fixture::start().await;
    let response = f.task("等待模型响应").await;
    let (ctx, reply) = f.plan().await;
    assert_eq!(ctx["observation"]["stale"], false);
    f.device.end_stream.notify_one();
    let body = timeout(Duration::from_secs(2), response.text())
        .await
        .expect("E2E-15 Planner must terminate within 2s of frame loss")
        .unwrap();
    let events = assert_terminal(&body, "task_failed");
    let last = events.last().unwrap();
    assert_eq!(last["error_code"], "DEVICE_DISCONNECTED");
    assert_eq!(last["total_steps"], 0);
    assert_eq!(f.status().await["completed_tasks"], 0);
    assert!(f.requests.try_recv().is_err());
    f.no_write();
    drop(reply);
}

#[tokio::test]
async fn e2e_08_planner_ordinary_failure_keeps_internal_error() {
    let mut f = Fixture::start().await;
    let response = f.task("普通失败").await;
    let (_ctx, reply) = f.plan().await;
    piece(&reply, &dispatch().to_string(), json!("length")).await;
    drop(reply);
    let body = terminal(response, "failed").await;
    let events = assert_terminal(&body, "task_failed");
    assert_eq!(events.last().unwrap()["error_code"], "INTERNAL_ERROR");
    assert_eq!(f.status().await["completed_tasks"], 0);
    assert!(f.requests.try_recv().is_err());
    f.no_write();
}

#[tokio::test]
async fn e2e_13_planner_active_stop_remains_cancelled_once() {
    let mut f = Fixture::start().await;
    let response = f.task("主动停止").await;
    let (_ctx, reply) = f.plan().await;
    assert_eq!(f.post("stop", Value::Null).await.status(), 200);
    let body = terminal(response, "cancelled").await;
    let events = assert_terminal(&body, "task_cancelled");
    assert_eq!(events.last().unwrap()["event"], "task_cancelled");
    assert_eq!(f.status().await["completed_tasks"], 0);
    assert_eq!(f.status().await["pending_queue_len"], 0);
    assert!(f.requests.try_recv().is_err());
    f.no_write();
    drop(reply);
}
