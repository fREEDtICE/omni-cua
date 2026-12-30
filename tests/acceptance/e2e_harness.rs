//! Shared external black-box HTTP/SSE/binary fixtures for `tests/acceptance/` E2E suites.
//!
//! Strictly zero internal `omni_cua_*` crate imports: interacts only with real compiled binaries
//! and public HTTP/SSE wire contracts.

use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::{ChildKillGuard, require_binary};

#[derive(Clone)]
pub(crate) struct MockRemoteDevice {
    frame_tx: Arc<watch::Sender<u64>>,
    next_seq: Arc<AtomicU64>,
    pub(crate) stop_calls: Arc<AtomicUsize>,
    block_atoms: Arc<AtomicBool>,
    pub(crate) atom_started: Arc<Notify>,
    pub(crate) atom_release: Arc<Notify>,
    pub(crate) end_stream: Arc<Notify>,
    pub(crate) received: Arc<Mutex<Vec<Value>>>,
    pub(crate) scans: Arc<Mutex<Vec<Value>>>,
    pub(crate) find_apps: fn(&str) -> Vec<Value>,
    pub(crate) executed_ops: Arc<Mutex<Vec<String>>>,
    pub(crate) png_frame: Option<fn(u64) -> Option<String>>,
    pub(crate) missing_app: Option<&'static str>,
    pub(crate) post_grant_scan_delay_ms: u64,
    pub(crate) frame_ratio: fn(u64) -> f32,
    pub(crate) frame_size: fn(u64) -> (u32, u32),
    pub(crate) is_keyframe: fn(u64) -> bool,
    pub(crate) clipboard_read: Option<&'static str>,
    pub(crate) pause_readback: bool,
    pub(crate) foreground: Option<(&'static str, &'static str)>,
}

impl MockRemoteDevice {
    pub(crate) fn new() -> Self {
        Self::with_block_atoms(false)
    }

    pub(crate) fn with_block_atoms(block_atoms: bool) -> Self {
        let (tx, _rx) = watch::channel(1_u64);
        Self {
            frame_tx: Arc::new(tx),
            next_seq: Arc::new(AtomicU64::new(1)),
            stop_calls: Arc::new(AtomicUsize::new(0)),
            block_atoms: Arc::new(AtomicBool::new(block_atoms)),
            atom_started: Arc::new(Notify::new()),
            atom_release: Arc::new(Notify::new()),
            end_stream: Arc::new(Notify::new()),
            received: Arc::default(),
            scans: Arc::default(),
            find_apps: |_| Vec::new(),
            executed_ops: Arc::new(Mutex::new(Vec::new())),
            png_frame: None,
            missing_app: None,
            post_grant_scan_delay_ms: 0,
            frame_ratio: |_| 0.5,
            frame_size: |_| (640, 400),
            is_keyframe: |n| n == 1,
            clipboard_read: None,
            pause_readback: false,
            foreground: None,
        }
    }

    pub(crate) fn publish_next_frame(&self) -> u64 {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.frame_tx.send(seq);
        seq
    }
}

