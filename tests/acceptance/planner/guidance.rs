use super::*;

pub(super) async fn planner_input(f: &mut Fixture) -> (Value, Value, Reply) {
    let (body, reply) = f.next().await;
    let context = serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
    (body, context, reply)
}

async fn decision(f: &mut Fixture, mode: &str) -> (String, Value, Reply) {
    let (body, ctx, tx) = planner_input(f).await;
    let system = body["messages"][0]["content"].as_str().unwrap();
    let format = &ctx["decision_format"];
    assert_eq!(format["mode"], mode);
    assert!(!system.contains("\"criteria\":["));
    assert_eq!(
        ctx["task"]["checklist"]["items"]
            .as_object()
            .unwrap()
            .is_empty(),
        mode == "create"
    );
    let sample = &format["example"];
    assert!(sample["progress"].is_string());
    assert!(sample["arguments"].is_object());
    if mode == "create" {
        assert!(sample["criteria"].is_array());
        assert!(sample.get("criteria_updates").is_none());
    } else {
        assert!(sample.get("criteria").is_none());
        assert_eq!(sample["criteria_updates"][0]["id"], 7);
        assert!(format["rule"].as_str().unwrap().contains("omit"));
    }
    (system.into(), ctx, tx)
}

#[tokio::test]
async fn e2e_08_guidance_follows_committed_checklist_even_when_tool_fails() {
    let mut f = Fixture::start().await;
    let r = f.task("核对字号").await;
    let (prefix, _, tx) = decision(&mut f, "create").await;
    finish(&tx, "{").await;
    let (retry, _, tx) = decision(&mut f, "create").await;
    assert_eq!(prefix, retry);
    answer(&tx,json!({"progress":"检查","criteria":[{"id":7,"description":"字号"}],"tool":"inspect","arguments":{"queries":[]}})).await;
    let (update, ctx, tx) = decision(&mut f, "update").await;
    assert_eq!(prefix, update);
    assert_eq!(ctx["tool_result"]["correction"], 2);
    answer(&tx,json!({"progress":"定位","tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}})).await;
    let (next, ctx, tx) = decision(&mut f, "update").await;
    assert_eq!(prefix, next);
    let reference = &ctx["observation"]["evidence_ref"];
    answer(&tx,json!({"progress":"已读取","criteria_updates":[{"id":7,"status":"verified","evidence_refs":[reference]}],"tool":"report_task_result","arguments":{"status":"completed","summary":"已核实","evidence_refs":[reference]}})).await;
    terminal(r, "completed").await;
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_21_amendment_restarts_creation_without_changing_static_instructions() {
    let mut f = Fixture::start().await;
    let r = f.task("读取当前窗口").await;
    let (prefix, _, tx) = decision(&mut f, "create").await;
    answer(&tx,json!({"progress":"只读","criteria":[{"id":7,"description":"窗口"}],"tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}})).await;
    let (update, _, pending) = decision(&mut f, "update").await;
    assert_eq!(prefix, update);
    f.steer("steer_amend", "改为确认当前页面").await;
    let (again, ctx, tx) = decision(&mut f, "create").await;
    assert_eq!(prefix, again);
    assert_eq!(ctx["task"]["revision"], 2);
    drop(pending);
    answer(&tx, done(&ctx, "完成")).await;
    terminal(r, "completed").await;
    f.no_write();
}
