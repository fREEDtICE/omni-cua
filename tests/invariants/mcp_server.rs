use async_trait::async_trait;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use omni_cua_action::{ActionDriver, ActionExecError};
use omni_cua_capture::BgraFrameProcessor;
use omni_cua_harness_tests::{
    DropFlag, FixedDeviceFactory, GuardedLocalFactory, StaticScanner, make_bgra_frame, spawn_router,
};
use omni_cua_node_server::build_node_router;
use omni_cua_protocol::{AtomOp, KeyCode, PointerButton, StreamConfig};
use omni_cua_runtime::{DeviceNode, LocalDeviceNode, serve_mcp_io};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::Notify;

async fn send_rpc(writer: &mut DuplexStream, msg: &Value) {
    let mut line = serde_json::to_string(msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn recv_rpc(reader: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out reading MCP JSON-RPC response")
        .unwrap();
    assert!(n > 0, "unexpected EOF reading MCP JSON-RPC response");
    serde_json::from_str(line.trim()).unwrap()
}

#[derive(Clone)]
struct McpMockModelState {
    turn: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Value>>>,
}

async fn mcp_mock_completions(
    State(state): State<McpMockModelState>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.requests.lock().unwrap().push(body);
    let idx = state.turn.fetch_add(1, Ordering::SeqCst);
    let content = if idx == 0 {
        r#"{"op":"pointer_move","x":500,"y":500,"pointer_id":0}"#
    } else {
        r#"{"done":true,"summary":"mcp task ok"}"#
    };
    let chunk = json!({ "choices": [{ "delta": { "content": format!("{content}\n") } }] });
    let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
}

#[derive(Debug, Default)]
struct TrackingDriver {
    log: Mutex<Vec<AtomOp>>,
    on_exec: Arc<Notify>,
    on_pointer_down: Arc<Notify>,
}

#[async_trait]
impl ActionDriver for TrackingDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        self.log.lock().unwrap().push(op.clone());
        self.on_exec.notify_one();
        if matches!(op, AtomOp::PointerDown { .. }) {
            self.on_pointer_down.notify_one();
        }
        Ok(None)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_stdio_full_task_mode_and_atom_mode_with_multimodal_frames() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::clone(&driver));
    let guard_dropped = Arc::new(AtomicBool::new(false));
    node.attach_capture_guard(Box::new(DropFlag(Arc::clone(&guard_dropped))));
    let node = Arc::new(node);
    let slot = Arc::new(slot);

    let mut proc = BgraFrameProcessor::new(StreamConfig::default());
    let (b1, s1) = make_bgra_frame(320, 200, 0, [20, 40, 60]);
    let cap1 = proc.process_bgra(&b1, 320, 200, s1, 10).unwrap().unwrap();
    let (b2, s2) = make_bgra_frame(320, 200, 0, [200, 220, 240]);
    let cap2 = proc.process_bgra(&b2, 320, 200, s2, 120).unwrap().unwrap();
    assert!(slot.publish_captured(cap1));

    let model_state = McpMockModelState {
        turn: Arc::new(AtomicUsize::new(0)),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let (model_url, model_srv) = spawn_router(
        Router::new()
            .route("/v1/chat/completions", post(mcp_mock_completions))
            .with_state(model_state.clone()),
    )
    .await
    .unwrap();

    // Host the device on a real `omni-cua-node-server` TCP port so MCP drives a remote session!
    let (node_url, node_srv) = spawn_router(build_node_router(Arc::new(FixedDeviceFactory {
        device: Arc::clone(&node) as Arc<dyn DeviceNode>,
    })))
    .await
    .unwrap();

    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let mut client_reader = BufReader::new(client_rx);
    let mcp_handle = tokio::spawn(serve_mcp_io(
        Arc::new(GuardedLocalFactory::default()),
        server_rx,
        server_tx,
    ));

    // 1. Handshake + notifications/initialized + tools/list
    send_rpc(
        &mut client_tx,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    let init = recv_rpc(&mut client_reader).await;
    assert_eq!(init["result"]["serverInfo"]["name"], "omni-cua");

    send_rpc(
        &mut client_tx,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    send_rpc(
        &mut client_tx,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    let list = recv_rpc(&mut client_reader).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);

    // 2. create_session targeting remote omni-cua-node-server
    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "create_session",
                "arguments": {
                    "remote_node_url": node_url,
                    "model": {
                        "provider": "openai_compatible",
                        "model": "mock-vlm",
                        "base_url": format!("{model_url}/v1"),
                        "coord_space": "normalized_1000",
                        "image_max_long_edge": 1280,
                        "stream": true
                    }
                }
            }
        }),
    )
    .await;
    let created = recv_rpc(&mut client_reader).await;
    assert_eq!(created["result"]["isError"], false);
    assert_eq!(
        created["result"]["structuredContent"]["deploy_mode"],
        "remote"
    );
    let sid = created["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 3. scan_device + execute_atoms (invalid coordinate rejected cleanly)
    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "scan_device", "arguments": { "session_id": sid } }
        }),
    )
    .await;
    let scan = recv_rpc(&mut client_reader).await;
    assert_eq!(scan["result"]["isError"], false);
    assert_eq!(
        scan["result"]["structuredContent"]["profile"]["os"],
        "macos"
    );

    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "execute_atoms",
                "arguments": {
                    "session_id": sid,
                    "atoms": [{ "op": "pointer_move", "x": 1.5, "y": 0.5, "pointer_id": 0 }]
                }
            }
        }),
    )
    .await;
    let bad_coord = recv_rpc(&mut client_reader).await;
    assert_eq!(bad_coord["result"]["isError"], true);
    assert_eq!(
        bad_coord["result"]["structuredContent"]["error_code"],
        "INVALID_COORDINATE"
    );

    // 4. run_task with real multimodal PNG frames across MCP -> RemoteDeviceNode -> node-server
    let notify = Arc::clone(&driver.on_exec);
    let slot_bg = Arc::clone(&slot);
    let feeder = tokio::spawn(async move {
        notify.notified().await;
        let _ = slot_bg.publish_captured(cap2);
    });

    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "run_task",
                "arguments": { "session_id": sid, "goal": "move pointer via MCP", "max_steps": 4, "timeout_ms": 5000 }
            }
        }),
    )
    .await;
    let task_resp = recv_rpc(&mut client_reader).await;
    feeder.await.unwrap();
    assert_eq!(task_resp["result"]["isError"], false);
    assert_eq!(
        task_resp["result"]["structuredContent"]["terminal_event"]["event"],
        "task_completed"
    );
    assert_eq!(model_state.requests.lock().unwrap().len(), 2);

    // 5. delete_session drops remote capture guard before returning
    assert!(!guard_dropped.load(Ordering::SeqCst));
    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "delete_session", "arguments": { "session_id": sid } }
        }),
    )
    .await;
    let del = recv_rpc(&mut client_reader).await;
    assert_eq!(del["result"]["isError"], false);
    assert!(guard_dropped.load(Ordering::SeqCst));

    drop(client_tx);
    mcp_handle.await.unwrap().unwrap();
    node_srv.abort();
    model_srv.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_concurrent_stop_session_interrupts_in_flight_atoms_without_head_of_line_blocking() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::clone(&driver));
    let node = Arc::new(node);

    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let mut client_reader = BufReader::new(client_rx);
    let mcp_handle = tokio::spawn(serve_mcp_io(
        Arc::new(FixedDeviceFactory {
            device: Arc::clone(&node) as Arc<dyn DeviceNode>,
        }),
        server_rx,
        server_tx,
    ));

    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_session",
                "arguments": {
                    "endpoint": { "kind": "local_desktop" },
                    "model": {
                        "provider": "openai_compatible",
                        "model": "mock-vlm",
                        "base_url": "http://127.0.0.1:9999/v1",
                        "coord_space": "normalized_1000",
                        "image_max_long_edge": 1280,
                        "stream": true
                    }
                }
            }
        }),
    )
    .await;
    let created = recv_rpc(&mut client_reader).await;
    let sid = created["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Dispatch a 60s held-key + held-pointer batch without awaiting its response first.
    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "execute_atoms",
                "arguments": {
                    "session_id": sid,
                    "atoms": [
                        { "op": "key_down", "key": "shift" },
                        { "op": "pointer_down", "button": "left", "pointer_id": 0 },
                        { "op": "sleep", "ms": 60000 },
                        { "op": "pointer_up", "button": "left", "pointer_id": 0 },
                        { "op": "key_up", "key": "shift" }
                    ]
                }
            }
        }),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(3), driver.on_pointer_down.notified())
        .await
        .unwrap();

    // Send `stop_session` concurrently on the SAME stdio stream while `execute_atoms` is in flight.
    let stop_started = Instant::now();
    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "stop_session", "arguments": { "session_id": sid } }
        }),
    )
    .await;

    let r1 = recv_rpc(&mut client_reader).await;
    let r2 = recv_rpc(&mut client_reader).await;
    let elapsed = stop_started.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "MCP stop_session must interrupt in-flight atoms without HOL blocking, elapsed={elapsed:?}"
    );

    let (atoms_res, stop_res) = if r1["id"] == 2 { (r1, r2) } else { (r2, r1) };
    assert_eq!(stop_res["result"]["isError"], false);
    assert_eq!(stop_res["result"]["structuredContent"]["stopped"], true);
    assert_eq!(atoms_res["result"]["isError"], true);
    assert_eq!(
        atoms_res["result"]["structuredContent"]["error_code"],
        "CANCELLED"
    );

    assert!(node.is_action_state_clean().await);
    let log = driver.log.lock().unwrap().clone();
    assert!(log.contains(&AtomOp::PointerUp {
        button: PointerButton::Left,
        pointer_id: 0
    }));
    assert!(log.contains(&AtomOp::KeyUp {
        key: KeyCode::Shift
    }));

    drop(client_tx);
    mcp_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn mcp_stdin_eof_shuts_down_active_sessions_and_releases_capture_guards() {
    let dropped = Arc::new(AtomicBool::new(false));
    let (mut client_tx, server_rx) = tokio::io::duplex(16 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(16 * 1024);
    let mut client_reader = BufReader::new(client_rx);
    let mcp_handle = tokio::spawn(serve_mcp_io(
        Arc::new(GuardedLocalFactory {
            dropped: Some(Arc::clone(&dropped)),
        }),
        server_rx,
        server_tx,
    ));

    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_session",
                "arguments": {
                    "endpoint": { "kind": "local_desktop" },
                    "model": {
                        "provider": "openai_compatible",
                        "model": "mock-vlm",
                        "base_url": "http://127.0.0.1:9999/v1",
                        "coord_space": "normalized_1000",
                        "image_max_long_edge": 1280,
                        "stream": true
                    }
                }
            }
        }),
    )
    .await;
    let created = recv_rpc(&mut client_reader).await;
    assert_eq!(created["result"]["isError"], false);
    assert!(!dropped.load(Ordering::SeqCst));

    // Close stdin EOF without calling `delete_session`.
    drop(client_tx);
    mcp_handle.await.unwrap().unwrap();
    assert!(
        dropped.load(Ordering::SeqCst),
        "MCP server stdin EOF must shut down active sessions and drop capture guards"
    );
}