pub(crate) fn build_external_device_router(dev: MockRemoteDevice) -> Router {
    let dev_stop = dev.clone();
    let scans = dev.scans.clone();
    let foreground = dev.foreground;
    let delay = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let post_grant = delay.clone();
    let ms = dev.post_grant_scan_delay_ms;
    let find_apps = dev.find_apps;
    let dev_atoms = dev.clone();
    let dev_frames = dev.clone();
    Router::new()
        .route(
            "/node/v1/sessions",
            post(|| async {
                (
                    StatusCode::CREATED,
                    [("omni-managed-input","2"),("omni-device-key","0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")],
                    Json(json!({ "node_session_id": "node_bb_0001" })),
                )
            }),
        )
        .route(
            "/node/v1/sessions/{id}",
            delete(|Path(id): Path<String>| async move {
                Json(json!({ "deleted": true, "node_session_id": id }))
            }),
        )
        .route(
            "/node/v1/sessions/{id}/scan",
            post(move |Json(body): Json<Value>| {
                let apps = body["app_query"].as_str().map(find_apps).unwrap_or_default();
                scans.lock().unwrap().push(body);
                let pause=delay.swap(0,Ordering::SeqCst);
                async move {
                if pause>0{tokio::time::sleep(std::time::Duration::from_millis(pause)).await;}
                Json(json!({
                    "profile": {
                        "os": "macos",
                        "display": {
                            "id": "display_0",
                            "is_primary": true,
                            "origin": [0, 0],
                            "logical_size": [640, 400],
                            "physical_size": [640, 400],
                            "scale_factor": 1.0,
                            "rotation": 0
                        },
                        "installed_apps": apps,
                        "foreground": foreground.map(|(app_id,title)|json!({"app_id":app_id,"title":title}))
                    }
                }))
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/displays",
            get(|| async {
                Json(json!({
                    "displays": [{
                        "id": "display_0",
                        "is_primary": true,
                        "origin": [0, 0],
                        "logical_size": [640, 400],
                        "physical_size": [640, 400],
                        "scale_factor": 1.0,
                        "rotation": 0
                    }]
                }))
            }),
        )
        .route("/node/v1/sessions/{id}/grant", post(move |headers:axum::http::HeaderMap| {
            post_grant.store(ms,Ordering::SeqCst);
            async move {
            assert_eq!(headers["omni-goal"].len(),32);
            assert_eq!(headers["omni-generation"].len(),32);
            StatusCode::NO_CONTENT
        }}))
        .route("/node/v1/sessions/{id}/release", post(|headers:axum::http::HeaderMap| async move {
            assert_eq!(headers["omni-goal"].len(),32);
            StatusCode::NO_CONTENT
        }))
        .route(
            "/node/v1/sessions/{id}/stop",
            post(move || {
                let dev = dev_stop.clone();
                async move {
                    dev.stop_calls.fetch_add(1, Ordering::SeqCst);
                    Json(json!({ "stopped": true }))
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/atoms",
            post(move |headers:axum::http::HeaderMap,Json(body): Json<Value>| {
                if headers.contains_key("omni-generation") || headers.contains_key("omni-operation"){
                    assert_eq!(headers["omni-generation"].len(),32);
                    assert_eq!(headers["omni-operation"].len(),32);
                }
                let dev = dev_atoms.clone();
                async move {
                    let atoms = body["atoms"].as_array().cloned().unwrap_or_default();
                    dev.received.lock().unwrap().extend_from_slice(&atoms);
                    if dev.block_atoms.swap(false, Ordering::SeqCst)
                        || (dev.pause_readback && atoms.iter().any(|op| op["op"]=="clipboard_get")) {
                        dev.atom_started.notify_one();
                        dev.atom_release.notified().await;
                    }
                    if let Some(missing) = dev.missing_app
                        && matches!(atoms.as_slice(),[a] if a["op"]=="os_open" && a["target"]["value"]==missing) {
                        return (StatusCode::NOT_FOUND, Json(json!({"kind":"driver","error_code":"APP_NOT_FOUND","message":"not installed"})));
                    }
                    let mut receipts = Vec::with_capacity(atoms.len());
                    let mut ops = dev.executed_ops.lock().unwrap();
                    for (idx, atom) in atoms.iter().enumerate() {
                        let op = atom["op"].as_str().unwrap_or("unknown").to_string();
                        ops.push(op.clone());
                        let mut receipt = json!({
                            "index": idx,
                            "op": op,
                            "ok": true,
                            "elapsed_ms": 1
                        });
                        if op == "clipboard_get" {
                            receipt["clipboard_text"] = json!(dev.clipboard_read);
                        }
                        receipts.push(receipt);
                    }
                    (StatusCode::OK, Json(json!({ "receipts": receipts })))
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/frames",
            post(move || {
                let dev = dev_frames.clone();
                async move {
                    let mut rx = dev.frame_tx.subscribe();
                    let (tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(8);
                    tokio::spawn(async move {
                        let mut last_sent = 0_u64;
                        loop {
                            let seq = *rx.borrow_and_update();
                            if seq > last_sent {
                                last_sent = seq;
                                let (width,height)=(dev.frame_size)(seq);
                                let mut env = json!({
                                    "packet": {
                                        "frame_seq": seq,
                                        "ts_ms": seq * 100,
                                        "is_keyframe": (dev.is_keyframe)(seq),
                                        "width": width,
                                        "height": height,
                                        "changed_ratio": (dev.frame_ratio)(seq),
                                        "dirty_rects": [{ "x": 0.0, "y": 0.0, "width": 1.0, "height": 1.0 }]
                                    },
                                    "image_mime": "image/jpeg",
                                    "image_base64": "/9j/2w=="
                                });
                                if let Some(png) = dev.png_frame {
                                    env["image_mime"] = json!("image/png");
                                    env["image_base64"] = json!(png(seq));
                                }
                                if env["packet"]["changed_ratio"] == 0.0 {
                                    env["packet"]["dirty_rects"] = json!([]);
                                }
                                if tx
                                    .send(Ok(Event::default().event("frame").data(env.to_string())))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            tokio::select! {
                                _ = dev.end_stream.notified() => break,
                                changed = rx.changed() => if changed.is_err() { break; },
                            }
                        }
                    });
                    Sse::new(ReceiverStream::new(sse_rx)).keep_alive(KeepAlive::default())
                }
            }),
        )
}

pub(crate) async fn spawn_http_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

pub(crate) fn spawn_omni_cua_serve(
    perf_trace: Option<&std::path::Path>,
) -> (String, ChildKillGuard) {
    spawn_with_env(perf_trace, &[])
}

pub(crate) fn spawn_with_env(
    perf_trace: Option<&std::path::Path>,
    env: &[(&str, &str)],
) -> (String, ChildKillGuard) {
    let bin = require_binary("omni-cua");
    let mut cmd = Command::new(&bin);
    cmd.envs(env.iter().copied())
        .args(["serve", "--bind", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = perf_trace {
        cmd.env("OMNI_CUA_TRACE_FILE", path);
    }
    let mut child = cmd.spawn().expect("spawn omni-cua serve");
    let stdout = child.stdout.take().expect("capture stdout");
    let guard = ChildKillGuard(child);
    let mut banner = String::new();
    BufReader::new(stdout)
        .read_line(&mut banner)
        .expect("read omni-cua banner");
    let url = banner
        .trim()
        .strip_prefix("omni-cua listening on ")
        .unwrap_or_else(|| panic!("unexpected omni-cua banner: {banner}"))
        .to_string();
    (url, guard)
}

pub(crate) fn openai_sse_events(content: &str, prompt_tokens: u64) -> Vec<Event> {
    vec![
        Event::default()
            .data(json!({ "choices": [{ "delta": { "content": content } }] }).to_string()),
        Event::default().data(
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "prompt_cache_hit_tokens": prompt_tokens / 2,
                    "completion_tokens": 20
                }
            })
            .to_string(),
        ),
        Event::default().data("[DONE]"),
    ]
}

pub(crate) fn message_texts(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .map(|msgs| {
            msgs.iter()
                .filter_map(|m| match &m["content"] {
                    Value::String(s) => Some(s.clone()),
                    Value::Array(parts) => parts
                        .iter()
                        .find_map(|p| p["text"].as_str().map(str::to_string)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn image_count(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .map(|msgs| {
            msgs.iter()
                .filter(|m| {
                    m["content"].as_array().is_some_and(|parts| {
                        parts
                            .iter()
                            .any(|p| p["type"].as_str() == Some("image_url"))
                    })
                })
                .count()
        })
        .unwrap_or(0)
}

pub(crate) fn assert_terminal(stream: &str, expected: &str) -> Vec<Value> {
    let events: Vec<Value> = stream
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let names: Vec<_> = stream
        .lines()
        .filter_map(|line| line.strip_prefix("event:"))
        .map(str::trim)
        .collect();
    assert_eq!(names.len(), events.len());
    for (name, event) in names.iter().zip(&events) {
        assert_eq!(event["event"], *name);
    }
    assert_eq!(
        names
            .iter()
            .filter(|name| name.starts_with("task_"))
            .count(),
        1
    );
    assert_eq!(names.last().copied(), Some(expected));
    events
}

pub(crate) fn grayscale(pixels: &[u8]) -> Option<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 640, 400);
    encoder.set_color(png::ColorType::Grayscale);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(pixels)
        .unwrap();
    Some(STANDARD.encode(png))
}
