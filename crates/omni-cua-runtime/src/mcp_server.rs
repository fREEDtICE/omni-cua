//! MCP (Model Context Protocol) JSON-RPC 2.0 stdio server (`docs/01-architecture-design.md` §8).
//!
//! Exposes both Task Mode and Atom Mode over newline-delimited JSON-RPC 2.0 on stdio, sharing the
//! exact same `SessionBrain`, `DeviceFactory`, `RemoteDeviceNode`, `validate_atoms_batch`, and
//! `redact_secrets` core as the HTTP + SSE server.

use crate::config::WireModelConfig;
use crate::device_node::{DeviceNode, DeviceNodeError};
use crate::http_server::{DeviceFactory, DeviceFactoryError, validate_atoms_batch};
use crate::remote_node::{RemoteDeviceNode, validate_remote_node_url};
use crate::session_brain::{SessionBrain, Submission};
use crate::steer::{SteerMode, SteerRequest};
use omni_cua_action::ActionExecError;
use omni_cua_model::redact_secrets;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, DeployMode, DeviceEndpoint, PROTOCOL_VERSION, ScanRequest, SseEvent,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{RwLock, Semaphore, mpsc, watch};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_CONCURRENT_REQUESTS: usize = 64;
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    #[serde(default, deserialize_with = "deserialize_present_id")]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

fn deserialize_present_id<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Debug, Deserialize)]
struct McpCreateSessionArgs {
    #[serde(default)]
    endpoint: Option<DeviceEndpoint>,
    #[serde(default)]
    remote_node_url: Option<String>,
    #[serde(default)]
    display_id: Option<String>,
    #[serde(default = "default_true")]
    auto_follow_display: bool,
    model: WireModelConfig,
}

#[derive(Debug, Deserialize)]
struct McpSessionIdArgs {
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct McpScanArgs {
    session_id: String,
    #[serde(default = "default_true")]
    include_installed_apps: bool,
    #[serde(default)]
    app_query: Option<String>,
}

#[derive(Debug, Deserialize)]
struct McpExecuteAtomsArgs {
    session_id: String,
    atoms: Vec<AtomOp>,
}

#[derive(Debug, Deserialize)]
struct McpRunTaskArgs {
    session_id: String,
    #[serde(default)]
    steer_mode: Option<SteerMode>,
    #[serde(flatten)]
    request: Submission,
}

fn default_true() -> bool {
    true
}

struct McpState {
    device_factory: Arc<dyn DeviceFactory>,
    sessions: Arc<RwLock<HashMap<String, Arc<SessionBrain>>>>,
    shutting_down: Arc<AtomicBool>,
    next_id: Arc<AtomicU64>,
}

/// Runs the MCP JSON-RPC 2.0 server over process `stdin` / `stdout`.
pub async fn serve_mcp_stdio(device_factory: Arc<dyn DeviceFactory>) -> Result<(), std::io::Error> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    serve_mcp_io(device_factory, stdin, stdout).await
}