struct ChannelFaultReader {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    buf: Vec<u8>,
}

impl tokio::io::AsyncRead for ChannelFaultReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if !self.buf.is_empty() {
            let n = self.buf.len().min(buf.remaining());
            buf.put_slice(&self.buf[..n]);
            self.buf.drain(..n);
            return std::task::Poll::Ready(Ok(()));
        }
        match self.rx.poll_recv(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(None) => std::task::Poll::Ready(Ok(())),
            std::task::Poll::Ready(Some(Err(err))) => std::task::Poll::Ready(Err(err)),
            std::task::Poll::Ready(Some(Ok(mut bytes))) => {
                let n = bytes.len().min(buf.remaining());
                buf.put_slice(&bytes[..n]);
                if n < bytes.len() {
                    self.buf = bytes.split_off(n);
                }
                std::task::Poll::Ready(Ok(()))
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_reader_io_error_shuts_down_sessions_releases_keys_and_drops_guards() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::clone(&driver));
    let guard_dropped = Arc::new(AtomicBool::new(false));
    node.attach_capture_guard(Box::new(DropFlag(Arc::clone(&guard_dropped))));
    let node = Arc::new(node);

    let (fault_tx, fault_rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(8);
    let reader = ChannelFaultReader {
        rx: fault_rx,
        buf: Vec::new(),
    };
    let (server_tx, client_rx) = tokio::io::duplex(16 * 1024);
    let mut client_reader = BufReader::new(client_rx);
    let mcp_handle = tokio::spawn(serve_mcp_io(
        Arc::new(FixedDeviceFactory {
            device: Arc::clone(&node) as Arc<dyn DeviceNode>,
        }),
        reader,
        server_tx,
    ));

    let create_line = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_session",
                "arguments": {
                    "endpoint": { "kind": "local_desktop" },
                    "model": {
                        "provider": "openai_compatible",
                        "model": "mock-vlm",
                        "base_url": "http://127.0.0.1:9999/v1",
                        "coord_space": "normalized_1000",
                        "image_max_long_edge": 1280,
                        "stream": true
                    }
                }
            }
        })
    );
    fault_tx.send(Ok(create_line.into_bytes())).await.unwrap();
    let created = recv_rpc(&mut client_reader).await;
    assert_eq!(created["result"]["isError"], false);
    let sid = created["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let atoms_line = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "execute_atoms",
                "arguments": {
                    "session_id": sid,
                    "atoms": [
                        { "op": "key_down", "key": "shift" },
                        { "op": "pointer_down", "button": "left", "pointer_id": 0 },
                        { "op": "sleep", "ms": 60000 },
                        { "op": "pointer_up", "button": "left", "pointer_id": 0 },
                        { "op": "key_up", "key": "shift" }
                    ]
                }
            }
        })
    );
    fault_tx.send(Ok(atoms_line.into_bytes())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), driver.on_pointer_down.notified())
        .await
        .expect("execute_atoms must hold Shift+Left before injecting stdin BrokenPipe");

    fault_tx
        .send(Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "simulated stdin I/O disconnect",
        )))
        .await
        .unwrap();

    let res = tokio::time::timeout(Duration::from_secs(2), mcp_handle)
        .await
        .expect("serve_mcp_io must not hang on reader BrokenPipe")
        .unwrap();

    assert!(res.is_err(), "reader I/O error must still be propagated");
    assert!(
        guard_dropped.load(Ordering::SeqCst),
        "reader I/O error must still shut down sessions and drop capture guards"
    );
    assert!(
        node.is_action_state_clean().await,
        "reader I/O error must release held Shift and PointerButton::Left"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_brain_shutdown_rejects_late_execute_atoms_and_pipelined_mcp_run_task_eof() {
    use omni_cua_model::OpenAiCompatibleTransport;
    use omni_cua_protocol::{CoordSpace, DeployMode, ModelConfig, ModelProvider};
    use omni_cua_runtime::SessionBrain;

    // 1. After `SessionBrain::shutdown()`, late `execute_atoms` holding a cloned Arc must fail
    //    immediately with `DeviceDisconnected` instead of running a 60s Sleep.
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::clone(&driver));
    let transport = Arc::new(
        OpenAiCompatibleTransport::new(ModelConfig {
            provider: ModelProvider::OpenaiCompatible,
            model: "mock-vlm".to_string(),
            base_url: "http://127.0.0.1:9999/v1".to_string(),
            api_key_env: None,
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        })
        .unwrap(),
    );
    let brain = Arc::new(SessionBrain::new(
        "sess_closed",
        DeployMode::Local,
        Arc::new(node),
        transport,
    ));
    brain.shutdown().await;

    let late_res = tokio::time::timeout(
        Duration::from_millis(200),
        brain.execute_atoms(vec![
            AtomOp::KeyDown {
                key: KeyCode::Shift,
            },
            AtomOp::Sleep { ms: 60_000 },
            AtomOp::KeyUp {
                key: KeyCode::Shift,
            },
        ]),
    )
    .await
    .expect("late execute_atoms after shutdown must fail immediately without sleeping");
    assert!(late_res.is_err());
    assert!(
        driver.log.lock().unwrap().is_empty(),
        "late execute_atoms after shutdown must not inject OS input"
    );

    // 2. Pipelined `run_task(timeout_ms=10000)` immediately followed by stdin EOF must cancel
    //    promptly (<500ms) instead of blocking shutdown for 10s.
    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let mut client_reader = BufReader::new(client_rx);
    let mcp_handle = tokio::spawn(serve_mcp_io(
        Arc::new(GuardedLocalFactory::default()),
        server_rx,
        server_tx,
    ));

    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_session",
                "arguments": {
                    "endpoint": { "kind": "local_desktop" },
                    "model": {
                        "provider": "openai_compatible",
                        "model": "mock-vlm",
                        "base_url": "http://127.0.0.1:9999/v1",
                        "coord_space": "normalized_1000",
                        "image_max_long_edge": 1280,
                        "stream": true
                    }
                }
            }
        }),
    )
    .await;
    let created = recv_rpc(&mut client_reader).await;
    let sid = created["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Pipeline `run_task` and immediately drop stdin EOF before `run_task` finishes registering.
    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run_task",
                "arguments": { "session_id": sid, "goal": "pipelined eof race", "timeout_ms": 10000 }
            }
        }),
    )
    .await;
    drop(client_tx);

    tokio::time::timeout(Duration::from_secs(1), mcp_handle)
        .await
        .expect("pipelined run_task + stdin EOF must cancel promptly instead of waiting 10s")
        .unwrap()
        .unwrap();
}

