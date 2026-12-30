use super::*;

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