/// Runs the MCP JSON-RPC 2.0 server over arbitrary async streams (enabling deterministic in-memory
/// duplex testing alongside real stdio process execution).
pub async fn serve_mcp_io<R, W>(
    device_factory: Arc<dyn DeviceFactory>,
    reader: R,
    mut writer: W,
) -> Result<(), std::io::Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    crate::archive::startup();
    let state = Arc::new(McpState {
        device_factory,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        shutting_down: Arc::new(AtomicBool::new(false)),
        next_id: Arc::new(AtomicU64::new(1)),
    });

    let (out_tx, mut out_rx) = mpsc::channel::<String>(128);
    let writer_handle = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.write_all(b"\n").await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let mut in_flight: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let mut buf_reader = BufReader::new(reader);
    let mut line_bytes: Vec<u8> = Vec::new();

    let read_err = loop {
        line_bytes.clear();
        match read_bounded_line(&mut buf_reader, &mut line_bytes).await {
            Ok(0) => break None,
            Ok(_) => {}
            Err(err) => break Some(err),
        }
        if line_bytes.len() > MAX_LINE_BYTES {
            send_json_line(
                &out_tx,
                jsonrpc_error(
                    Value::Null,
                    JSONRPC_INVALID_REQUEST,
                    "JSON-RPC request exceeds maximum allowed line size",
                ),
            )
            .await;
            continue;
        }
        let line = match std::str::from_utf8(&line_bytes) {
            Ok(s) => s,
            Err(_) => {
                send_json_line(
                    &out_tx,
                    jsonrpc_error(Value::Null, JSONRPC_PARSE_ERROR, "invalid UTF-8 input"),
                )
                .await;
                continue;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(r) => r,
            Err(err) => {
                send_json_line(
                    &out_tx,
                    jsonrpc_error(
                        Value::Null,
                        JSONRPC_PARSE_ERROR,
                        &format!("malformed JSON-RPC request: {err}"),
                    ),
                )
                .await;
                continue;
            }
        };

        in_flight.retain(|h| !h.is_finished());
        let Ok(permit) = Arc::clone(&semaphore).acquire_owned().await else {
            break None;
        };
        let state_bg = Arc::clone(&state);
        let tx_bg = out_tx.clone();
        in_flight.push(tokio::spawn(async move {
            let _permit = permit;
            if let Some(resp) = handle_request(state_bg, req).await {
                send_json_line(&tx_bg, resp).await;
            }
        }));
    };

    // Stdin EOF or read I/O error: atomically mark shutdown and tear down every remaining session
    // (stopping tasks, releasing OS held keys/pointers, and shutting down local/remote capture).
    let remaining: Vec<Arc<SessionBrain>> = {
        let mut map = state.sessions.write().await;
        state.shutting_down.store(true, Ordering::SeqCst);
        map.drain().map(|(_, s)| s).collect()
    };
    for session in remaining {
        session.shutdown().await;
    }
    for handle in in_flight {
        let _ = handle.await;
    }
    drop(out_tx);
    let _ = writer_handle.await;
    match read_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
) -> Result<usize, std::io::Error> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        let (consume, found_nl) = match available.iter().position(|b| *b == b'\n') {
            Some(idx) => (idx + 1, true),
            None => (available.len(), false),
        };
        if out.len() <= MAX_LINE_BYTES {
            let remaining = (MAX_LINE_BYTES + 1).saturating_sub(out.len());
            out.extend_from_slice(&available[..consume.min(remaining)]);
        }
        reader.consume(consume);
        total = total.saturating_add(consume);
        if found_nl {
            return Ok(total);
        }
    }
}

async fn send_json_line(tx: &mpsc::Sender<String>, value: Value) {
    if let Ok(serialized) = serde_json::to_string(&value) {
        let _ = tx.send(serialized).await;
    }
}

async fn handle_request(state: Arc<McpState>, req: JsonRpcRequest) -> Option<Value> {
    // JSON-RPC notifications have no `id` and must never emit a response.
    let id = req.id?;
    if req.jsonrpc != "2.0" {
        return Some(jsonrpc_error(
            id,
            JSONRPC_INVALID_REQUEST,
            "jsonrpc version must be '2.0'",
        ));
    }

    match req.method.as_str() {
        "initialize" => Some(jsonrpc_ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "omni-cua",
                    "version": env!("CARGO_PKG_VERSION"),
                    "omniCuaProtocolVersion": PROTOCOL_VERSION,
                }
            }),
        )),
        "ping" => Some(jsonrpc_ok(id, json!({}))),
        "tools/list" => Some(jsonrpc_ok(id, json!({ "tools": mcp_tool_definitions() }))),
        "tools/call" => {
            let params: ToolCallParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(err) => {
                    return Some(jsonrpc_error(
                        id,
                        JSONRPC_INVALID_PARAMS,
                        &format!("invalid tools/call params: {err}"),
                    ));
                }
            };
            Some(dispatch_tool_call(state, id, params).await)
        }
        other => Some(jsonrpc_error(
            id,
            JSONRPC_METHOD_NOT_FOUND,
            &format!("unknown MCP method '{other}'"),
        )),
    }
}

