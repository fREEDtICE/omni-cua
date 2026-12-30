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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::io::{AsyncRead, AsyncWrite};

mod io;
use tokio::sync::{mpsc, watch};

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
#[serde(tag = "name", content = "arguments", rename_all = "snake_case")]
enum Tool {
    CreateSession(Box<McpCreateSessionArgs>),
    ScanDevice(McpScanArgs),
    ExecuteAtoms(McpExecuteAtomsArgs),
    RunTask(Box<McpRunTaskArgs>),
    StopSession(McpSessionIdArgs),
    DeleteSession(McpSessionIdArgs),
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

type Ack =
    futures_util::future::Shared<futures_util::future::BoxFuture<'static, Result<(), Value>>>;

enum Stop {
    Clean,
    // Successful batches can leave keys and buttons down after the slot is free.
    Exposed,
    Pending { explicit: bool, ack: Ack },
    Failed { exposed: bool },
}

#[derive(Clone)]
struct Session {
    brain: Arc<SessionBrain>,
    key: String,
    fence: watch::Sender<Stop>,
}

type Sessions = HashMap<String, Session>;

impl McpState {
    // Only registry operations run under this lock, never device work or I/O.
    fn sessions(&self) -> MutexGuard<'_, Option<Sessions>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct McpState {
    device_factory: Arc<dyn DeviceFactory>,
    sessions: Mutex<Option<Sessions>>,
    next_id: AtomicU64,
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
    writer: W,
) -> Result<(), std::io::Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    crate::archive::startup();
    let state = Arc::new(McpState {
        device_factory,
        sessions: Mutex::new(Some(HashMap::new())),
        next_id: AtomicU64::new(1),
    });

    io::serve(state, reader, writer).await
}

fn decode(req: JsonRpcRequest, id: &Value) -> Result<Tool, Value> {
    if req.jsonrpc != "2.0" {
        return Err(jsonrpc_error(
            id.clone(),
            JSONRPC_INVALID_REQUEST,
            "jsonrpc version must be '2.0'",
        ));
    }
    match req.method.as_str() {
        "initialize" => Err(jsonrpc_ok(
            id.clone(),
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {"name":"omni-cua","version":env!("CARGO_PKG_VERSION"),"omniCuaProtocolVersion":PROTOCOL_VERSION},
            }),
        )),
        "ping" => Err(jsonrpc_ok(id.clone(), json!({}))),
        "tools/list" => Err(jsonrpc_ok(
            id.clone(),
            json!({"tools":mcp_tool_definitions()}),
        )),
        "tools/call" if req.params["arguments"].is_object() => {
            serde_json::from_value(req.params).map_err(|e| invalid_tool_args(id.clone(), &e))
        }
        "tools/call" => Err(jsonrpc_error(
            id.clone(),
            JSONRPC_INVALID_PARAMS,
            "expected tool arguments object",
        )),
        other => Err(jsonrpc_error(
            id.clone(),
            JSONRPC_METHOD_NOT_FOUND,
            &format!("unknown MCP method '{other}'"),
        )),
    }
}

async fn tool_create_session(state: &Arc<McpState>, args: McpCreateSessionArgs) -> Value {
    if state.sessions().is_none() {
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
    let owner = Arc::downgrade(state);
    let sid = session_id.clone();
    brain.check_input_with(move || {
        owner.upgrade().is_some_and(|state| {
            let sessions = state.sessions();
            sessions
                .as_ref()
                .is_some_and(|map| map.get(&sid).is_some_and(|active| active.writable(map)))
        })
    });
    let session = Session {
        key: device.device_key(),
        brain: Arc::new(brain),
        fence: watch::channel(Stop::Clean).0,
    };
    if !state.sessions().as_mut().is_some_and(|map| {
        map.insert(session_id.clone(), session.clone());
        true
    }) {
        session.brain.shutdown().await;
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
    let Some(session) = lookup_session(state, &args.session_id) else {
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

async fn tool_execute_atoms(
    session: Arc<SessionBrain>,
    args: McpExecuteAtomsArgs,
    signal: watch::Receiver<Stop>,
) -> Value {
    if let Err((code, msg)) = validate_atoms_batch(&args.atoms) {
        return tool_err(code, msg);
    }
    match session
        .execute_admitted(args.atoms, || matches!(signal.has_changed(), Ok(false)))
        .await
    {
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

async fn tool_run_task(session: Arc<SessionBrain>, args: McpRunTaskArgs) -> Value {
    let (sse_tx, mut sse_rx) = mpsc::channel::<SseEvent>(64);
    let goal_for_steer = args.request.task.goal.clone();
    let timeout = args.request.timeout;
    let Some((cancel_tx, task_handle)) = session.try_spawn_task(args.request, sse_tx) else {
        if let Some(mode) = args.steer_mode {
            let req = SteerRequest {
                instruction: goal_for_steer,
                mode,
            };
            let result = if let Some(managed) = session.managed_session() {
                // Register the control change in input order, but never wait
                // for checkpoint fsync on the connection reader.
                match managed.prepare_steer(req, session.session_id(), timeout) {
                    Ok(persist) => match tokio::task::spawn_blocking(persist).await {
                        Ok(result) => result,
                        Err(_) => {
                            return tool_err(
                                AtomErrorCode::InternalError,
                                "control checkpoint failed",
                            );
                        }
                    },
                    Err(err) => Err(err),
                }
            } else {
                session.steer(req)
            };
            return match result {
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

fn lookup_session(state: &McpState, id: &str) -> Option<Arc<SessionBrain>> {
    let map = state.sessions();
    map.as_ref()?.get(id).map(|s| Arc::clone(&s.brain))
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

fn invalid_tool_args(id: Value, err: &serde_json::Error) -> Value {
    jsonrpc_error(
        id,
        JSONRPC_INVALID_PARAMS,
        &redact_secrets(&format!("invalid tool arguments: {err}"), &[]),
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
