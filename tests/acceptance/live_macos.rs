//! E2E-08/13/16/17/18. Real macOS HID, ScreenCaptureKit and a foreground AppKit target.
//! Run on an unlocked, idle desktop. No external model is contacted.
use super::e2e_harness::{assert_terminal, image_count, message_texts};
use super::safety_e2e::{Fault, Session, deadline};
use super::{ChildKillGuard, spawn_listening_binary};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

static DESKTOP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Canvas {
    app: Child,
    output: BufReader<ChildStdout>,
}

impl Canvas {
    fn start() -> Self {
        Self::with_mode("actions")
    }

    fn with_mode(mode: &str) -> Self {
        let mut app = Command::new("/usr/bin/swift")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/acceptance/ActionCanvas.swift"
            ))
            .arg(mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(app.stdout.take().unwrap());
        let mut canvas = Self { app, output };
        let start = Instant::now();
        while canvas.read("state")["focused"] != true {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "test canvas did not take focus"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        std::thread::sleep(Duration::from_millis(200));
        canvas.state();
        canvas
    }

    fn input_target() -> Self {
        let mut canvas = Self::start();
        assert!(released(&canvas.read("arm")));
        canvas
    }

    fn read(&mut self, cmd: &str) -> Value {
        writeln!(self.app.stdin.as_mut().unwrap(), "{cmd}").unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("missing canvas feedback; check macOS permissions")
    }

    fn state(&mut self) -> Value {
        let s = self.read("state");
        assert_eq!(s["focused"], true, "lost focus; aborting desktop input");
        s
    }

    async fn wait(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let s = self.state();
            if predicate(&s) {
                break s;
            }
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "expected event did not arrive, state {s}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        drop(self.app.stdin.take());
        let _ = self.app.wait();
    }
}

struct Desktop {
    client: Client,
    url: String,
    _runtime: ChildKillGuard,
    _node: Option<ChildKillGuard>,
}

impl Desktop {
    async fn open(remote: bool, model: Value) -> Self {
        Self::with_env(remote, model, &[]).await
    }

    async fn with_env(remote: bool, model: Value, env: &[(&str, &str)]) -> Self {
        let (api, _runtime) = crate::e2e_harness::spawn_with_env(None, env);
        let node = remote.then(spawn_node);
        let client = Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .unwrap();
        let config = json!({
            "endpoint":{"kind":"local_desktop"},"remote_node_url":node.as_ref().map(|n| &n.0),"model":model
        });
        let response = client
            .post(format!("{api}/v1/sessions"))
            .json(&config)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .expect("native session requires Screen Recording");
        let session: Value = response.json().await.unwrap();
        assert_eq!(
            session["deploy_mode"],
            if remote { "remote" } else { "local" }
        );
        let url = format!(
            "{api}/v1/sessions/{}",
            session["session_id"].as_str().unwrap()
        );
        Self {
            client,
            url,
            _runtime,
            _node: node.map(|n| n.1),
        }
    }