async fn dispatch_tool_call(state: Arc<McpState>, id: Value, params: ToolCallParams) -> Value {
    match params.name.as_str() {
        "create_session" => {
            match serde_json::from_value::<McpCreateSessionArgs>(params.arguments) {
                Ok(args) => jsonrpc_ok(id, tool_create_session(&state, args).await),
                Err(err) => invalid_tool_args(id, "create_session", &err),
            }
        }
        "scan_device" => match serde_json::from_value::<McpScanArgs>(params.arguments) {
            Ok(args) => jsonrpc_ok(id, tool_scan_device(&state, args).await),
            Err(err) => invalid_tool_args(id, "scan_device", &err),
        },
        "execute_atoms" => match serde_json::from_value::<McpExecuteAtomsArgs>(params.arguments) {
            Ok(args) => jsonrpc_ok(id, tool_execute_atoms(&state, args).await),
            Err(err) => invalid_tool_args(id, "execute_atoms", &err),
        },
        "run_task" => match serde_json::from_value::<McpRunTaskArgs>(params.arguments) {
            Ok(args) => jsonrpc_ok(id, tool_run_task(&state, args).await),
            Err(err) => invalid_tool_args(id, "run_task", &err),
        },
        "stop_session" => match serde_json::from_value::<McpSessionIdArgs>(params.arguments) {
            Ok(args) => jsonrpc_ok(id, tool_stop_session(&state, args).await),
            Err(err) => invalid_tool_args(id, "stop_session", &err),
        },
        "delete_session" => match serde_json::from_value::<McpSessionIdArgs>(params.arguments) {
            Ok(args) => jsonrpc_ok(id, tool_delete_session(&state, args).await),
            Err(err) => invalid_tool_args(id, "delete_session", &err),
        },
        unknown => jsonrpc_error(
            id,
            JSONRPC_INVALID_PARAMS,
            &format!("unknown MCP tool '{unknown}'"),
        ),
    }
}

async fn tool_create_session(state: &McpState, args: McpCreateSessionArgs) -> Value {
    if state.shutting_down.load(Ordering::SeqCst) {
        return tool_err(
            AtomErrorCode::DeviceDisconnected,
            "MCP server is shutting down",
        );
    }
    let transport = match args.model.into_transport() {
        Ok(t) => Arc::new(t),
        Err(err) => {
            return tool_err(
                AtomErrorCode::InternalError,
                &redact_secrets(&err.to_string(), &[]),
            );
        }
    };

    let device_res = match (args.remote_node_url, args.endpoint) {
        (Some(raw_url), maybe_ep) => match validate_remote_node_url(&raw_url) {
            Ok(valid_url) => {
                let ep = maybe_ep.unwrap_or(DeviceEndpoint::LocalDesktop);
                RemoteDeviceNode::connect(&valid_url, &ep)
                    .await
                    .map(|node| (Arc::new(node) as Arc<dyn DeviceNode>, DeployMode::Remote))
            }
            Err(msg) => return tool_err(AtomErrorCode::InternalError, &msg),
        },
        (None, Some(ep)) => state.device_factory.create_device(&ep).await,
        (None, None) => {
            return tool_err(
                AtomErrorCode::InternalError,
                "either 'endpoint' or 'remote_node_url' must be provided",
            );
        }
    };

    let (device, deploy_mode) = match device_res {
        Ok(pair) => pair,
        Err(
            DeviceFactoryError::Unsupported { code, message }
            | DeviceFactoryError::PermissionDenied { code, message }
            | DeviceFactoryError::Unavailable { code, message },
        ) => return tool_err(code, &redact_secrets(&message, &[])),
    };

    if let Some(display_id) = args.display_id.as_deref()
        && let Err(err) = device.select_display(display_id).await
    {
        device.shutdown().await;
        return device_tool_err(&err);
    }

    let id_num = state.next_id.fetch_add(1, Ordering::Relaxed);
    let session_id = format!("sess_{id_num:06}");
    let mut brain = SessionBrain::new(session_id.clone(), deploy_mode, device.clone(), transport)
        .with_auto_follow_display(args.auto_follow_display);
    if let Some(path) = std::env::var_os("OMNI_CUA_MODELS") {
        brain = match brain.with_role_models(std::path::Path::new(&path)) {
            Ok(brain) => brain,
            Err(e) => {
                device.shutdown().await;
                return tool_err(AtomErrorCode::InternalError, e);
            }
        };
    }
    let brain = Arc::new(brain);

    let rejected_by_shutdown = {
        let mut map = state.sessions.write().await;
        if state.shutting_down.load(Ordering::SeqCst) {
            true
        } else {
            map.insert(session_id.clone(), Arc::clone(&brain));
            false
        }
    };
    if rejected_by_shutdown {
        brain.shutdown().await;
        return tool_err(
            AtomErrorCode::DeviceDisconnected,
            "MCP server is shutting down",
        );
    }

    tool_ok(json!({
        "session_id": session_id,
        "deploy_mode": deploy_mode,
    }))
}

