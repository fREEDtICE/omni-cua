//! E2E-08/13/14/19–22. A real runtime process, isolated HTTP device and
//! controlled provider stream. Verify all actions at the receiving endpoint.
use crate::e2e_harness::*;
use axum::{
    Json, Router,
    response::sse::{Event, Sse},
    routing::post,
};
use serde_json::{Value, json};
use std::{convert::Infallible, path::Path, sync::atomic::Ordering};
use tokio::{
    sync::mpsc,
    time::{Duration, timeout},
};
use tokio_stream::wrappers::ReceiverStream;

mod catalog;
mod trace;
type Reply = mpsc::Sender<Result<Event, Infallible>>;
mod guidance;
struct Fixture {
    url: String,
    device: MockRemoteDevice,
    requests: mpsc::Receiver<(Value, Reply)>,
    _runtime: crate::ChildKillGuard,
    servers: [tokio::task::JoinHandle<()>; 2],
    dir: tempfile::TempDir,
    _slot: tokio::sync::SemaphorePermit<'static>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort()
        }
    }
}
impl Fixture {
    async fn start() -> Self {
        Self::new(MockRemoteDevice::new(), 128000).await
    }
    async fn new(device: MockRemoteDevice, window: u32) -> Self {
        Self::configured(device, window, None).await
    }
    async fn configured(mut device: MockRemoteDevice, window: u32, trace: Option<&Path>) -> Self {
        // Each fixture starts a separate multi-threaded binary and durable
        // journal. Bound concurrent fixtures before starting any task clocks.
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let slot = SLOTS.acquire().await.unwrap();
        device.png_frame = Some(|seq| grayscale(&vec![seq as u8; 640 * 400]));
        let (node, n) = spawn_http_router(build_external_device_router(device.clone())).await;
        let (tx, requests) = mpsc::channel(16);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let tx = tx.clone();
                async move {
                    let (reply, rx) = mpsc::channel(16);
                    tx.send((body, reply)).await.unwrap();
                    Sse::new(ReceiverStream::new(rx))
                }
            }),
        );
        let (upstream, m) = spawn_http_router(app).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[roles]
planner="p"
vision="p"
[models.p]
model="isolated"
base_url="{upstream}/v1"
provider="openai_compatible"
coord_space="normalized_1"
image_max_long_edge=640
context_window={window}
stream=true
capabilities=["text","image","json","vision"]
"#
            ),
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let (api, runtime) = trace::spawn(&path, trace);
        let created=reqwest::Client::new().post(format!("{api}/v1/sessions")).json(&json!({
            "remote_node_url":node,"model":{"model":"unused","provider":"openai_compatible","coord_space":"normalized_1","stream":true,
            "base_url":"http://127.0.0.1:1","image_max_long_edge":640}
        })).send().await.unwrap().error_for_status().unwrap().json::<Value>().await.unwrap();
        let url = format!(
            "{api}/v1/sessions/{}",
            created["session_id"].as_str().unwrap()
        );
        Self {
            url,
            device,
            requests,
            _runtime: runtime,
            servers: [n, m],
            _slot: slot,
            dir,
        }
    }
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("{}/{path}", self.url))
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    async fn task(&self, goal: &str) -> reqwest::Response {
        self.post("tasks", json!({"goal":goal,"timeout_ms":8000}))
            .await
            .error_for_status()
            .unwrap()
    }
    async fn steer(&self, mode: &str, text: &str) {
        let res = self
            .post("steer", json!({"mode":mode,"instruction":text}))
            .await
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(res["accepted"], true)
    }
    async fn status(&self) -> Value {
        reqwest::get(format!("{}/status", self.url))
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    async fn next(&mut self) -> (Value, Reply) {
        let (body, reply) = timeout(Duration::from_secs(4), self.requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(body.get("tools").is_none());
        assert_eq!(body["model"], "isolated");
        (body, reply)
    }
    async fn plan(&mut self) -> (Value, Reply) {
        let (body, reply) = self.next().await;
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("read-only Planner")
        );
        assert_eq!(image_count(&body), 1);
        let context =
            serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
        (context, reply)
    }
    async fn interrupt(
        &mut self,
        goal: &str,
        cmd: &Value,
        next: &str,
    ) -> (reqwest::Response, Value, Reply) {
        let response = self.task(goal).await;
        let (_, tx) = self.plan().await;
        answer(&tx, dispatch()).await;
        let (_, agent) = self.next().await;
        piece(&agent, &format!("{cmd}\n"), Value::Null).await;
        timeout(Duration::from_secs(2), self.device.atom_started.notified())
            .await
            .unwrap();
        self.steer("preempt_reset", next).await;
        let (ctx, tx) = self.plan().await;
        assert_eq!(ctx["operations"][0]["state"], "unknown");
        (response, ctx, tx)
    }
    async fn refreshed(&mut self, tx: Reply, goal: &str) -> (Value, Reply) {
        self.device.publish_next_frame();
        answer(&tx,json!({"progress":"查询界面","criteria":[{"id":1,"description":goal}],"tool":"inspect","arguments":{"queries":[{"type":"screenshot"}]}})).await;
        let (ctx, tx) = self.plan().await;
        assert_eq!(ctx["observation"]["stale"], false);
        (ctx, tx)
    }
    fn no_write(&self) {
        assert!(self.device.received.lock().unwrap().is_empty());
        assert!(self.device.executed_ops.lock().unwrap().is_empty());
    }
}
async fn piece(tx: &Reply, content: &str, finish: Value) {
    let data = json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":finish}]});
    tx.send(Ok(Event::default().data(data.to_string())))
        .await
        .unwrap();
}
async fn finish(tx: &Reply, output: &str) {
    piece(tx, output, json!("stop")).await;
    tx.send(Ok(Event::default().data("[DONE]"))).await.unwrap();
}
async fn answer(tx: &Reply, output: Value) {
    finish(tx, &output.to_string()).await
}
fn done(ctx: &Value, summary: &str) -> Value {
    let id = &ctx["observation"]["evidence_ref"];
    let mut value = json!({"tool":"report_task_result","progress":"已核对画面","arguments":{"status":"completed","summary":summary,"evidence_refs":[id]}});
    if ctx["task"]["checklist"]["items"]["1"].is_null() {
        value["criteria"] =
            json!([{"id":1,"description":"observed","status":"verified","evidence_refs":[id]}]);
    } else {
        value["criteria_updates"] = json!([{"id":1,"status":"verified","evidence_refs":[id]}]);
    }
    value
}
fn dispatch() -> Value {
    json!({"progress":"开始输入","criteria":[{"id":1,"description":"输入文字"}],"tool":"dispatch_agent",
        "arguments":{"objective":"输入文字","success_criteria":["编辑器显示文字"],"constraints":[],"agent":"vision"}})
}
async fn terminal(response: reqwest::Response, expected: &str) -> String {
    let body = timeout(Duration::from_secs(5), response.text())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(body.matches("event: task_").count(), 1, "{body}");
    assert!(body.contains(&format!("event: task_{expected}")), "{body}");
    body
}

