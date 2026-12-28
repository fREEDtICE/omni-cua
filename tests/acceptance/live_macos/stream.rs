//! Drive real user tasks from an external streaming model fixture. Hold the final
//! model chunks until both the public SSE receipt and the actual UI change arrive.
use super::*;
use crate::e2e_harness::{openai_sse_events, spawn_http_router};
use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    response::{Sse, sse::Event},
    routing::post,
};
use std::convert::Infallible;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::UnboundedReceiverStream;

type Sender = mpsc::UnboundedSender<Result<Event, Infallible>>;
struct Model {
    turns: mpsc::UnboundedReceiver<Sender>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Model {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Model {
    async fn open(remote: bool) -> (Self, Desktop) {
        let (tx, turns) = mpsc::unbounded_channel();
        let router = Router::new()
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let tx = tx.clone();
                    async move {
                        assert!(image_count(&body) >= 1);
                        let (out, stream) = mpsc::unbounded_channel();
                        tx.send(out).unwrap();
                        Sse::new(UnboundedReceiverStream::new(stream))
                    }
                }),
            )
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024));
        let (url, server) = spawn_http_router(router).await;
        let d = Desktop::open(remote, json!({"provider":"openai_compatible","model":"script",
            "base_url":format!("{url}/v1"),"coord_space":"normalized_1","image_max_long_edge":640,"stream":true})).await;
        (Self { turns, server }, d)
    }

    async fn start(&mut self, d: &Desktop, goal: &str) -> Task {
        let response = d.client.post(format!("{}/tasks",d.url)).json(&json!({
            "goal":goal,"context_mode":"fresh","timeout_ms":7000,
            "stream_config":{"target_fps":30,"diff_threshold":0.0,"keyframe_ratio_threshold":0.35,"max_long_edge":640}
        })).send().await.unwrap().error_for_status().unwrap();
        let model = timeout(Duration::from_secs(5), self.turns.recv())
            .await
            .unwrap()
            .unwrap();
        Task {
            response,
            model,
            data: Vec::new(),
            batches: vec![],
        }
    }
}

struct Task {
    response: reqwest::Response,
    model: Sender,
    data: Vec<u8>,
    batches: Vec<Vec<Value>>,
}

impl Task {
    async fn execute(&mut self, c: &mut Canvas, atoms: Vec<Value>) {
        c.state();
        let line = format!("{}\n", json!({"atoms":atoms}));
        self.model
            .send(Ok(openai_sse_events(&line, 100).remove(0)))
            .unwrap();
        self.batches.push(atoms);
        timeout(Duration::from_secs(3), async {
            loop {
                let chunk = self
                    .response
                    .chunk()
                    .await
                    .unwrap()
                    .expect("early EOF before action_executed");
                self.data.extend_from_slice(&chunk);
                let count = self
                    .data
                    .split(|b| *b == b'\n')
                    .filter(|line| line.starts_with(b"data:"))
                    .filter_map(|line| serde_json::from_slice::<Value>(&line[5..]).ok())
                    .filter(|v| v["event"] == "action_executed")
                    .count();
                if count == self.batches.len() {
                    break;
                }
            }
        })
        .await
        .expect("no live action receipt before end of model turn");
    }

    async fn finish_after_input(mut self, model: &mut Model) {
        // The UI and live SSE receipt were checked while this stream was open.
        // Complete only on the follow-up request carrying post-action feedback.
        for event in openai_sse_events("", 100) {
            self.model.send(Ok(event)).unwrap();
        }
        drop(self.model);
        self.model = timeout(Duration::from_secs(4), model.turns.recv())
            .await
            .expect("missing post-action turn")
            .unwrap();
        self.finish("task_completed").await;
    }

    async fn finish(mut self, expected: &str) {
        if expected == "task_completed" {
            for event in openai_sse_events("{\"done\":true}", 100) {
                self.model.send(Ok(event)).unwrap();
            }
        }
        drop(self.model);
        self.data
            .extend_from_slice(&self.response.bytes().await.unwrap());
        let events = assert_terminal(std::str::from_utf8(&self.data).unwrap(), expected);
        let actions: Vec<_> = events
            .iter()
            .filter(|v| {
                matches!(
                    v["event"].as_str(),
                    Some("action_planned" | "action_executed")
                )
            })
            .collect();
        assert_eq!(actions.len(), self.batches.len() * 2);
        for (i, atoms) in self.batches.iter().enumerate() {
            let (planned, executed) = (actions[i * 2], actions[i * 2 + 1]);
            assert_eq!(planned["event"], "action_planned");
            assert_eq!(executed["event"], "action_executed");
            assert_eq!(planned["step"], i + 1);
            assert_eq!(executed["step"], i + 1);
            let receipts = executed["receipts"].as_array().unwrap();
            assert_eq!(receipts.len(), atoms.len());
            for (j, atom) in atoms.iter().enumerate() {
                assert_eq!(planned["atoms"][j]["op"], atom["op"]);
                assert_eq!(receipts[j]["op"], atom["op"]);
                assert_eq!(receipts[j]["ok"], true);
            }
        }
    }
}