async fn tool_scan_device(state: &McpState, args: McpScanArgs) -> Value {
    let Some(session) = lookup_session(state, &args.session_id).await else {
        return session_not_found(&args.session_id);
    };
    let req = ScanRequest {
        include_installed_apps: args.include_installed_apps,
        app_query: args.app_query,
    };
    let displays = session.list_displays().await.ok();
    match session.scan(req).await {
        Ok(result) => {
            let mut val = serde_json::to_value(result).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                if let Some(ds) = displays
                    && let Ok(ds_val) = serde_json::to_value(ds)
                {
                    obj.insert("displays".to_string(), ds_val);
                }
                if let Ok(status_val) = serde_json::to_value(session.status()) {
                    obj.insert("session_status".to_string(), status_val);
                }
            }
            tool_ok(val)
        }
        Err(err) => device_tool_err(&err),
    }
}

async fn tool_execute_atoms(state: &McpState, args: McpExecuteAtomsArgs) -> Value {
    let Some(session) = lookup_session(state, &args.session_id).await else {
        return session_not_found(&args.session_id);
    };
    if let Err((code, msg)) = validate_atoms_batch(&args.atoms) {
        return tool_err(code, msg);
    }
    match session.execute_atoms(args.atoms).await {
        Ok(receipts) => tool_ok(json!({ "receipts": receipts })),
        Err(err) => device_tool_err(&err),
    }
}

struct CancelOnDrop(watch::Sender<bool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

async fn tool_run_task(state: &McpState, args: McpRunTaskArgs) -> Value {
    let Some(session) = lookup_session(state, &args.session_id).await else {
        return session_not_found(&args.session_id);
    };
    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(64);
    let goal_for_steer = args.request.task.goal.clone();
    let timeout = args.request.timeout;
    let Some((cancel_tx, task_handle)) = session.try_spawn_task(args.request, sse_tx) else {
        if let Some(mode) = args.steer_mode {
            return match session.steer_request(
                SteerRequest {
                    instruction: goal_for_steer,
                    mode,
                },
                timeout,
            ) {
                Ok(resp) => tool_ok(serde_json::to_value(resp).unwrap_or_else(|_| json!({}))),
                Err(err) => tool_err(AtomErrorCode::InternalError, &err.to_string()),
            };
        }
        return tool_err(
            AtomErrorCode::InternalError,
            &format!("session '{}' already has an active task", args.session_id),
        );
    };
    let _cancel_guard = CancelOnDrop(cancel_tx);

    let mut events = Vec::new();
    while let Some(ev) = sse_rx.recv().await {
        events.push(ev);
    }
    let _ = task_handle.await;

    let terminal_event = events.last().cloned();
    tool_ok(json!({
        "terminal_event": terminal_event,
        "events": events,
    }))
}

async fn tool_stop_session(state: &McpState, args: McpSessionIdArgs) -> Value {
    let Some(session) = lookup_session(state, &args.session_id).await else {
        return session_not_found(&args.session_id);
    };
    match session.stop().await {
        Ok(()) => tool_ok(json!({
            "stopped": true,
            "session_id": session.session_id(),
            "deploy_mode": session.deploy_mode(),
        })),
        Err(err) => device_tool_err(&err),
    }
}

async fn tool_delete_session(state: &McpState, args: McpSessionIdArgs) -> Value {
    let removed = {
        let mut map = state.sessions.write().await;
        map.remove(&args.session_id)
    };
    let Some(session) = removed else {
        return session_not_found(&args.session_id);
    };
    session.shutdown().await;
    tool_ok(json!({
        "deleted": true,
        "session_id": args.session_id,
    }))
}

async fn lookup_session(state: &McpState, id: &str) -> Option<Arc<SessionBrain>> {
    let map = state.sessions.read().await;
    map.get(id).cloned()
}

fn session_not_found(id: &str) -> Value {
    tool_err(
        AtomErrorCode::InternalError,
        &format!("session '{id}' not found"),
    )
}

fn device_tool_err(err: &DeviceNodeError) -> Value {
    match err {
        DeviceNodeError::Disconnected { code, message } => {
            tool_err(*code, &redact_secrets(message, &[]))
        }
        DeviceNodeError::ActionFailed(ActionExecError::Driver { code, message }) => {
            tool_err(*code, &redact_secrets(message, &[]))
        }
        DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped) => {
            tool_err(AtomErrorCode::Cancelled, "emergency_stop")
        }
        DeviceNodeError::ScanFailed(msg) => {
            tool_err(AtomErrorCode::InternalError, &redact_secrets(msg, &[]))
        }
    }
}