#[cfg(all(target_os = "macos", feature = "live-device"))]
mod macos_live_mcp {
    use super::*;
    use omni_cua_action::{MacosActionDriver, MacosSystemScanner};
    use omni_cua_protocol::{AtomErrorCode, DeployMode, DeviceEndpoint};
    use omni_cua_runtime::{DeviceFactory, DeviceFactoryError, NativeDesktopDeviceFactory};

    struct RealMacosFactory;

    #[async_trait]
    impl DeviceFactory for RealMacosFactory {
        async fn create_device(
            &self,
            _endpoint: &DeviceEndpoint,
        ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
            let scanner = Arc::new(MacosSystemScanner::new());
            let displays =
                scanner
                    .list_displays()
                    .map_err(|err| DeviceFactoryError::Unavailable {
                        code: AtomErrorCode::DeviceDisconnected,
                        message: err.to_string(),
                    })?;
            let primary = displays
                .iter()
                .find(|d| d.origin == [0, 0])
                .cloned()
                .or_else(|| displays.into_iter().next())
                .ok_or_else(|| DeviceFactoryError::Unavailable {
                    code: AtomErrorCode::DeviceDisconnected,
                    message: "no active macOS display available".to_string(),
                })?;
            let driver = Arc::new(MacosActionDriver::new(primary).map_err(|err| {
                DeviceFactoryError::Unavailable {
                    code: AtomErrorCode::InternalError,
                    message: err.to_string(),
                }
            })?);
            let (node, slot) = LocalDeviceNode::new(scanner, driver);
            node.attach_capture_guard(Box::new(slot));
            Ok((Arc::new(node), DeployMode::Local))
        }
    }