#[tokio::test]
async fn e2e_19_read_only_inspect_errors_are_per_item_and_result_is_delivered() {
    let mut f = Fixture::start().await;
    let response = f.task("读字号").await;
    let (first, reply) = f.plan().await;
    assert_eq!(first["agents"], json!(["vision"]));
    answer(&reply,json!({"progress":"读取字号","criteria":[{"id":1,"description":"读取字号"}],"tool":"inspect","arguments":{"queries":[
        {"query":"bad"},{"type":"screenshot"},{"type":"accessibility","scope":"active_window","name":"字号"},{"type":"screenshot","focus":true}
    ]}})).await;
    let (next, reply) = f.plan().await;
    let results = next["tool_result"].as_array().unwrap();
    assert_eq!(results.len(), 4);
    assert!(results[0]["error"].is_string());
    assert_eq!(results[1]["source"], "screenshot");
    assert!(results[2]["error"].is_string());
    assert!(results[3]["error"].is_string());
    answer(&reply, done(&next, "字号为 16")).await;
    assert!(terminal(response, "completed").await.contains("字号为 16"));
    assert_eq!(f.status().await["completed_tasks"], 1);
    assert!(f.requests.try_recv().is_err());
    f.no_write();
    let r = f.task("复述").await;
    let (next, reply) = f.plan().await;
    assert_eq!(next["records"][0]["summary"], "字号为 16");
    answer(&reply, done(&next, "16")).await;
    terminal(r, "completed").await;
    let r = f
        .post("tasks", json!({"context_mode":"fresh","goal":"另一个问题"}))
        .await;
    let (next, reply) = f.plan().await;
    assert_eq!(next["records"], json!([]));
    answer(&reply, done(&next, "新结论")).await;
    terminal(r, "completed").await;
}

