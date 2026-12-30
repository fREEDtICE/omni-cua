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
async fn e2e_21_amendment_keeps_committed_checklist_without_changing_static_instructions() {
    let mut f = Fixture::start().await;
    let r = f.task("读取当前窗口").await;
    let (prefix, _, tx) = decision(&mut f, "create").await;
    answer(&tx,json!({"progress":"只读","criteria":[{"id":7,"description":"窗口"}],"tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}})).await;
    let (update, ctx, pending) = decision(&mut f, "update").await;
    assert_eq!(prefix, update);
    let old_refs = ctx["valid_refs"].clone();
    assert!(!old_refs.as_array().unwrap().is_empty());
    f.steer("steer_amend", "改为确认当前页面").await;
    let (again, ctx, tx) = decision(&mut f, "update").await;
    assert_eq!(prefix, again);
    assert_eq!(ctx["task"]["revision"], 2);
    assert_eq!(ctx["task"]["amendments"], json!(["改为确认当前页面"]));
    let item = &ctx["task"]["checklist"]["items"]["7"];
    assert_eq!(item["description"], "窗口");
    assert_eq!(item["status"], "unknown");
    assert_eq!(item["evidence_refs"], json!([]));
    assert!(
        !ctx["valid_refs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| old_refs.as_array().unwrap().contains(r))
    );
    assert!(ctx["records"].to_string().contains("只读"));
    drop(pending);
    let reference = &ctx["observation"]["evidence_ref"];
    answer(&tx,json!({"progress":"已确认","criteria_updates":[{"id":7,"status":"verified","evidence_refs":[reference]}],"tool":"report_task_result","arguments":{"status":"completed","summary":"完成","evidence_refs":[reference]}})).await;
    terminal(r, "completed").await;
    f.no_write();
}

#[tokio::test]
async fn e2e_21_amendment_preserves_retired_ids_and_settled_stage_summary() {
    let mut f = Fixture::start().await;
    let r = f.task("核对设置").await;
    let (prefix, ctx, tx) = decision(&mut f, "create").await;
    let initial_ref = &ctx["observation"]["evidence_ref"];
    answer(&tx,json!({"progress":"建立清单","criteria":[{"id":7,"description":"窗口","status":"verified","evidence_refs":[initial_ref]},{"id":9,"description":"字号"}],"tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}})).await;
    let (_, ctx, tx) = decision(&mut f, "update").await;
    let old_refs = ctx["valid_refs"].clone();
    answer(&tx,json!({"progress":"移交阶段","criteria_updates":[{"id":9,"op":"remove"}],"tool":"dispatch_agent","arguments":{"agent":"vision","objective":"确认窗口","success_criteria":["窗口可见"],"constraints":[]}})).await;
    let (_, agent) = f.next().await;
    finish(
        &agent,
        "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"阶段摘要已结算\"}\n",
    )
    .await;
    let (_, ctx, pending) = decision(&mut f, "update").await;
    assert_eq!(ctx["tool_result"]["summary"], "阶段摘要已结算");
    assert!(ctx["task"]["checklist"]["items"].get("9").is_none());
    f.steer("steer_amend", "改为确认当前页面").await;
    let (again, ctx, tx) = decision(&mut f, "update").await;
    assert_eq!(prefix, again);
    assert_eq!(ctx["task"]["revision"], 2);
    let items = &ctx["task"]["checklist"]["items"];
    let item = &items["7"];
    assert_eq!(item["description"], "窗口");
    assert_eq!(item["status"], "unknown");
    assert_eq!(item["evidence_refs"], json!([]));
    assert!(items.get("9").is_none());
    assert_eq!(ctx["tool_result"]["summary"], "阶段摘要已结算");
    assert!(
        ctx["tool_result"]["reason"]
            .as_str()
            .unwrap()
            .contains("user intervention")
    );
    assert!(ctx["records"].to_string().contains("阶段摘要已结算"));
    assert!(ctx["records"].to_string().contains("建立清单"));
    assert!(
        !ctx["valid_refs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| old_refs.as_array().unwrap().contains(r))
    );
    drop(pending);
    let reference = &ctx["observation"]["evidence_ref"];
    answer(&tx,json!({"progress":"已重验","criteria_updates":[{"id":7,"status":"verified","evidence_refs":[reference]}],"tool":"report_task_result","arguments":{"status":"completed","summary":"已重验","evidence_refs":[reference]}})).await;
    terminal(r, "completed").await;
    f.no_write();
}

#[tokio::test]
async fn e2e_21_empty_checklist_create_and_preempt_reset_clears_history() {
    let mut f = Fixture::start().await;
    let r = f.task("读取当前窗口").await;
    let (prefix, ctx, pending) = decision(&mut f, "create").await;
    assert_eq!(ctx["task"]["checklist"]["items"], json!({}));
    f.steer("steer_amend", "改为确认当前页面").await;
    let (again, ctx, pending_amend) = decision(&mut f, "create").await;
    assert_eq!(prefix, again);
    assert_eq!(ctx["task"]["revision"], 2);
    assert_eq!(ctx["task"]["amendments"], json!(["改为确认当前页面"]));
    assert_eq!(ctx["task"]["checklist"]["items"], json!({}));
    drop(pending);
    answer(&pending_amend, done(&ctx, "完成")).await;
    terminal(r, "completed").await;
    f.no_write();

    let mut f = Fixture::start().await;
    let r = f.task("核对设置").await;
    let (prefix, _, tx) = decision(&mut f, "create").await;
    answer(&tx,json!({"progress":"建立清单","criteria":[{"id":7,"description":"窗口"}],"tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}})).await;
    let (_, _, pending) = decision(&mut f, "update").await;
    f.steer("preempt_reset", "全新任务").await;
    let (fresh, ctx, tx) = decision(&mut f, "create").await;
    assert_eq!(prefix, fresh);
    assert_eq!(ctx["task"]["goal"], "全新任务");
    assert_eq!(ctx["task"]["revision"], 1);
    assert_eq!(ctx["task"]["checklist"]["items"], json!({}));
    assert!(!ctx["records"].to_string().contains("建立清单"));
    drop(pending);
    answer(&tx, done(&ctx, "完成")).await;
    terminal(r, "completed").await;
    f.no_write();
}

#[tokio::test]
async fn e2e_21_public_trace_distinguishes_steer_modes_without_instruction_text() {
    let root = tempfile::tempdir().unwrap();
    let mut f = Fixture::configured(MockRemoteDevice::new(), 128000, Some(root.path())).await;
    let r = f.task("trace-base-goal").await;
    let (prefix, _, pending) = decision(&mut f, "create").await;
    f.steer("steer_amend", "amend-secret-marker").await;
    let (again, _, pending_amend) = decision(&mut f, "create").await;
    assert_eq!(prefix, again);
    f.steer("preempt_reset", "reset-secret-marker").await;
    let (fresh, ctx, tx) = decision(&mut f, "create").await;
    assert_eq!(prefix, fresh);
    drop((pending, pending_amend));
    answer(&tx, done(&ctx, "完成")).await;
    terminal(r, "completed").await;
    let perf = timeout(Duration::from_secs(2), async {
        loop {
            let text =
                std::fs::read_to_string(f.dir.path().join("models.perf")).unwrap_or_default();
            if text.contains("steer_amend") && text.contains("preempt_reset") {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        perf.lines()
            .any(|line| line.contains("\"event\":\"steer_applied\"")
                && line.contains("\"trigger\":\"steer_amend\""))
    );
    assert!(
        perf.lines()
            .any(|line| line.contains("\"event\":\"steer_applied\"")
                && line.contains("\"trigger\":\"preempt_reset\""))
    );
    assert!(!perf.contains("amend-secret-marker") && !perf.contains("reset-secret-marker"));
    f.no_write();
}

#[tokio::test]
async fn e2e_21_amendment_keeps_interrupted_action_through_inspection() {
    let mut f = Fixture::new(MockRemoteDevice::with_block_atoms(true), 128000).await;
    let response = f.task("原始内容").await;
    let (_, tx) = f.plan().await;
    let (_, agent) = f.delegate(&tx).await;
    let cmd = json!({"op":"vision.type","text":"do-not-repeat"});
    piece(&agent, &format!("{cmd}\n"), Value::Null).await;
    timeout(Duration::from_secs(2), f.device.atom_started.notified())
        .await
        .unwrap();
    f.steer("steer_amend", "核对效果").await;
    let (ctx, tx) = f.plan().await;
    assert_eq!(ctx["operations"][0]["state"], "unknown");
    let op = ctx["operations"][0]["operation_id"].clone();
    assert!(op.is_string());
    assert_eq!(ctx["action_interrupted"][0], op);
    assert_eq!(ctx["user_steer"], json!(["核对效果"]));
    answer(&tx,json!({"progress":"查看","tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]}})).await;
    let (next, tx) = f.plan().await;
    assert_eq!(next["action_interrupted"][0], op);
    assert_eq!(next["tool_result"][0]["error"], "foreground unavailable");
    answer(&tx,json!({"tool":"report_task_result","progress":"待核实","arguments":{"status":"blocked","summary":"原操作效果未知","reason":"无法排除重复输入","evidence_refs":[]}})).await;
    assert!(
        terminal(response, "stagnated")
            .await
            .contains("无法排除重复输入")
    );
    assert_eq!(f.device.received.lock().unwrap().len(), 1);
}