    async fn call_tool(
        tx: &mut DuplexStream,
        rx: &mut BufReader<DuplexStream>,
        id: u64,
        name: &str,
        arguments: Value,
    ) -> Value {
        send_rpc(
            tx,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }),
        )
        .await;
        recv_rpc(rx).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_macos_mcp_real_scanner_and_clipboard_over_stdio_and_remote_tcp() {
        let (node_url, node_srv) = spawn_router(build_node_router(Arc::new(RealMacosFactory)))
            .await
            .unwrap();
        let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
        let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
        let mut client_reader = BufReader::new(client_rx);
        let mcp_handle = tokio::spawn(serve_mcp_io(
            Arc::new(NativeDesktopDeviceFactory),
            server_rx,
            server_tx,
        ));

        let created = call_tool(
            &mut client_tx,
            &mut client_reader,
            1,
            "create_session",
            json!({
                "remote_node_url": node_url,
                "model": {
                    "provider": "openai_compatible",
                    "model": "mock-vlm",
                    "base_url": "http://127.0.0.1:9999/v1",
                    "coord_space": "normalized_1000",
                    "image_max_long_edge": 1280,
                    "stream": true
                }
            }),
        )
        .await;
        assert_eq!(created["result"]["isError"], false);
        assert_eq!(
            created["result"]["structuredContent"]["deploy_mode"],
            "remote"
        );
        let sid = created["result"]["structuredContent"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let scan = call_tool(
            &mut client_tx,
            &mut client_reader,
            2,
            "scan_device",
            json!({ "session_id": sid }),
        )
        .await;
        assert_eq!(scan["result"]["isError"], false);
        assert_eq!(
            scan["result"]["structuredContent"]["profile"]["os"],
            "macos"
        );
        assert!(
            !scan["result"]["structuredContent"]["profile"]["installed_apps"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let prior = call_tool(
            &mut client_tx,
            &mut client_reader,
            3,
            "execute_atoms",
            json!({ "session_id": sid, "atoms": [{ "op": "clipboard_get" }] }),
        )
        .await;
        let prior_text = prior["result"]["structuredContent"]["receipts"][0]["clipboard_text"]
            .as_str()
            .unwrap_or("")
            .to_string();

        let probe = "omni-cua-MCP真机测试-🚀";
        let rw = call_tool(
            &mut client_tx,
            &mut client_reader,
            4,
            "execute_atoms",
            json!({
                "session_id": sid,
                "atoms": [
                    { "op": "clipboard_set", "text": probe },
                    { "op": "clipboard_get" }
                ]
            }),
        )
        .await;
        assert_eq!(rw["result"]["isError"], false);
        assert_eq!(
            rw["result"]["structuredContent"]["receipts"][1]["clipboard_text"],
            probe
        );

        let _ = call_tool(
            &mut client_tx,
            &mut client_reader,
            5,
            "execute_atoms",
            json!({
                "session_id": sid,
                "atoms": [{ "op": "clipboard_set", "text": prior_text }]
            }),
        )
        .await;

        let bad = call_tool(
            &mut client_tx,
            &mut client_reader,
            6,
            "execute_atoms",
            json!({
                "session_id": sid,
                "atoms": [{ "op": "os_open", "target": { "kind": "app_id", "value": "com.nonexistent.omni-cua-mcp-xyz" } }]
            }),
        )
        .await;
        assert_eq!(bad["result"]["isError"], true);
        assert_eq!(
            bad["result"]["structuredContent"]["error_code"],
            "APP_NOT_FOUND"
        );

        drop(client_tx);
        mcp_handle.await.unwrap().unwrap();
        node_srv.abort();
    }
}

mod admission;