fn tool_ok(payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload,
        "isError": false,
    })
}

fn tool_err(code: AtomErrorCode, message: &str) -> Value {
    let payload = json!({
        "error_code": code,
        "message": redact_secrets(message, &[]),
    });
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload,
        "isError": true,
    })
}

fn invalid_tool_args(id: Value, tool: &str, err: &serde_json::Error) -> Value {
    jsonrpc_error(
        id,
        JSONRPC_INVALID_PARAMS,
        &redact_secrets(&format!("invalid arguments for tool '{tool}': {err}"), &[]),
    )
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": redact_secrets(message, &[]),
        }
    })
}

fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "create_session",
            "description": "Attach a local DeviceEndpoint or remote omni-cua-node-server URL with a ModelConfig.",
            "inputSchema": {
                "type": "object",
                "required": ["model"],
                "properties": {
                    "endpoint": { "type": "object" },
                    "remote_node_url": { "type": "string" },
                    "display_id": { "type": "string" },
                    "auto_follow_display": { "type": "boolean" },
                    "model": { "type": "object" }
                }
            }
        },
        {
            "name": "scan_device",
            "description": "Run read-only SystemScanner to return standardized DeviceProfile (display, browser, foreground, apps).",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "session_id": { "type": "string" },
                    "include_installed_apps": { "type": "boolean" },
                    "app_query": { "type": "string" }
                }
            }
        },
        {
            "name": "execute_atoms",
            "description": "Execute a batch of canonical 13-primitive AtomOps in order and return structured AtomReceipts.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "atoms"],
                "properties": {
                    "session_id": { "type": "string" },
                    "atoms": { "type": "array", "items": { "type": "object" } }
                }
            }
        },
        {
            "name": "run_task",
            "description": "Execute a managed single-trunk Computer Use loop and return all SseEvents with explicit terminal outcome.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "goal"],
                "properties": {
                    "session_id": { "type": "string" },
                    "goal": { "type": "string" },
                    "max_steps": { "type": "integer" },
                    "timeout_ms": { "type": "integer" },
                    "limits": { "type": "object", "properties": {"timeout_ms":{"type":"integer","minimum":1}}, "additionalProperties":false },
                    "user_initiated":{"type":"boolean"},
                    "dry_run": { "type": "boolean" },
                    "max_stagnant_steps": { "type": "integer" },
                    "context_mode": { "type": "string", "enum": ["continue", "fresh"] },
                    "steer_mode": {
                        "type": "string",
                        "enum": ["steer_amend", "preempt_reset", "add_subgoal", "enqueue"]
                    }
                }
            }
        },
        {
            "name": "stop_session",
            "description": "Trigger <50ms emergency_stop releasing all held OS keys/pointers and cancelling any active task.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": { "session_id": { "type": "string" } }
            }
        },
        {
            "name": "delete_session",
            "description": "Stop active tasks, tear down capture streams, and remove the session.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": { "session_id": { "type": "string" } }
            }
        }
    ])
}
