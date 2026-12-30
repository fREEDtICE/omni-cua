use super::*;

fn examples(system: &str, key: &str) -> Vec<Value> {
    system
        .lines()
        .filter_map(|line| line.strip_prefix("Example: "))
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .inspect(|v| assert!(v[key].is_string()))
        .collect()
}

fn diagnostic(result: &Value, path: &str) {
    let d = &result["diagnostic"];
    assert_eq!(d["field"], path, "{result}");
    for key in ["stage", "code", "expected"] {
        assert!(!d[key].as_str().unwrap().is_empty());
    }
    assert!(!result.to_string().contains("PRIVATE_MARKER"));
}

#[tokio::test]
async fn e2e_08_live_instructions_and_stage_feedback_match_the_current_protocol() {
    let mut f = Fixture::start().await;
    let r = f.task("查看前台").await;
    let (body, _, tx) = guidance::planner_input(&mut f).await;
    let system = body["messages"][0]["content"].as_str().unwrap();
    let tools = examples(system, "tool");
    assert_eq!(
        tools
            .iter()
            .map(|v| v["tool"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["inspect", "dispatch_agent", "report_task_result"]
    );
    for literal in [
        "required",
        "optional",
        "conditional: reason",
        "constraints",
        "1..32",
        "4096",
        "blocked requires",
        "progress",
    ] {
        assert!(system.contains(literal), "{literal}");
    }
    let mut call = tools[1].clone();
    call["criteria"] = json!([{"id":1,"description":"检查窗口"}]);
    answer(&tx, call).await;
    let (agent, tx) = f.next().await;
    let prompt = agent["messages"][0]["content"].as_str().unwrap();
    let controls = examples(prompt, "op");
    assert_eq!(
        controls
            .iter()
            .map(|v| v["op"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["look", "end", "history", "recall", "report"]
    );
    for rule in [
        "conditional: summary, reason",
        "partial",
        "reason",
        "required",
        "optional",
        "summary",
        "evidence_refs",
        "newline",
    ] {
        assert!(prompt.contains(rule), "{rule}");
    }
    assert_eq!(prompt.lines().filter(|l| l.starts_with('{')).count(), 10);
    finish(
        &tx,
        "{\"op\":\"report\",\"status\":\"partial\",\"summary\":\"PRIVATE_MARKER\"}\n",
    )
    .await;
    let (ctx, tx) = f.plan().await;
    assert_eq!(ctx["tool_result"]["status"], "blocked");
    diagnostic(&ctx["tool_result"], "reason");
    answer(&tx, done(&ctx, "完成")).await;
    terminal(r, "completed").await;
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_19_field_feedback_keeps_mixed_results_and_the_correction_budget() {
    let mut device = MockRemoteDevice::new();
    device.foreground = Some(("app.notes", "Notes"));
    let mut f = Fixture::new(device, 128000).await;
    let prior = f.task("查历史").await;
    let (ctx, tx) = f.plan().await;
    answer(&tx, done(&ctx, "结果甲")).await;
    terminal(prior, "completed").await;
    let r = f.task("核对").await;
    let (ctx, tx) = f.plan().await;
    let id = &ctx["records"][0]["task_id"];
    assert!(id.is_string());
    let mut call = dispatch();
    call["arguments"]
        .as_object_mut()
        .unwrap()
        .remove("constraints");
    answer(&tx, call).await;
    let (ctx, tx) = f.plan().await;
    assert_eq!(ctx["decision_format"]["mode"], "update");
    diagnostic(&ctx["tool_result"], "arguments.constraints");
    let evidence = &ctx["observation"]["evidence_ref"];
    answer(&tx,json!({"progress":"报告","tool":"report_task_result","arguments":{"status":"blocked","summary":"未知","evidence_refs":[evidence]}})).await;
    let (ctx, tx) = f.plan().await;
    diagnostic(&ctx["tool_result"], "arguments.reason");
    assert_eq!(ctx["tool_result"]["correction"], 2);
    answer(
        &tx,
        json!({"progress":"核对","tool":"inspect","arguments":{"queries":[
            {"type":"accessibility"},{"type":"foreground_window"},
            {"type":"history","task_id":"PRIVATE_MARKER"},{"type":"PRIVATE_MARKER"},
            {"type":"history","task_id":id,"length":4097},
            {"type":"screenshot"},
            {"type":"history","task_id":id,"length":0},
            {"type":"history","task_id":id,"length":1},
            {"type":"history","task_id":id,"length":4096},
            {"type":"history","task_id":id,"offset":4}
        ]}}),
    )
    .await;
    let (ctx, tx) = f.plan().await;
    let results = ctx["tool_result"].as_array().unwrap();
    assert_eq!(results.len(), 10);
    for (i, field) in [
        (0, "scope"),
        (2, "task_id"),
        (3, "type"),
        (4, "length"),
        (6, "length"),
        (9, "offset"),
    ] {
        diagnostic(&results[i], &format!("arguments.queries[{i}].{field}"));
    }
    assert_eq!(results[1]["source"], "foreground_window");
    assert_eq!(results[1]["window"]["title"], "Notes");
    assert_eq!(results[5]["source"], "screenshot");
    assert_eq!(results[7]["summary"], "结");
    assert_eq!(results[7]["truncated"], true);
    assert_eq!(results[8]["summary"], "结果甲");
    assert_eq!(results[8]["truncated"], false);
    answer(&tx, done(&ctx, "完成")).await;
    terminal(r, "completed").await;
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_08_replay_received_inspect_and_blocked_examples_with_current_evidence() {
    let mut f = Fixture::start().await;
    let r = f.task("核对证据").await;
    let (body, _, tx) = guidance::planner_input(&mut f).await;
    let tools = examples(body["messages"][0]["content"].as_str().unwrap(), "tool");
    let mut inspect = tools[0].clone();
    inspect["criteria"] = json!([{"id":1,"description":"核实当前窗口"}]);
    answer(&tx, inspect).await;
    let (context, tx) = f.plan().await;
    assert_eq!(context["tool_result"][0]["error"], "foreground unavailable");
    let mut report = tools[2].clone();
    report["arguments"]["evidence_refs"] = json!([context["observation"]["evidence_ref"]]);
    answer(&tx, report).await;
    terminal(r, "stagnated").await;
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_08_unterminated_independent_report_stays_rejected_in_this_version() {
    let mut f = Fixture::start().await;
    let r = f.task("查看当前窗口").await;
    let (_, tx) = f.plan().await;
    let (_, agent) = f.delegate(&tx).await;
    finish(
        &agent,
        r#"{"op":"report","status":"completed","summary":"checked"}"#,
    )
    .await;
    let (context, tx) = f.plan().await;
    assert_eq!(context["tool_result"]["status"], "blocked");
    assert_eq!(context["tool_result"]["stop_reason"], "interrupted");
    answer(&tx, done(&context, "复核完成")).await;
    terminal(r, "completed").await;
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_08_protocol_migration_preserves_stage_and_terminal_boundaries() {
    for (input, status, interrupted) in [
        (
            "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"ok\"}\n",
            "completed",
            false,
        ),
        (
            "{\"op\":\"report\",\"status\":\"partial\",\"reason\":\"left\"}\n",
            "partial",
            false,
        ),
        (
            "{\"op\":\"report\",\"status\":\"partial\",\"summary\":\"left\"}\n",
            "blocked",
            true,
        ),
        (
            "{\"op\":\"vision.press\",\"key\":\"Return\"}\n",
            "blocked",
            true,
        ),
        (
            "{\"op\":\"vision.type\",\"text\":\"held\"}",
            "blocked",
            true,
        ),
        ("{\"op\":\"type\",\"text\":\"held\"}\n", "blocked", true),
    ] {
        let mut f = Fixture::start().await;
        let r = f.task("核对阶段").await;
        let (_, tx) = f.plan().await;
        let (_, agent) = f.delegate(&tx).await;
        finish(&agent, input).await;
        let (after, tx) = f.plan().await;
        let result = &after["tool_result"];
        assert_eq!(result["status"], status, "{input}");
        assert_eq!(result["stop_reason"] == "interrupted", interrupted);
        assert_eq!(result["usage"]["model_calls"], 1);
        answer(&tx, done(&after, "已复核")).await;
        terminal(r, "completed").await;
        f.no_write();
        assert!(f.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn e2e_08_invalid_limits_and_foreign_operation_do_not_reach_the_agent() {
    let mut f = Fixture::start().await;
    let r = f.task("确认状态").await;
    let (_, tx) = f.plan().await;
    let mut call = dispatch();
    call["arguments"]["limits"] = json!({"timeout_ms":0});
    answer(&tx, call).await;
    let (ctx, tx) = f.plan().await;
    diagnostic(&ctx["tool_result"], "arguments.limits.timeout_ms");
    answer(&tx,json!({"progress":"核实","tool":"inspect","arguments":{"operation_id":"PRIVATE_MARKER","queries":[{"type":"screenshot"}]}})).await;
    let (ctx, tx) = f.plan().await;
    diagnostic(&ctx["tool_result"], "arguments.operation_id");
    assert_eq!(ctx["tool_result"]["correction"], 2);
    answer(&tx, done(&ctx, "已核对")).await;
    let sse = terminal(r, "completed").await;
    assert!(!sse.contains("PRIVATE_MARKER"));
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_19_full_inspection_delivers_every_result_in_a_32k_window() {
    let mut dev = MockRemoteDevice::new();
    dev.foreground = Some(("app.notes", "Notes"));
    let mut f = Fixture::new(dev, 32768).await;
    let r = f.task("检查窗口").await;
    let (_, tx) = f.plan().await;
    let mut queries = vec![json!({"type":"accessibility"}); 32];
    queries[0] = json!({"type":"foreground_window"});
    answer(&tx,json!({"progress":"核对","criteria":[{"id":1,"description":"查看窗口"}],"tool":"inspect","arguments":{"queries":queries}})).await;
    let (ctx, tx) = f.plan().await;
    let results = ctx["tool_result"].as_array().unwrap();
    assert_eq!(results.len(), 32);
    assert_eq!(results[0]["window"]["title"], "Notes");
    for (idx, result) in results.iter().enumerate().skip(1) {
        diagnostic(result, &format!("arguments.queries[{idx}].scope"));
    }
    answer(&tx, done(&ctx, "已检查")).await;
    terminal(r, "completed").await;
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_19_inspect_preserves_positional_query_boundaries() {
    let mut device = MockRemoteDevice::new();
    device.foreground = Some(("app.notes", "Notes"));
    let mut f = Fixture::new(device, 32768).await;
    let prior = f.task("查历史").await;
    let (ctx, tx) = f.plan().await;
    answer(&tx, done(&ctx, "abc")).await;
    terminal(prior, "completed").await;
    let r = f.task("核对").await;
    let (ctx, tx) = f.plan().await;
    let id = ctx["records"][0]["task_id"].as_str().unwrap();
    answer(&tx,json!({"progress":"核对","criteria":[{"id":1,"description":"查看窗口"}],"tool":"inspect","arguments":{"queries":[
        ["foreground_window"], ["screenshot"], ["history",id,1,1],
        ["history",id], ["foreground_window",false], [], [1], ["history",id,-1,1]
    ]}})).await;
    let (ctx, tx) = f.plan().await;
    let results = ctx["tool_result"].as_array().unwrap();
    assert_eq!(results.len(), 8);
    assert_eq!(results[0]["window"]["title"], "Notes");
    assert_eq!(results[1]["source"], "screenshot");
    assert_eq!(results[2]["summary"], "b");
    for invalid in &results[3..] {
        assert!(invalid["error"].is_string());
    }
    answer(&tx, done(&ctx, "已检查")).await;
    terminal(r, "completed").await;
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}