    fn atoms(&self, atoms: &[Value]) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/atoms", self.url))
            .json(&json!({"atoms":atoms}))
    }

    async fn execute(&self, canvas: &mut Canvas, atoms: Vec<Value>) {
        canvas.state();
        let res: Value = self
            .atoms(&atoms)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let receipts = res["receipts"].as_array().unwrap();
        assert_eq!(receipts.len(), atoms.len());
        for (i, receipt) in receipts.iter().enumerate() {
            assert_eq!(receipt["index"], i);
            assert_eq!(receipt["op"], atoms[i]["op"]);
            assert_eq!(receipt["ok"], true);
        }
    }

    async fn close(&self) {
        self.client
            .delete(&self.url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
}

fn point(x: f64, y: f64) -> Value {
    json!({"op":"pointer_move","x":x,"y":y})
}
fn down() -> Value {
    json!({"op":"pointer_down","button":"left"})
}
fn up() -> Value {
    json!({"op":"pointer_up","button":"left"})
}
fn shift(pressed: bool) -> Value {
    json!({"op":if pressed{"key_down"}else{"key_up"},"key":"shift"})
}
fn sleep(ms: u32) -> Value {
    json!({"op":"sleep","ms":ms})
}
fn released(s: &Value) -> bool {
    s["shift"] == false && s["down"] == false
}

fn text_and_drag_atoms() -> Vec<Value> {
    let mut atoms = vec![
        point(0.5, 0.5),
        sleep(30),
        json!({"op":"wheel","dx":0,"dy":-120}),
    ];
    for line in ["alpha", "beta", "gamma", "你好"] {
        atoms.extend([
            json!({"op":"text_input","text":line}),
            json!({"op":"key_down","key":"enter"}),
            json!({"op":"key_up","key":"enter"}),
        ]);
    }
    atoms.push(shift(true));
    for i in 1..=3 {
        atoms.extend([point(i as f64 / 4., 0.25), down(), up()]);
    }
    atoms.extend([shift(false), point(0.2, 0.8), down()]);
    for i in 1..=20 {
        atoms.extend([point(0.2 + i as f64 * 0.03, 0.8), sleep(12)]);
    }
    atoms.push(up());
    atoms
}

async fn check_drag(c: &mut Canvas) {
    let s = c.wait(|s| s["strokes"] == 4 && released(s)).await;
    assert_eq!(s["text"], "alpha\nbeta\ngamma\n你好\n");
    assert_eq!(s["scrolled"], true);
    assert_eq!(s["selected"], 3);
    assert!((s["slider"].as_f64().unwrap() - 0.8).abs() <= 0.03);
}

fn circle_path(c: &mut Canvas) -> Vec<Value> {
    let size = c.read("reset");
    let w = size["width"].as_f64().unwrap();
    let h = size["height"].as_f64().unwrap();
    let r = w.min(h) * 0.18;
    let mut atoms = vec![point(0.5 + r / w, 0.5), down()];
    for i in 1..=48 {
        let a = std::f64::consts::TAU * i as f64 / 48.;
        atoms.extend([
            point(0.5 + r * a.cos() / w, 0.5 + r * a.sin() / h),
            sleep(16),
        ]);
    }
    atoms.push(up());
    atoms
}

async fn check_circle(c: &mut Canvas) {
    let s = c.wait(|s| s["strokes"] == 1 && released(s)).await;
    let w = s["width"].as_f64().unwrap();
    let h = s["height"].as_f64().unwrap();
    let r = w.min(h) * 0.18;
    let points: Vec<[f64; 2]> = serde_json::from_value(s["points"].clone()).unwrap();
    assert!(points.len() >= 16);
    let distance = |p: [f64; 2], q: [f64; 2]| (p[0] - q[0]).hypot(p[1] - q[1]);
    let span = |k: usize| {
        let axis = points.iter().map(|p| p[k]);
        axis.clone().fold(f64::MIN, f64::max) - axis.fold(f64::MAX, f64::min)
    };
    assert!((0.75..=1.35).contains(&(span(0) / span(1))));
    assert!(distance(points[0], *points.last().unwrap()) <= 0.15 * span(0));
    let radii: Vec<_> = points
        .iter()
        .map(|&p| distance(p, [w / 2., h / 2.]))
        .collect();
    let n = radii.len() as f64;
    let mean = radii.iter().sum::<f64>() / n;
    let cv = (radii.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt() / mean;
    assert!(cv <= 0.15 && (mean - r).abs() < 5.);
    eprintln!("E2E-18 samples={} radius_cv={cv:.4}", points.len());
}

async fn interrupt_drag(d: &Desktop, c: &mut Canvas) {
    c.state();
    let request = d.atoms(&[
        point(0.4, 0.6),
        shift(true),
        down(),
        point(0.5, 0.6),
        sleep(2000),
        up(),
        shift(false),
    ]);
    let batch = tokio::spawn(request.send());
    c.wait(|s| s["pressed"] == true && s["shift"] == true).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    let stop = d
        .client
        .post(format!("{}/stop", d.url))
        .send()
        .await
        .unwrap();
    c.wait(released).await;
    let elapsed = started.elapsed();
    eprintln!("E2E-17 observed release {elapsed:?}");
    assert_eq!(stop.status(), StatusCode::OK);
    assert!(elapsed < Duration::from_millis(50));
    assert_eq!(batch.await.unwrap().unwrap().status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn live_e2e_08_13_16_17_18_local_and_remote_native_input() {
    let _idle = DESKTOP.lock().await;
    for remote in [false, true] {
        let mut c = Canvas::input_target();
        let model = json!({"provider":"openai_compatible","model":"unused",
            "base_url":"http://127.0.0.1:11434/v1","coord_space":"normalized_1","image_max_long_edge":1280,"stream":true});
        let d = Desktop::open(remote, model).await;
        d.execute(&mut c, text_and_drag_atoms()).await;
        check_drag(&mut c).await;
        let path = circle_path(&mut c);
        d.execute(&mut c, path).await;
        check_circle(&mut c).await;
        interrupt_drag(&d, &mut c).await;
        d.close().await;
    }
}

#[cfg(feature = "user-e2e")]
mod real_user;
mod stream;
#[cfg(feature = "live-model")]
mod vision;

// Proxy only loopback traffic from the real runtime to the real node. Faults affect
// acknowledgments after the device has performed the request, including /stop.
fn native_router(url: String) -> axum::Router {
    let client = Client::builder().no_proxy().build().unwrap();
    axum::Router::new().fallback(move |req: axum::extract::Request| {
        let client = client.clone();
        let addr = format!("{}{}", url, req.uri().path());
        async move {
            let (parts, body) = req.into_parts();
            let data = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
            let response = client
                .request(parts.method, addr)
                .header("content-type", "application/json")
                .body(data)
                .send()
                .await
                .unwrap();
            axum::response::Response::builder()
                .status(response.status())
                .header("content-type", response.headers()["content-type"].clone())
                .body(axum::body::Body::from_stream(response.bytes_stream()))
                .unwrap()
        }
    })
}

#[tokio::test]
async fn live_e2e_15_19_21_faults_on_native_node() {
    let _idle = DESKTOP.lock().await;
    let mut c = Canvas::start();
    for delay in ["/scan", "/frames"] {
        let (url, _server) = spawn_node();
        let fault = Fault {
            delay,
            ..Default::default()
        };
        let mut session = Session::attach(native_router(url), fault.clone()).await;
        deadline(&mut session, &fault, 800).await;
    }
    let (url, _server) = spawn_node();
    let mut session = Session::attach(native_router(url), Fault::default()).await;
    let goal = "read data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB";
    let task = session.task(goal, 4000);
    let (body, reply) = session.turn().await;
    assert_eq!(image_count(&body), 1);
    assert!(!session.status().await.to_string().contains("iVBOR"));
    c.state();
    let text = &session.token;
    reply
        .send(format!(
            "{}\n{}",
            json!({"op":"text_input","text":text}),
            json!({"done":true,"summary":text})
        ))
        .unwrap();
    let stream = task.await.unwrap();
    assert!(!stream.contains(text));
    let events = assert_terminal(&stream, "task_completed");
    assert_eq!(events.last().unwrap()["summary"], "[REDACTED]");
    c.wait(|state| state["text"] == *text).await;
    session
        .client
        .delete(&session.url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn spawn_node() -> (String, ChildKillGuard) {
    spawn_listening_binary(
        "omni-cua-node-server",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua-node-server listening on ",
    )
}

#[tokio::test]
async fn live_e2e_13_21_22_steering_held_inputs_and_lost_stop_ack() {
    let _idle = DESKTOP.lock().await;
    let mut c = Canvas::input_target();
    for (mode, lose_ack) in [
        ("stop", false),
        ("steer_amend", false),
        ("preempt_reset", false),
        ("preempt_reset", true),
    ] {
        let (url, _server) = spawn_node();
        let fault = Fault {
            stop_error: lose_ack.then_some(StatusCode::SERVICE_UNAVAILABLE),
            ..Default::default()
        };
        let mut session = Session::attach(native_router(url), fault).await;
        let task = session.task("hold", 4000);
        let (first, reply) = session.turn().await;
        c.state();
        let batch = json!({"atoms":[point(0.45,0.5),shift(true),down(),point(0.5,0.5),sleep(2000),up(),shift(false)]});
        reply.send(batch.to_string()).unwrap();
        c.wait(|s| s["pressed"] == true && s["shift"] == true).await;
        assert_eq!(session.steer("enqueue", "stale").await, StatusCode::OK);
        let start = Instant::now();
        let result = if mode == "stop" {
            session
                .client
                .post(format!("{}/stop", session.url))
                .send()
                .await
                .unwrap()
                .status()
        } else {
            session.steer(mode, "pivot").await
        };
        c.wait(released).await;
        let latency = start.elapsed();
        eprintln!("{mode} lost_ack={lose_ack} observed release {latency:?}");
        assert!(latency < Duration::from_millis(50));
        assert_eq!(result, StatusCode::OK);
        let expected = if lose_ack {
            "task_failed"
        } else if mode == "stop" {
            "task_cancelled"
        } else {
            let (next, reply) = session.turn().await;
            assert!(first["messages"][0] == next["messages"][0]);
            let prompt = message_texts(&next).join("\n");
            assert!(prompt.contains("pivot"));
            assert_eq!(
                prompt.contains("action_interrupted:"),
                mode == "steer_amend"
            );
            assert_eq!(prompt.contains("goal: hold"), mode == "steer_amend");
            assert!(image_count(&next) >= 1);
            reply.send(json!({"done":true}).to_string()).unwrap();
            if mode == "steer_amend" {
                let (queued, reply) = session.turn().await;
                assert!(
                    message_texts(&queued)
                        .iter()
                        .any(|t| t.contains("goal: stale"))
                );
                reply.send(json!({"done":true}).to_string()).unwrap();
            }
            "task_completed"
        };
        let events = assert_terminal(&task.await.unwrap(), expected);
        if lose_ack {
            assert!(
                events.last().unwrap()["reason"]
                    .as_str()
                    .unwrap()
                    .contains("emergency_stop")
            );
        }
        assert_eq!(session.status().await["pending_queue_len"], 0);
        session
            .client
            .delete(&session.url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }
}

#[tokio::test]
async fn live_e2e_13_unsupported_down_does_not_poison_future_stops() {
    let _idle = DESKTOP.lock().await;
    for remote in [false, true] {
        let d = Desktop::open(remote, json!({"provider":"openai_compatible","model":"unused",
            "base_url":"http://127.0.0.1:11434/v1","coord_space":"normalized_1","image_max_long_edge":1280,"stream":true})).await;
        for op in [
            json!({"op":"pointer_down","button":"left","pointer_id":1}),
            json!({"op":"pointer_down","button":"touch"}),
            json!({"op":"key_down","key":"back"}),
            json!({"op":"key_down","key":{"char":"文"}}),
        ] {
            let res = d.atoms(&[op]).send().await.unwrap();
            assert!(
                res.text()
                    .await
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("unsupported")
            );
            let stop = d
                .client
                .post(format!("{}/stop", d.url))
                .send()
                .await
                .unwrap();
            assert_eq!(stop.status(), StatusCode::OK);
        }
        d.close().await;
    }
}

#[tokio::test]
async fn live_e2e_22_non_interrupting_subgoal_and_queue_type_in_order() {
    let _idle = DESKTOP.lock().await;
    let mut c = Canvas::input_target();
    let (url, _server) = spawn_node();
    let mut session = Session::attach(native_router(url), Fault::default()).await;
    let task = session.task("drag then type A", 4500);
    let (_, reply) = session.turn().await;
    c.state();
    let batch = json!({"atoms":[point(0.3,0.5),shift(true),down(),sleep(600),point(0.6,0.5),up(),shift(false),{"op":"text_input","text":"A"}]});
    reply
        .send(format!(
            "{batch}\n{}",
            json!({"done":true,"summary":"A done"})
        ))
        .unwrap();
    c.wait(|s| s["pressed"] == true && s["shift"] == true).await;
    assert_eq!(session.steer("add_subgoal", "type S").await, StatusCode::OK);
    assert_eq!(session.steer("enqueue", "type B").await, StatusCode::OK);
    assert_eq!(session.status().await["pending_queue_len"], 1);
    let held = c.state();
    assert!(held["pressed"] == true && held["shift"] == true);
    for (goal, symbol, previous) in [
        ("user_subgoal: type S", "S", "A"),
        ("goal: type B", "B", "AS"),
    ] {
        let (body, reply) = session.turn().await;
        assert!(message_texts(&body).iter().any(|t| t.contains(goal)));
        c.wait(|s| released(s) && s["text"] == previous).await;
        reply
            .send(format!(
                "{}\n{}",
                json!({"op":"text_input","text":symbol}),
                json!({"done":true})
            ))
            .unwrap();
    }
    let events = assert_terminal(&task.await.unwrap(), "task_completed");
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "action_executed")
            .count(),
        3
    );
    c.wait(|s| released(s) && s["text"] == "ASB").await;
    let status = session.status().await;
    assert_eq!(status["completed_tasks"], 2);
    assert_eq!(status["pending_queue_len"], 0);
}

/// E2E-18 pacing diagnostic. Zero is a negative control, measured without assuming event coalescing.
#[tokio::test]
async fn live_e2e_18_path_pacing() {
    let _idle = DESKTOP.lock().await;
    let mut canvas = Canvas::input_target();
    let model = json!({"provider":"openai_compatible","model":"unused","base_url":"http://127.0.0.1:1/v1","coord_space":"normalized_1","image_max_long_edge":1280,"stream":true});
    let desktop = Desktop::open(false, model).await;
    for delay in [0, 8, 10, 12, 16] {
        let size = canvas.read("reset");
        let viewport = json!([
            size["width"].as_f64().unwrap() as u32,
            size["height"].as_f64().unwrap() as u32
        ]);
        let out = Command::new(crate::require_binary("omni-cua"))
            .args([
                "--emit",
                "pointer",
                "path",
                "--viewport",
                &viewport.to_string(),
                "--circle",
                r#"{"center":[0.5,0.5],"radius":0.18,"segments":48}"#,
                "--duration-ms",
                &(delay * 48).to_string(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let batch: Value = serde_json::from_slice(&out.stdout).unwrap();
        let atoms = batch["atoms"].as_array().unwrap().clone();
        assert_eq!(
            atoms.iter().filter(|a| a["op"] == "pointer_move").count(),
            49
        );
        let start = Instant::now();
        desktop.execute(&mut canvas, atoms).await;
        let s = canvas.wait(|s| s["strokes"] == 1 && released(s)).await;
        let samples = s["points"].as_array().unwrap().len();
        eprintln!(
            "PATH interval_ms={delay} elapsed_ms={} samples={samples}",
            start.elapsed().as_millis()
        );
        if delay > 0 {
            check_circle(&mut canvas).await;
        }
    }
    interrupt_drag(&desktop, &mut canvas).await;
    desktop.close().await;
}
