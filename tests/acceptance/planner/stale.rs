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
