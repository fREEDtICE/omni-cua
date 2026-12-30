use super::*;

fn agent_context(body: &Value) -> Value {
    serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap()
}

fn redispatch() -> Value {
    let mut call = dispatch();
    call.as_object_mut().unwrap().remove("criteria");
    call["progress"] = json!("重新定位后点击");
    call
}

#[tokio::test]
async fn e2e_14_stale_scroll_frame_cannot_authorize_coordinate_click() {
    let mut f = Fixture::start().await;
    let response = f.task("滚动后定位").await;
    let (first, tx) = f.plan().await;
    assert_eq!(first["observation"]["stale"], false);
    let (agent_body, agent) = f.delegate(&tx).await;
    let ctx = agent_context(&agent_body);
    assert_eq!(ctx["observation"]["stale"], false);
    assert!(
        !ctx["observation"]["evidence_ref"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    piece(
        &agent,
        "{\"op\":\"vision.wheel\",\"dx\":0,\"dy\":-5}\n{\"op\":\"look\"}\n",
        Value::Null,
    )
    .await;
    // No frame is published, so the bounded post-action sample times out and
    // the next round receives the previous frame explicitly marked stale.
    let (stale_body, stale_tx) = f.next().await;
    let stale = agent_context(&stale_body);
    assert_eq!(stale["observation"]["stale"], true);
    assert_eq!(stale["observation"]["evidence_ref"], json!(""));
    assert_eq!(*f.device.executed_ops.lock().unwrap(), ["wheel"]);
    assert_eq!(f.device.received.lock().unwrap().len(), 1);
    // A frame arriving after the request was built must not retroactively
    // authorize the stale coordinates of that request.
    let fresh = f.device.publish_next_frame();
    piece(
        &stale_tx,
        "{\"op\":\"vision.click\",\"x\":0.5,\"y\":0.5}\n{\"op\":\"look\"}\n",
        Value::Null,
    )
    .await;
    let (blocked_body, blocked_tx) = f.next().await;
    assert!(
        blocked_body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("read-only Planner"),
        "a coordinate write from a stale observation must interrupt the assignment"
    );
    let blocked: Value =
        serde_json::from_str(blocked_body["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(blocked["tool_result"]["status"], "blocked");
    assert!(
        blocked["tool_result"]["reason"]
            .as_str()
            .unwrap()
            .contains("stale")
    );
    let execution = blocked["tool_result"]["execution"].as_array().unwrap();
    assert_eq!(execution.len(), 1);
    assert_eq!(execution[0]["command"], "vision.wheel");
    assert_eq!(blocked["observation"]["stale"], false);
    assert_eq!(blocked["observation"]["frame_seq"], fresh);
    assert!(
        !blocked["observation"]["evidence_ref"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert_eq!(*f.device.executed_ops.lock().unwrap(), ["wheel"]);
    assert_eq!(f.device.received.lock().unwrap().len(), 1);
    assert_eq!(f.device.received.lock().unwrap()[0]["op"], "wheel");
    // The same frame now delivered to a new round authorizes a normal click.
    answer(&blocked_tx, redispatch()).await;
    let (fresh_body, fresh_tx) = f.next().await;
    let fresh_ctx = agent_context(&fresh_body);
    assert_eq!(fresh_ctx["observation"]["stale"], false);
    assert_eq!(fresh_ctx["observation"]["frame_seq"], fresh);
    assert!(
        !fresh_ctx["observation"]["evidence_ref"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    piece(
        &fresh_tx,
        "{\"op\":\"vision.click\",\"x\":0.5,\"y\":0.5}\n{\"op\":\"look\"}\n",
        Value::Null,
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while f.device.received.lock().unwrap().len() < 5 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *f.device.executed_ops.lock().unwrap(),
        [
            "wheel",
            "pointer_move",
            "pointer_down",
            "sleep",
            "pointer_up"
        ]
    );
    let received = f.device.received.lock().unwrap().clone();
    assert_eq!(received[1]["op"], "pointer_move");
    assert_eq!(received[1]["x"], 0.5);
    assert_eq!(received[1]["y"], 0.5);
    assert_eq!(received[2]["op"], "pointer_down");
    assert_eq!(received[3]["op"], "sleep");
    assert_eq!(received[4]["op"], "pointer_up");
    let (after_body, after_tx) = f.next().await;
    assert_eq!(agent_context(&after_body)["observation"]["stale"], true);
    finish(
        &after_tx,
        "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"clicked\"}\n",
    )
    .await;
    let (review_body, review_tx) = f.next().await;
    let review =
        serde_json::from_str::<Value>(review_body["messages"][1]["content"].as_str().unwrap())
            .unwrap();
    assert_eq!(review["tool_result"]["status"], "completed");
    answer(
        &review_tx,
        json!({"progress":"已点击","tool":"report_task_result","arguments":{"status":"blocked","summary":"已定位并点击","reason":"测试结束","evidence_refs":[]}}),
    )
    .await;
    terminal(response, "stagnated").await;
}

#[tokio::test]
async fn e2e_14_scroll_and_click_in_same_batch_requires_new_frame() {
    let mut f = Fixture::start().await;
    let response = f.task("同批滚动后点击").await;
    let (_, tx) = f.plan().await;
    let (agent_body, agent) = f.delegate(&tx).await;
    assert_eq!(agent_context(&agent_body)["observation"]["stale"], false);
    piece(
        &agent,
        "{\"op\":\"vision.wheel\",\"dx\":0,\"dy\":-5}\n{\"op\":\"vision.click\",\"x\":0.5,\"y\":0.5}\n{\"op\":\"look\"}\n",
        Value::Null,
    )
    .await;
    let (blocked_body, blocked_tx) = f.next().await;
    assert!(
        blocked_body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("read-only Planner")
    );
    let blocked: Value =
        serde_json::from_str(blocked_body["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(blocked["tool_result"]["status"], "blocked");
    assert!(
        blocked["tool_result"]["reason"]
            .as_str()
            .unwrap()
            .contains("stale")
    );
    assert_eq!(*f.device.executed_ops.lock().unwrap(), ["wheel"]);
    assert_eq!(f.device.received.lock().unwrap().len(), 1);
    assert_eq!(f.device.received.lock().unwrap()[0]["op"], "wheel");
    answer(
        &blocked_tx,
        json!({"progress":"受阻","tool":"report_task_result","arguments":{"status":"blocked","summary":"未执行过期点击","reason":"滚动后缺少新画面","evidence_refs":[]}}),
    )
    .await;
    terminal(response, "stagnated").await;
}

#[tokio::test]
async fn e2e_14_fresh_batch_continuous_input_then_drag_remains_usable() {
    let mut f = Fixture::start().await;
    let response = f.task("输入并拖动").await;
    let (_, tx) = f.plan().await;
    let (agent_body, agent) = f.delegate(&tx).await;
    assert_eq!(agent_context(&agent_body)["observation"]["stale"], false);
    piece(
        &agent,
        "{\"op\":\"vision.type\",\"text\":\"测试\"}\n{\"op\":\"vision.drag\",\"from\":[0.2,0.5],\"to\":[0.8,0.5],\"duration_ms\":500}\n{\"op\":\"look\"}\n",
        Value::Null,
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while f
            .device
            .received
            .lock()
            .unwrap()
            .last()
            .is_none_or(|a| a["op"] != "pointer_up")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let ops = f.device.executed_ops.lock().unwrap().clone();
    assert_eq!(ops[0], "text_input");
    assert_eq!(ops[2], "pointer_down");
    assert_eq!(ops.last().unwrap(), "pointer_up");
    let received = f.device.received.lock().unwrap().clone();
    assert_eq!(received[0]["text"], "测试");
    assert_eq!(received[2]["op"], "pointer_down");
    assert_eq!(received.last().unwrap()["op"], "pointer_up");
    let (after_body, after_tx) = f.next().await;
    assert_eq!(agent_context(&after_body)["observation"]["stale"], true);
    finish(
        &after_tx,
        "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"done\"}\n",
    )
    .await;
    let (review_body, review_tx) = f.next().await;
    let review =
        serde_json::from_str::<Value>(review_body["messages"][1]["content"].as_str().unwrap())
            .unwrap();
    let execution = review["tool_result"]["execution"].as_array().unwrap();
    assert_eq!(execution.len(), 2);
    assert_eq!(execution[0]["command"], "vision.type");
    assert_eq!(execution[1]["command"], "vision.drag");
    assert!(execution.iter().all(|e| e["ok"] == true));
    answer(
        &review_tx,
        json!({"progress":"已核实","tool":"report_task_result","arguments":{"status":"blocked","summary":"已完成输入和拖动","reason":"测试结束","evidence_refs":[]}}),
    )
    .await;
    terminal(response, "stagnated").await;
}

#[tokio::test]
async fn e2e_08_complete_objects_dispatch_without_lf_then_look_cuts_tail() {
    let mut f = Fixture::start().await;
    let response = f.task("增量输入").await;
    let (_, tx) = f.plan().await;
    let (_, agent) = f.delegate(&tx).await;
    piece(
        &agent,
        "{\"op\":\"vision.type\",\"text\":\"alpha\"}",
        Value::Null,
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while f.device.received.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *f.device.received.lock().unwrap(),
        vec![json!({"op":"text_input","text":"alpha"})]
    );
    piece(
        &agent,
        "{\"op\":\"vision.press\",\"key\":\"enter\"}",
        Value::Null,
    )
    .await;
    timeout(Duration::from_secs(2), async {
        while f.device.received.lock().unwrap().len() < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    f.device.publish_next_frame();
    piece(
        &agent,
        "{\"op\":\"look\"}{\"op\":\"vision.type\",\"text\":\"tail\"}",
        Value::Null,
    )
    .await;
    let received = f.device.received.lock().unwrap().clone();
    assert_eq!(received.len(), 4);
    assert_eq!(received[1]["op"], "key_down");
    assert_eq!(received[2]["op"], "sleep");
    assert_eq!(received[3]["op"], "key_up");
    let (actor, agent2) = f.next().await;
    assert!(actor.to_string().contains("alpha"));
    assert!(!actor.to_string().contains("tail"));
    finish(
        &agent2,
        "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"stage\"}",
    )
    .await;
    let (plan, reply) = f.plan().await;
    let execution = plan["tool_result"]["execution"].as_array().unwrap();
    assert_eq!(execution.len(), 2);
    assert_eq!(execution[0]["command"], "vision.type");
    assert_eq!(execution[1]["command"], "vision.press");
    assert_eq!(plan["tool_result"]["status"], "completed");
    assert_eq!(plan["tool_result"]["summary"], "stage");
    answer(&reply, done(&plan, "核实后完成")).await;
    terminal(response, "completed").await;
    assert_eq!(f.device.received.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn e2e_08_split_nested_escaped_objects_wait_for_close_before_dispatch() {
    let mut f = Fixture::start().await;
    let response = f.task("跨片嵌套").await;
    let (_, tx) = f.plan().await;
    let (_, agent) = f.delegate(&tx).await;
    let text = "brace } quote \" slash \\ { 中文";
    let action = json!({"op":"vision.type","text":text}).to_string();
    let head = action.len() - 1;
    let cut1 = action.find("\\\"").unwrap() + 1;
    let cut2 = action[cut1..].find("\\\\").unwrap() + cut1 + 1;
    assert!(cut1 < cut2 && cut2 < head);
    piece(&agent, &action[..cut1], Value::Null).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(f.device.received.lock().unwrap().is_empty());
    piece(&agent, &action[cut1..cut2], Value::Null).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(f.device.received.lock().unwrap().is_empty());
    piece(&agent, &action[cut2..head], Value::Null).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(f.device.received.lock().unwrap().is_empty());
    piece(&agent, "}", Value::Null).await;
    timeout(Duration::from_secs(2), async {
        while f.device.received.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.device.received.lock().unwrap()[0]["text"], text);
    let nested = json!({"op":"vision.press","key":{"char":"{"}}).to_string();
    piece(&agent, &nested, Value::Null).await;
    timeout(Duration::from_secs(2), async {
        while f.device.received.lock().unwrap().len() < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        f.device.received.lock().unwrap()[1]["key"],
        json!({"char":"{"})
    );
    f.device.publish_next_frame();
    piece(&agent, "{\"op\":\"look\"}", Value::Null).await;
    let (_, agent2) = f.next().await;
    finish(
        &agent2,
        "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"split\"}",
    )
    .await;
    let (plan, reply) = f.plan().await;
    assert_eq!(plan["tool_result"]["status"], "completed");
    answer(&reply, done(&plan, "完成")).await;
    terminal(response, "completed").await;
}

#[tokio::test]
async fn e2e_08_standalone_report_waits_for_normal_end_without_trailing_lf() {
    let mut f = Fixture::start().await;
    let response = f.task("报告尾").await;
    let (_, tx) = f.plan().await;
    let (_, agent) = f.delegate(&tx).await;
    let report = json!({"op":"report","status":"completed","summary":"stage done"}).to_string();
    piece(&agent, &report, Value::Null).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        f.requests.try_recv().is_err(),
        "standalone report must wait for upstream end"
    );
    finish(&agent, "").await;
    let (plan, reply) = f.plan().await;
    assert_eq!(plan["tool_result"]["status"], "completed");
    assert_eq!(plan["tool_result"]["summary"], "stage done");
    answer(&reply, done(&plan, "核实后完成")).await;
    terminal(response, "completed").await;
    f.no_write();
}

#[tokio::test]
async fn e2e_08_abnormal_upstream_end_discards_standalone_report() {
    let mut f = Fixture::start().await;
    let response = f.task("断流报告").await;
    let (_, tx) = f.plan().await;
    let (_, agent) = f.delegate(&tx).await;
    let report = json!({"op":"report","status":"completed","summary":"claim"}).to_string();
    piece(&agent, &report, Value::Null).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(f.requests.try_recv().is_err());
    drop(agent);
    let (plan, reply) = f.plan().await;
    assert_eq!(plan["tool_result"]["status"], "blocked");
    assert!(!plan.to_string().contains("claim"));
    answer(
        &reply,
        json!({"tool":"report_task_result","progress":"受阻","arguments":{"status":"blocked","summary":"上游断流","reason":"未见正常结束","evidence_refs":[plan["observation"]["evidence_ref"]]}}),
    )
    .await;
    terminal(response, "stagnated").await;
    f.no_write();
}

#[tokio::test]
async fn e2e_08_standalone_queries_wait_for_normal_end() {
    for (op, content, expected) in [
        ("history", "{\"op\":\"history\"}", json!({"batches":0})),
        (
            "recall",
            "{\"op\":\"recall\",\"id\":\"bad\"}",
            json!({"error":"unavailable","diagnostic":{
                "stage":"validation","code":"invalid_value","field":"id",
                "expected":"available zero-based record index"
            }}),
        ),
    ] {
        let mut f = Fixture::start().await;
        let response = f.task(op).await;
        let (_, tx) = f.plan().await;
        let (_, agent) = f.delegate(&tx).await;
        piece(&agent, content, Value::Null).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            f.requests.try_recv().is_err(),
            "standalone {op} must wait for upstream end"
        );
        finish(&agent, "").await;
        let (body, agent) = f.next().await;
        let ctx = agent_context(&body);
        assert_eq!(ctx["latest_feedback"]["call"], op);
        assert_eq!(ctx["latest_feedback"]["result"], expected);
        finish(
            &agent,
            "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"stage done\"}\n",
        )
        .await;
        let (plan, reply) = f.plan().await;
        assert_eq!(plan["tool_result"]["status"], "completed");
        answer(&reply, done(&plan, "核实后完成")).await;
        terminal(response, "completed").await;
        f.no_write();
    }
}

#[tokio::test]
async fn e2e_14_invalid_independent_fields_stop_before_upstream_end() {
    for (label, content) in [
        (
            "missing summary",
            "{\"op\":\"report\",\"status\":\"blocked\",\"reason\":\"缺少依据\"}",
        ),
        (
            "blank summary",
            "{\"op\":\"report\",\"status\":\"partial\",\"summary\":\" \\t \",\"reason\":\"补充\"}",
        ),
        ("history extra", "{\"op\":\"history\",\"extra\":true}"),
        (
            "recall extra",
            "{\"op\":\"recall\",\"id\":0,\"extra\":true}",
        ),
        ("recall missing id", "{\"op\":\"recall\"}"),
        (
            "recall unknown only key",
            "{\"op\":\"recall\",\"extra\":true}",
        ),
    ] {
        let mut f = Fixture::start().await;
        let response = f.task(label).await;
        let (_, tx) = f.plan().await;
        let (_, agent) = f.delegate(&tx).await;
        piece(&agent, content, Value::Null).await;
        let (plan, reply) = timeout(Duration::from_secs(2), f.plan()).await.unwrap();
        assert_eq!(plan["tool_result"]["status"], "blocked", "{label}");
        assert!(plan["tool_result"].get("summary").is_none(), "{label}");
        let refs = if plan["observation"]["evidence_ref"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
        {
            json!([plan["observation"]["evidence_ref"]])
        } else {
            json!([])
        };
        answer(
            &reply,
            json!({"tool":"report_task_result","progress":"受阻","arguments":{"status":"blocked","summary":"已截停","reason":"协议错误","evidence_refs":refs}}),
        )
        .await;
        terminal(response, "stagnated").await;
        f.no_write();
    }
}

#[tokio::test]
async fn e2e_08_malformed_incremental_rounds_stop_without_tail() {
    let oversized = format!(
        "{{\"op\":\"vision.type\",\"text\":\"{}\"}}",
        "x".repeat(17_000)
    );
    let cases = [
        (
            "duplicate field",
            String::from("{\"op\":\"vision.type\",\"text\":\"alpha\",\"text\":\"tail\"}"),
            0usize,
            false,
        ),
        (
            "two independent reports",
            String::from(
                "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"one\"}{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"two\"}",
            ),
            0,
            false,
        ),
        (
            "report then action",
            String::from(
                "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"one\"}{\"op\":\"vision.type\",\"text\":\"tail\"}",
            ),
            0,
            false,
        ),
        (
            "action then report",
            String::from(
                "{\"op\":\"vision.type\",\"text\":\"alpha\"}{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"claim\"}",
            ),
            1,
            false,
        ),
        (
            "truncated report tail",
            String::from(
                "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"one\"}{\"op\":\"vision",
            ),
            0,
            true,
        ),
        (
            "closed action runs once but EOF cannot replace the batch boundary",
            String::from(r#"{"op":"vision.type","text":"held"}"#),
            1,
            true,
        ),
        (
            "truncated action",
            String::from("{\"op\":\"vision.type\",\"text\":\"alpha\""),
            0,
            true,
        ),
        (
            "top-level array",
            format!("[{}]", json!({"op":"vision.type","text":"tail"})),
            0,
            false,
        ),
        ("oversized object", oversized, 0, false),
        (
            "raw newline in string",
            String::from("{\"op\":\"vision.type\",\"text\":\"alpha\n"),
            0,
            false,
        ),
        (
            "invalid escape",
            String::from("{\"op\":\"vision.type\",\"text\":\"a\\x"),
            0,
            false,
        ),
        (
            "invalid unicode escape",
            String::from("{\"op\":\"vision.type\",\"text\":\"a\\u12G"),
            0,
            false,
        ),
        (
            "bracket mismatch",
            String::from("{\"op\":\"vision.type\",\"text\":\"alpha\",\"extra\":]"),
            0,
            false,
        ),
        (
            "illegal literal token",
            String::from("{\"op\":\"vision.type\",\"text\":\"alpha\",\"x\":tx"),
            0,
            false,
        ),
        (
            "second object after independent",
            String::from("{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"one\"}{"),
            0,
            false,
        ),
    ];
    for (label, content, writes, eof) in cases {
        let mut f = Fixture::start().await;
        let response = f.task("异常").await;
        let (_, tx) = f.plan().await;
        let (_, agent) = f.delegate(&tx).await;
        piece(&agent, &content, Value::Null).await;
        if eof {
            finish(&agent, "").await;
        }
        let (plan, reply) = f.plan().await;
        assert_eq!(plan["tool_result"]["status"], "blocked", "{label}");
        assert_eq!(f.device.received.lock().unwrap().len(), writes, "{label}");
        assert!(plan["tool_result"].get("summary").is_none(), "{label}");
        let refs = if plan["observation"]["evidence_ref"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
        {
            json!([plan["observation"]["evidence_ref"]])
        } else {
            json!([])
        };
        answer(
            &reply,
            json!({"tool":"report_task_result","progress":"受阻","arguments":{"status":"blocked","summary":"已截停","reason":"协议错误","evidence_refs":refs}}),
        )
        .await;
        terminal(response, "stagnated").await;
    }
}