#[tokio::test]
async fn live_e2e_08_16_18_stream_before_done_and_draw_in_both_modes() {
    let _idle = DESKTOP.lock().await;
    for remote in [false, true] {
        let mut c = Canvas::input_target();
        let (mut model, d) = Model::open(remote).await;
        let mut task = model
            .start(&d, "依次输入 alpha、beta、gamma，每行后按回车")
            .await;
        let mut typed = String::new();
        for line in ["alpha", "beta", "gamma"] {
            task.execute(
                &mut c,
                vec![
                    json!({"op":"text_input","text":line}),
                    json!({"op":"key_down","key":"enter"}),
                    json!({"op":"key_up","key":"enter"}),
                ],
            )
            .await;
            typed.push_str(line);
            typed.push('\n');
            c.wait(|s| s["text"] == typed).await;
        }
        task.finish_after_input(&mut model).await;
        assert_eq!(c.read("reset")["text"], "");
        let mut task = model
            .start(&d, "滚动并输入四行中英文，选中三项并拖动滑块至 80%")
            .await;
        task.execute(&mut c, text_and_drag_atoms()).await;
        check_drag(&mut c).await;
        task.finish_after_input(&mut model).await;
        let path = circle_path(&mut c);
        let mut task = model
            .start(&d, "在当前画布上，用鼠标一笔连续画出一个闭合的圆")
            .await;
        task.execute(&mut c, path).await;
        check_circle(&mut c).await;
        task.finish_after_input(&mut model).await;
        d.close().await;
    }
}

#[tokio::test]
async fn live_e2e_13_stop_at_second_streamed_receipt() {
    let _idle = DESKTOP.lock().await;
    let mut c = Canvas::input_target();
    let (mut model, d) = Model::open(true).await;
    let mut task = model.start(&d, "按住 Shift 和鼠标左键，持续拖动").await;
    task.execute(&mut c, vec![point(0.35, 0.5), shift(true), down()])
        .await;
    c.wait(|s| s["pressed"] == true && s["shift"] == true).await;
    task.execute(&mut c, vec![point(0.4, 0.5), point(0.5, 0.5)])
        .await;
    let start = Instant::now();
    let result = d
        .client
        .post(format!("{}/stop", d.url))
        .send()
        .await
        .unwrap();
    c.wait(released).await;
    let elapsed = start.elapsed();
    eprintln!("E2E-13 second receipt to release {elapsed:?}");
    assert!(elapsed < Duration::from_millis(50));
    assert_eq!(result.status(), StatusCode::OK);
    task.finish("task_cancelled").await;
    d.close().await;
}

#[tokio::test]
async fn live_e2e_15_native_disconnect_during_task_and_recovery() {
    let _idle = DESKTOP.lock().await;
    let mut c = Canvas::start();
    let (mut model, mut d) = Model::open(true).await;
    let mut task = model.start(&d, "先读取屏幕，再扫描设备").await;
    task.execute(&mut c, vec![json!({"op":"scan_device"})])
        .await;
    let start = Instant::now();
    drop(d._node.take().unwrap());
    let line = format!("{}\n", json!({"op":"scan_device"}));
    task.model
        .send(Ok(openai_sse_events(&line, 100).remove(0)))
        .unwrap();
    let rest = timeout(Duration::from_secs(2), task.response.bytes())
        .await
        .unwrap()
        .unwrap();
    assert!(start.elapsed() <= Duration::from_secs(2));
    task.data.extend_from_slice(&rest);
    let events = assert_terminal(std::str::from_utf8(&task.data).unwrap(), "task_failed");
    assert_eq!(events.last().unwrap()["error_code"], "DEVICE_DISCONNECTED");
    let (mut model, d) = Model::open(true).await;
    let mut task = model.start(&d, "重新连接并扫描设备").await;
    task.execute(&mut c, vec![json!({"op":"scan_device"})])
        .await;
    task.finish("task_completed").await;
    d.close().await;
}