#[tokio::test]
async fn e2e_08_planner_waits_for_seal_agent_streams_and_planner_verifies_new_pixels() {
    let mut f = Fixture::start().await;
    let mut response = f.task("输入两行").await;
    let (first, reply) = f.plan().await;
    piece(&reply, &dispatch().to_string(), Value::Null).await;
    assert!(
        timeout(Duration::from_millis(80), f.requests.recv())
            .await
            .is_err()
    );
    f.no_write();
    finish(&reply, "").await;
    let (actor, agent) = f.next().await;
    assert!(
        actor["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("vision.type")
    );
    piece(&agent,"{\"op\":\"vision.type\",\"text\":\"alpha\"}\n{\"op\":\"vision.press\",\"key\":\"enter\"}\n",Value::Null).await;
    let mut bytes = vec![];
    timeout(Duration::from_secs(3), async {
        while String::from_utf8_lossy(&bytes)
            .matches("event: action_executed")
            .count()
            < 2
        {
            bytes.extend(response.chunk().await.unwrap().unwrap());
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *f.device.executed_ops.lock().unwrap(),
        ["text_input", "key_down", "sleep", "key_up"]
    );
    assert_eq!(f.device.received.lock().unwrap()[0]["text"], "alpha");
    assert!(!String::from_utf8_lossy(&bytes).contains("alpha"));
    f.device.publish_next_frame();
    piece(
        &agent,
        "{\"op\":\"look\"}\n{\"op\":\"vision.type\",\"text\":\"tail\"}\n",
        Value::Null,
    )
    .await;
    let (actor2, agent2) = f.next().await;
    assert!(actor2.to_string().contains("alpha"));
    finish(
        &agent2,
        "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"stage\"}\n",
    )
    .await;
    let (plan, reply) = f.plan().await;
    assert_eq!(
        plan["tool_result"]["execution"].as_array().unwrap().len(),
        2
    );
    assert_ne!(
        plan["observation"]["evidence_ref"],
        first["observation"]["evidence_ref"]
    );
    assert_eq!(plan["valid_refs"].as_array().unwrap().len(), 1);
    answer(&reply, done(&plan, "核实后完成")).await;
    let body = terminal(response, "completed").await;
    assert!(body.contains("核实后完成"));
    assert_eq!(f.device.received.lock().unwrap().len(), 4);
    assert_eq!(f.device.stop_calls.load(Ordering::SeqCst), 1);
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_22_report_and_append_share_one_commit_and_blocked_halts_queue() {
    let mut f = Fixture::start().await;
    let response = f.task("A").await;
    let (first, reply) = f.plan().await;
    let report = done(&first, "北京逐日预报");
    piece(&reply, &report.to_string(), Value::Null).await;
    f.steer("enqueue", "B").await;
    f.steer("enqueue", "C").await;
    f.steer("add_subgoal", "选择出行日期").await;
    finish(&reply, "").await;
    let (sub, reply) = f.plan().await;
    assert_eq!(sub["task"]["goal"], "选择出行日期");
    assert_eq!(sub["task"]["accepted"][0][1], "北京逐日预报");
    assert_eq!(sub["task"]["task_id"], first["task"]["task_id"]);
    assert_ne!(sub["task"]["goal_id"], first["task"]["goal_id"]);
    let status = f.status().await;
    assert_eq!(status["completed_tasks"], 0);
    assert_eq!(status["pending_queue_len"], 2);
    answer(&reply, done(&sub, "北京逐日预报与日期")).await;
    let (b, reply) = f.plan().await;
    assert_eq!(b["task"]["goal"], "B");
    assert_eq!(b["records"][0]["summary"], "北京逐日预报与日期");
    assert_eq!(f.status().await["completed_tasks"], 1);
    let mut report = done(&b, "上海数据缺失");
    report["criteria"][0]["status"] = json!("unknown");
    report["arguments"]["status"] = json!("blocked");
    report["arguments"]["reason"] = json!("查询失败且无备用来源");
    answer(&reply, report).await;
    let body = terminal(response, "stagnated").await;
    assert!(body.contains("上海数据缺失") && body.contains("查询失败且无备用来源"));
    assert_eq!(f.status().await["completed_tasks"], 1);
    assert_eq!(f.status().await["pending_queue_len"], 0);
    assert!(f.requests.try_recv().is_err());
    f.no_write();
}

#[tokio::test]
async fn e2e_21_preempt_drops_old_queue_late_output_and_revision() {
    let mut f = Fixture::start().await;
    let response = f.task("旧任务").await;
    let (a, old) = f.plan().await;
    piece(&old, &dispatch().to_string(), Value::Null).await;
    f.steer("steer_amend", "修订内容").await;
    let (amended, second) = f.plan().await;
    assert_eq!(amended["task"]["revision"], 2);
    assert_eq!(a["task"]["goal_id"], amended["task"]["goal_id"]);
    assert_eq!(amended["task"]["amendments"], json!(["修订内容"]));
    f.steer("enqueue", "旧队列").await;
    f.steer("preempt_reset", "全新任务").await;
    f.steer("enqueue", "新队列").await;
    let (fresh, reply) = f.plan().await;
    assert_eq!(fresh["task"]["goal"], "全新任务");
    assert!(!fresh.to_string().contains('旧'));
    assert!(!fresh.to_string().contains("修订内容"));
    assert_eq!(fresh["task"]["revision"], 1);
    assert_ne!(a["task"]["task_id"], fresh["task"]["task_id"]);
    drop((old, second));
    answer(&reply, done(&fresh, "完成一")).await;
    let (last, reply) = f.plan().await;
    assert_eq!(last["task"]["goal"], "新队列");
    answer(&reply, done(&last, "完成二")).await;
    terminal(response, "completed").await;
    assert_eq!(f.status().await["completed_tasks"], 2);
    f.no_write();
}

#[tokio::test]
async fn e2e_13_cancel_after_first_task_and_disconnect_retain_uncertain_effect() {
    let mut f = Fixture::new(MockRemoteDevice::with_block_atoms(true), 128000).await;
    let response = f.task("A").await;
    let (a, reply) = f.plan().await;
    f.steer("enqueue", "B").await;
    f.steer("enqueue", "C").await;
    answer(&reply, done(&a, "result A")).await;
    let (b, reply) = f.plan().await;
    assert_eq!(b["task"]["goal"], "B");
    answer(&reply, dispatch()).await;
    let (_, actor) = f.next().await;
    piece(
        &actor,
        "{\"op\":\"vision.type\",\"text\":\"sensitive text\"}\n",
        Value::Null,
    )
    .await;
    timeout(Duration::from_secs(2), f.device.atom_started.notified())
        .await
        .unwrap();
    drop(response);
    timeout(Duration::from_secs(4), async {
        while f.status().await["phase"] != "idle" {
            tokio::time::sleep(Duration::from_millis(20)).await
        }
    })
    .await
    .unwrap();
    let status = f.status().await;
    assert_eq!(status["completed_tasks"], 1);
    assert_eq!(status["pending_queue_len"], 0);
    assert!(status["recent_ledger"].to_string().contains("result A"));
    let journal =
        std::fs::read_to_string(f.dir.path().join("runtime-state/operations.json")).unwrap();
    assert!(journal.contains("unknown") && !journal.contains("sensitive text"));
    assert_eq!(f.device.stop_calls.load(Ordering::SeqCst), 1);
    assert!(f.requests.try_recv().is_err());
    assert_eq!(
        f.post("steer", json!({"instruction":"late"}))
            .await
            .status(),
        409
    );
}

#[tokio::test]
async fn e2e_20_irreducible_context_never_contacts_upstream() {
    let mut f = Fixture::new(MockRemoteDevice::new(), 512).await;
    let r = f.task("小预算").await;
    assert!(terminal(r, "failed").await.contains("context_window"));
    assert!(f.requests.try_recv().is_err());
    f.no_write();
}

#[tokio::test]
async fn e2e_14_single_stage_block_is_not_a_terminal_and_may_be_verified() {
    let mut f = Fixture::start().await;
    let r = f.task("查询").await;
    let (_, reply) = f.plan().await;
    answer(&reply, dispatch()).await;
    let (_, agent) = f.next().await;
    finish(
        &agent,
        "{\"op\":\"report\",\"status\":\"blocked\",\"reason\":\"联系人重名\"}\n",
    )
    .await;
    let (ctx, reply) = f.plan().await;
    assert_eq!(ctx["tool_result"]["status"], "blocked");
    assert_eq!(f.status().await["phase"], "running");
    answer(&reply, done(&ctx, "画面已显示组织信息")).await;
    terminal(r, "completed").await;
    f.no_write();
}

#[tokio::test]
async fn e2e_08_three_invalid_decisions_do_not_execute_or_request_a_fourth() {
    let mut f = Fixture::start().await;
    let r = f.task("检查").await;
    for output in [
        "{",
        "[{},{}]",
        "{\"tool\":\"vision.type\",\"arguments\":{}}",
    ] {
        let (context, reply) = f.plan().await;
        assert_eq!(context["task"]["checklist"]["items"], json!({}));
        finish(&reply, output).await;
    }
    assert!(terminal(r, "failed").await.contains("two corrections"));
    f.no_write();
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_14_replaced_frame_is_not_current_proof_even_when_the_model_saw_it() {
    let mut f = Fixture::start().await;
    let r = f.task("读取当前时间").await;
    let (first, tx) = f.plan().await;
    f.device.publish_next_frame();
    tokio::time::sleep(Duration::from_millis(60)).await;
    answer(&tx, done(&first, "过期答案")).await;
    let (second, tx) = f.plan().await;
    let old = &first["observation"]["evidence_ref"];
    assert_ne!(second["observation"]["evidence_ref"], *old);
    assert!(!second["valid_refs"].as_array().unwrap().contains(old));
    answer(&tx, done(&second, "最新时间")).await;
    let body = terminal(r, "completed").await;
    assert!(body.contains("最新时间") && !body.contains("过期答案"));
    f.no_write();
}

#[tokio::test]
async fn e2e_08_corrections_keep_valid_criteria_then_execute_one_query() {
    let mut f = Fixture::start().await;
    let r = f.task("检查").await;
    let (first, tx) = f.plan().await;
    let invalid = json!({"criteria":[{"id":1,"description":"当前状态"}],"progress":"非法调用","tool":"inspect","arguments":{"queries":[]}});
    answer(&tx, invalid).await;
    let (second, tx) = f.plan().await;
    assert_eq!(
        second["task"]["checklist"]["items"]["1"]["status"],
        "unknown"
    );
    let mut attempt = json!({"progress":"只读查询","tool":"inspect","arguments":{"queries":[{"type":"foreground_window"}]},"criteria_updates":[
        {"id":1,"status":"verified","evidence_refs":["never-sent"]}]});
    answer(&tx, attempt.clone()).await;
    let (third, tx) = f.plan().await;
    assert_eq!(third["tool_result"]["correction"], 2);
    assert!(
        third["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("INVALID_EVIDENCE_REF")
    );
    assert_eq!(
        third["task"]["checklist"]["items"],
        second["task"]["checklist"]["items"]
    );
    let before = f.device.scans.lock().unwrap().len();
    attempt["criteria_updates"][0]["evidence_refs"] = json!([first["observation"]["evidence_ref"]]);
    answer(&tx, attempt).await;
    let (after, tx) = f.plan().await;
    assert_eq!(
        after["task"]["checklist"]["items"]["1"]["status"],
        "verified"
    );
    assert_eq!(f.device.scans.lock().unwrap().len(), before + 1);
    answer(&tx, done(&after, "ok")).await;
    terminal(r, "completed").await;
    f.no_write();
}

#[tokio::test]
async fn e2e_13_local_timeout_returns_control_task_deadline_terminates_run() {
    let mut f = Fixture::start().await;
    for local in [true, false] {
        let r = f
            .post(
                "tasks",
                json!({"goal":"有时限","limits":{"timeout_ms":if local{4000}else{500}}}),
            )
            .await;
        let (_, tx) = f.plan().await;
        let mut d = dispatch();
        d["arguments"]["limits"] = json!({"timeout_ms":if local{250}else{500}});
        answer(&tx, d).await;
        let (request, actor) = f.next().await;
        let input = request["messages"][1]["content"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(input).unwrap()["assignment"]["agent"],
            "vision"
        );
        if local {
            let (ctx, tx) = f.plan().await;
            assert_eq!(ctx["tool_result"]["stop_reason"], "timeout");
            answer(&tx, done(&ctx, "根据现有画面核实")).await;
            terminal(r, "completed").await;
        } else {
            terminal(r, "failed").await;
            assert!(f.requests.try_recv().is_err());
        }
        drop(actor);
        f.no_write();
    }
    assert_eq!(
        f.post(
            "tasks",
            json!({"goal":"有硬上限","limits":{"max_tokens":1000}})
        )
        .await
        .status(),
        422
    );
}

// These mirror user tasks at the command boundary. The fixture sends synthetic
// frames, so this suite cannot establish a real application's final UI state.
async fn isolated(case: &str, batches: Vec<Vec<Value>>) -> Vec<Value> {
    let goal = crate::user_evidence::goal(case).replace("{url}", "http://127.0.0.1:3333/board");
    let mut node = MockRemoteDevice::new();
    let recovery = case == "11";
    node.missing_app = recovery.then_some("FakeNonExistentApp999");
    let mut f = Fixture::new(node, 128000).await;
    let mut response = f.task(&goal).await;
    let (first, tx) = f.plan().await;
    assert_eq!(first["task"]["goal"], goal);
    let mut call = dispatch();
    call["criteria"][0]["description"] = json!(goal);
    call["arguments"]["objective"] = json!(goal);
    call["arguments"]["success_criteria"] = json!([goal]);
    answer(&tx, call).await;
    let mut seq = first["observation"]["frame_seq"].as_u64().unwrap();
    let mut total = 0;
    let mut bytes = vec![];
    for batch in batches {
        let (actor, tx) = f.next().await;
        let ctx: Value =
            serde_json::from_str(actor["messages"][1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(ctx["observation"]["frame_seq"], seq);
        if recovery && total == 1 {
            assert_eq!(
                ctx["latest_feedback"]["batch"][0]["result"]["error_code"],
                "APP_NOT_FOUND"
            );
        }
        assert_eq!(ctx["observation"]["stale"], false);
        assert_eq!(image_count(&actor), 1);
        total += batch.len();
        for command in batch {
            let mut line = format!("{command}\n");
            if recovery && total == 1 {
                // The original application's trailing commands must not land in whatever has focus.
                line.push_str("{\"op\":\"vision.type\",\"text\":\"discard me\"}\n");
            }
            piece(&tx, &line, Value::Null).await;
        }
        timeout(Duration::from_secs(3), async {
            while String::from_utf8_lossy(&bytes)
                .matches("event: action_executed")
                .count()
                < total
            {
                bytes.extend(response.chunk().await.unwrap().unwrap());
            }
        })
        .await
        .unwrap();
        seq = f.device.publish_next_frame();
        if !recovery || total != 1 {
            piece(&tx, "{\"op\":\"look\"}\n", Value::Null).await;
        }
    }
    let (_, tx) = f.next().await;
    finish(
        &tx,
        "{\"op\":\"report\",\"status\":\"completed\",\"summary\":\"done\"}\n",
    )
    .await;
    let (review, tx) = f.plan().await;
    assert_eq!(review["observation"]["frame_seq"], seq);
    let execution = review["tool_result"]["execution"].as_array().unwrap();
    assert_eq!(execution.len(), total);
    let successful = if recovery {
        assert_eq!(execution[0]["ok"], false);
        assert_eq!(execution[0]["executed"], 0);
        assert_eq!(execution[0]["error_code"], "APP_NOT_FOUND");
        &execution[1..]
    } else {
        &execution[..]
    };
    assert!(successful.iter().all(|e| e["ok"] == true));
    assert_eq!(
        String::from_utf8_lossy(&bytes)
            .matches("event: action_planned")
            .count(),
        total
    );
    answer(&tx, done(&review, &goal)).await;
    bytes.extend(terminal(response, "completed").await.bytes());
    let events = assert_terminal(&String::from_utf8(bytes).unwrap(), "task_completed");
    let verified = crate::user_evidence::verified_batches(&events, true, recovery).unwrap();
    assert_eq!(verified.len(), successful.len());
    assert_eq!(f.device.stop_calls.load(Ordering::SeqCst), 1);
    assert!(f.requests.try_recv().is_err());
    f.device.received.lock().unwrap().clone()
}

fn open(kind: &str, value: &str) -> Value {
    json!({"op":"system.os_open","target":{"kind":kind,"value":value}})
}
#[tokio::test]
async fn isolated_01_safari() {
    let a = isolated("01-safari", vec![vec![open("app_id", "com.apple.Safari")]]).await;
    assert_eq!(
        a,
        json!([{"op":"os_open","target":{"kind":"app_id","value":"com.apple.Safari"}}])
            .as_array()
            .unwrap()
            .clone()
    );
}
#[tokio::test]
async fn isolated_01_browser() {
    let url = "https://example.com/";
    let a = isolated("01-browser", vec![vec![open("url", url)]]).await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0]["target"], json!({"kind":"url","value":url}));
}
#[tokio::test]
async fn isolated_01_scroll() {
    let a = isolated(
        "01-scroll",
        vec![vec![json!({"op":"vision.wheel","dx":0,"dy":-5})]; 3],
    )
    .await;
    assert_eq!(a.len(), 3);
    assert!(a.iter().all(|op| op["op"] == "wheel" && op["dy"] == -5));
}
#[tokio::test]
async fn isolated_08_editor() {
    let lines = ["alpha", "beta", "gamma"];
    let batch = lines
        .iter()
        .flat_map(|s| {
            [
                json!({"op":"vision.type","text":s}),
                json!({"op":"vision.press","key":"enter"}),
            ]
        })
        .collect();
    let a = isolated("08", vec![batch]).await;
    assert_eq!(a.len(), 12);
    for (chunk, line) in a.chunks_exact(4).zip(lines) {
        assert_eq!(chunk[0]["text"], line);
        assert_eq!(chunk[1]["op"], "key_down");
        assert_eq!(chunk[1]["key"], "enter");
        assert_eq!(chunk[2]["op"], "sleep");
        assert_eq!(chunk[3]["op"], "key_up");
        assert_eq!(chunk[3]["key"], "enter");
    }
}
#[tokio::test]
async fn isolated_11_calculator() {
    let a = isolated(
        "11",
        vec![
            vec![open("app_id", "FakeNonExistentApp999")],
            vec![open("app_id", "com.apple.calculator")],
            vec![
                json!({"op":"vision.type","text":"12+34"}),
                json!({"op":"vision.press","key":"enter"}),
            ],
        ],
    )
    .await;
    assert_eq!(a.len(), 6);
    assert_eq!(a[0]["target"]["value"], "FakeNonExistentApp999");
    let a = &a[1..];
    assert_eq!(a[0]["target"]["value"], "com.apple.calculator");
    assert_eq!(a[1]["text"], "12+34");
    assert_eq!(a[2]["key"], "enter");
    assert_eq!(a[4]["op"], "key_up");
}
fn stroke(atoms: &[Value]) -> Vec<(f64, f64)> {
    assert_eq!(atoms[1]["op"], "pointer_down");
    assert_eq!(atoms.last().unwrap()["op"], "pointer_up");
    assert!(
        atoms[2..atoms.len() - 1]
            .iter()
            .all(|a| a["op"] == "pointer_move" || a["op"] == "sleep")
    );
    atoms
        .iter()
        .filter(|a| a["op"] == "pointer_move")
        .map(|a| (a["x"].as_f64().unwrap(), a["y"].as_f64().unwrap()))
        .collect()
}
#[tokio::test]
async fn isolated_16_remote_slider() {
    let a = isolated(
        "16",
        vec![
            vec![json!({"op":"vision.type","text":"测试"})],
            vec![json!({"op":"vision.drag","from":[0.2,0.5],"to":[0.8,0.5],"duration_ms":500})],
        ],
    )
    .await;
    assert_eq!(a[0]["text"], "测试");
    let path = stroke(&a[1..]);
    assert_eq!(path.len(), 51);
    for (i, (x, y)) in path.iter().enumerate() {
        assert!((x - (0.2 + 0.6 * i as f64 / 50.)).abs() < 1e-5);
        assert_eq!(*y, 0.5);
    }
}
#[tokio::test]
async fn isolated_18_closed_circle() {
    let points = (0..=64)
        .map(|i| {
            let angle = std::f64::consts::TAU * (i % 64) as f64 / 64.;
            [
                0.5 + 100. / 640. * angle.cos(),
                0.5 + 100. / 400. * angle.sin(),
            ]
        })
        .collect::<Vec<_>>();
    let a = isolated(
        "18",
        vec![vec![
            json!({"op":"vision.draw_path","points":points,"duration_ms":640}),
        ]],
    )
    .await;
    let p = stroke(&a);
    assert_eq!(p.len(), 65);
    assert_eq!(p.first(), p.last());
    for ((x, y), [u, v]) in p.into_iter().zip(points) {
        assert!((x - u).abs() < 1e-5 && (y - v).abs() < 1e-5);
    }
}
#[tokio::test]
async fn isolated_23_reobserve_before_each_shuffled_click() {
    let mut batches = vec![vec![open("url", "http://127.0.0.1:3333/board")]];
    let slots = [4, 6, 2, 10, 0, 1, 5, 9, 7, 8, 3];
    for k in slots {
        batches.push(vec![
            json!({"op":"vision.click","x":(k+1) as f64/12.,"y":0.5}),
        ]);
    }
    let a = isolated("23", batches).await;
    assert_eq!(a.len(), 45);
    assert_eq!(a[0]["op"], "os_open");
    for (click, k) in a[1..].chunks_exact(4).zip(slots) {
        let p = stroke(click);
        assert_eq!(p.len(), 1);
        assert!((p[0].0 - (k + 1) as f64 / 12.).abs() < 1e-5);
    }
}

#[tokio::test]
async fn e2e_13_hard_step_limit_stops_mid_batch_and_never_starts_queued_task() {
    let mut f = Fixture::start().await;
    let response = f.post("tasks", json!({"goal":"输入","max_steps":1})).await;
    let (_, tx) = f.plan().await;
    f.steer("enqueue", "不可接力").await;
    answer(&tx, dispatch()).await;
    let (_, agent) = f.next().await;
    piece(&agent,"{\"op\":\"vision.type\",\"text\":\"first\"}\n{\"op\":\"vision.type\",\"text\":\"second\"}\n",Value::Null).await;
    let body = terminal(response, "failed").await;
    assert_eq!(body.matches("event: action_executed").count(), 1);
    assert!(body.contains("action limit reached"));
    assert_eq!(f.device.received.lock().unwrap().len(), 1);
    assert_eq!(f.device.received.lock().unwrap()[0]["text"], "first");
    assert_eq!(f.device.stop_calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.status().await["pending_queue_len"], 0);
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn e2e_21_reset_during_submission_does_not_reauthorize_or_relabel_stale_pixels() {
    let mut f = Fixture::new(MockRemoteDevice::with_block_atoms(true), 128000).await;
    let (response, current, tx) = f
        .interrupt(
            "原始内容",
            &json!({"op":"vision.type","text":"do-not-repeat"}),
            "重试",
        )
        .await;
    assert_eq!(current["observation"]["stale"], true);
    assert_eq!(current["valid_refs"], json!([]));
    assert!(!current.to_string().contains("原始内容"));
    answer(&tx, dispatch()).await;
    let (blocked, tx) = f.plan().await;
    assert!(
        blocked["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("unresolved")
    );
    answer(&tx,json!({"tool":"report_task_result","progress":"待核实","arguments":{"status":"blocked","summary":"原操作效果未知","reason":"无法排除重复输入","evidence_refs":[]}})).await;
    assert!(
        terminal(response, "stagnated")
            .await
            .contains("无法排除重复输入")
    );
    assert_eq!(f.device.received.lock().unwrap().len(), 1);
    assert_eq!(f.device.stop_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn e2e_08_unsealed_decision_cannot_create_a_delegation() {
    for reason in [Value::Null, json!("length")] {
        let mut f = Fixture::start().await;
        let response = f.task("检查").await;
        let (_, tx) = f.plan().await;
        piece(&tx, &dispatch().to_string(), reason).await;
        drop(tx);
        terminal(response, "failed").await;
        assert!(f.requests.try_recv().is_err());
        assert_eq!(f.status().await["completed_tasks"], 0);
        f.no_write();
    }
}
#[tokio::test]
async fn e2e_14_dry_run_refuses_dispatch_and_does_not_publish_unaccepted_progress() {
    let mut f = Fixture::start().await;
    let response = f.post("tasks", json!({"goal":"输入","dry_run":true})).await;
    let (current, tx) = f.plan().await;
    assert_eq!(current["dry_run"], true);
    answer(&tx, dispatch()).await;
    let (rejected, tx) = f.plan().await;
    assert!(!f.status().await.to_string().contains("开始输入"));
    assert!(
        rejected["tool_result"]["error"]
            .as_str()
            .unwrap()
            .contains("dry_run")
    );
    answer(&tx,json!({"progress":"演练","tool":"report_task_result","arguments":{"status":"blocked","summary":"演练未输入","reason":"演练限制","evidence_refs":[current["observation"]["evidence_ref"]]}})).await;
    assert!(terminal(response, "stagnated").await.contains("dry_run"));
    f.no_write();
}

#[tokio::test]
async fn e2e_21_unresolved_retry_cannot_claim_completion_on_new_pixels() {
    for (old, new) in [
        ("再次输入", "再次输入"),
        ("修改系统时区", "查询时区"),
        ("设置系统时间", "现在几点了"),
        ("操作范围不明", "查看当前时间"),
    ] {
        let mut f = Fixture::new(MockRemoteDevice::with_block_atoms(true), 128000).await;
        let (response, _, tx) = f
            .interrupt(old, &json!({"op":"vision.type","text":"once"}), new)
            .await;
        let (ctx, tx) = f.refreshed(tx, new).await;
        answer(&tx, done(&ctx, "错误完成")).await;
        let (ctx, tx) = f.plan().await;
        assert!(
            ctx["tool_result"]["error"]
                .as_str()
                .unwrap()
                .contains("unresolved")
        );
        answer(&tx,json!({"tool":"report_task_result","progress":"待核实","arguments":{"status":"blocked","summary":"提交结果未知","reason":"缺少证据","evidence_refs":[ctx["observation"]["evidence_ref"]]}})).await;
        terminal(response, "stagnated").await;
        assert_eq!(f.device.received.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn e2e_21_reset_to_independent_read_does_not_resolve_an_unrelated_write() {
    for (next, cmd) in [
        ("查看当前时间", json!({"op":"vision.type","text":"weekly"})),
        ("现在几点了", json!({"op":"vision.type","text":"weekly"})),
        ("查看当前时间", json!({"op":"vision.click","x":0.3,"y":0.4})),
        ("查看当前时间", json!({"op":"vision.press","key":"enter"})),
    ] {
        let mut f = Fixture::new(MockRemoteDevice::with_block_atoms(true), 128000).await;
        let (response, _, tx) = f.interrupt("发送周报", &cmd, next).await;
        let (ctx, tx) = f.refreshed(tx, "当前时间").await;
        assert_eq!(ctx["operations"][0]["state"], "unknown");
        answer(&tx, done(&ctx, "上午九点")).await;
        drop(tx);
        assert!(terminal(response, "completed").await.contains("上午九点"));
        let expected = match cmd["op"].as_str().unwrap() {
            "vision.click" => 4,
            "vision.press" => 3,
            _ => 1,
        };
        assert_eq!(f.device.received.lock().unwrap().len(), expected);
        let journal =
            std::fs::read_to_string(f.dir.path().join("runtime-state/operations.json")).unwrap();
        assert!(journal.contains("unknown"));
    }
}

#[tokio::test]
async fn e2e_13_assignment_deadline_includes_post_grant_checks() {
    let mut node = MockRemoteDevice::new();
    node.post_grant_scan_delay_ms = 200;
    let mut f = Fixture::new(node, 128000).await;
    let response = f.task("检查").await;
    let (_, tx) = f.plan().await;
    let mut call = dispatch();
    call["arguments"]["limits"] = json!({"timeout_ms":50});
    answer(&tx, call).await;
    let (ctx, tx) = f.plan().await;
    assert_eq!(ctx["tool_result"]["stop_reason"], "timeout");
    answer(&tx, done(&ctx, "仅依据现有画面")).await;
    terminal(response, "completed").await;
    f.no_write();
}
