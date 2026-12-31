//! Standalone remote `DeviceNode` server crate (`docs/01-architecture-design.md` §2.2).
//!
//! Hosts any `DeviceFactory` (defaulting to `NativeDesktopDeviceFactory`) behind the canonical
//! `/node/v1` HTTP + SSE boundary consumed by `omni_cua_runtime::RemoteDeviceNode`.

mod auth;
mod managed;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use omni_cua_action::ActionExecError;
use omni_cua_failpoints::failpoints_enabled;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, FramePacket, PROTOCOL_VERSION, ScanRequest, StreamConfig,
};
use omni_cua_runtime::{
    DeviceFactory, DeviceFactoryError, DeviceNode, DeviceNodeError, NativeDesktopDeviceFactory,
    NodeAtomsRequest, NodeAtomsResponse, NodeCreateSessionRequest, NodeCreateSessionResponse,
    NodeDisplaySelectRequest, NodeDisplaysResponse, NodeErrorBody, NodeErrorKind,
    NodeFrameEnvelope, NodeLocateDisplayRequest, NodeLocateDisplayResponse, validate_atoms_batch,
};
use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{RwLock, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

/// Returns structured health metadata for black-box smoke and `/health` verification.
pub fn health_payload() -> serde_json::Value {
    serde_json::json!({
        "binary": "omni-cua-node-server",
        "role": "device_node_server",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "atom_primitive_count": AtomOp::PRIMITIVE_COUNT,
        "failpoints_enabled": failpoints_enabled(),
    })
}

struct HostedSession {
    fence: managed::Fence,
    device: Arc<dyn DeviceNode>,
    closed_tx: watch::Sender<bool>,
}

#[derive(Clone)]
struct NodeServerState {
    devices: Arc<managed::Devices>,
    device_factory: Arc<dyn DeviceFactory>,
    sessions: Arc<RwLock<HashMap<String, Arc<HostedSession>>>>,
    shutting_down: Arc<AtomicBool>,
    next_id: Arc<AtomicU64>,
}

/// Builds the Axum HTTP + SSE router exposing the `/node/v1` remote `DeviceNode` boundary.
pub fn build_node_router(device_factory: Arc<dyn DeviceFactory>) -> Router {
    build_node_router_with_state(new_server_state(device_factory), None)
}

#[cfg(test)]
pub(crate) fn build_test_router(
    device_factory: Arc<dyn DeviceFactory>,
    auth_token: Option<Arc<str>>,
) -> Router {
    build_node_router_with_state(new_server_state(device_factory), auth_token)
}

fn new_server_state(device_factory: Arc<dyn DeviceFactory>) -> NodeServerState {
    NodeServerState {
        devices: Default::default(),
        device_factory,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        shutting_down: Arc::new(AtomicBool::new(false)),
        next_id: Arc::new(AtomicU64::new(1)),
    }
}

fn build_node_router_with_state(state: NodeServerState, auth_token: Option<Arc<str>>) -> Router {
    let api = Router::new()
        .route("/sessions", post(create_session_handler))
        .route("/sessions/{id}", delete(delete_session_handler))
        .route("/sessions/{id}/scan", post(scan_handler))
        .route("/sessions/{id}/displays", get(list_displays_handler))
        .route("/sessions/{id}/display", post(select_display_handler))
        .route(
            "/sessions/{id}/locate-display",
            post(locate_display_handler),
        )
        .route("/sessions/{id}/grant", post(grant))
        .route("/sessions/{id}/release", post(release))
        .route("/sessions/{id}/atoms", post(execute_atoms_handler))
        .route("/sessions/{id}/stop", post(emergency_stop_handler))
        .route("/sessions/{id}/frames", post(subscribe_frames_handler))
        .with_state(state);

    let api = match auth_token {
        Some(expected) => api.layer(axum::middleware::from_fn_with_state(
            expected,
            auth::require_bearer_auth,
        )),
        None => api,
    };

    Router::new()
        .route("/health", get(health_handler))
        .nest("/node/v1", api)
}

/// Starts the standalone `omni-cua-node-server` TCP listener with `NativeDesktopDeviceFactory`.
/// When `token_env` is `Some(var)`, that env var is required fail-closed even on loopback binds.
/// When `token_env` is `None`, `OMNI_CUA_NODE_TOKEN` is optional on loopback and required on any
/// non-loopback bind.
pub async fn serve(
    bind_addr: &str,
    token_env: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env_name, required) = match token_env {
        Some(name) => (name, true),
        None => (auth::DEFAULT_NODE_TOKEN_ENV, false),
    };
    let auth_token = auth::load_auth_token_from_env(env_name, required)?;
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    auth::ensure_bind_auth_policy(local_addr, auth_token.as_ref(), env_name)?;
    println!("omni-cua-node-server listening on http://{local_addr}");
    let _ = std::io::stdout().flush();

    serve_inner(
        listener,
        Arc::new(NativeDesktopDeviceFactory),
        auth_token,
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await?;
    Ok(())
}

const GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Serves the `/node/v1` router on `listener` until `shutdown` resolves, closing all open SSE
/// frame streams and calling `DeviceNode::shutdown()` on every hosted session before draining
/// (with a bounded drain timeout so stalled TCP peers can never deadlock server exit).
pub async fn serve_with_shutdown<F>(
    listener: TcpListener,
    device_factory: Arc<dyn DeviceFactory>,
    shutdown: F,
) -> Result<(), std::io::Error>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    serve_inner(listener, device_factory, None, shutdown).await
}

async fn serve_inner<F>(
    listener: TcpListener,
    device_factory: Arc<dyn DeviceFactory>,
    auth_token: Option<Arc<str>>,
    shutdown: F,
) -> Result<(), std::io::Error>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let state = new_server_state(device_factory);
    let cleanup_sessions = Arc::clone(&state.sessions);
    let cleanup_flag = Arc::clone(&state.shutting_down);
    let (drain_done_tx, mut drain_done_rx) = watch::channel(false);
    let app = build_node_router_with_state(state, auth_token);

    let mut serve_fut = std::pin::pin!(std::future::IntoFuture::into_future(
        axum::serve(listener, app).with_graceful_shutdown(async move {
            shutdown.await;
            let remaining: Vec<Arc<HostedSession>> = {
                let mut map = cleanup_sessions.write().await;
                cleanup_flag.store(true, Ordering::SeqCst);
                map.drain().map(|(_, s)| s).collect()
            };
            let cleanup: Vec<_> = remaining
                .into_iter()
                .map(|s| tokio::spawn(s.close(false)))
                .collect();
            for worker in cleanup {
                let _ = worker.await;
            }
            let _ = drain_done_tx.send(true);
        })
    ));

    tokio::select! {
        res = &mut serve_fut => res,
        () = async {
            while !*drain_done_rx.borrow() {
                if drain_done_rx.changed().await.is_err() {
                    break;
                }
            }
            tokio::time::sleep(GRACEFUL_DRAIN_TIMEOUT).await;
        } => Ok(()),
    }
}

async fn health_handler() -> Json<serde_json::Value> {
    Json(health_payload())
}

async fn create_session_handler(
    State(state): State<NodeServerState>,
    Json(req): Json<NodeCreateSessionRequest>,
) -> Response {
    if state.shutting_down.load(Ordering::SeqCst) {
        return node_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            NodeErrorKind::Disconnected,
            AtomErrorCode::DeviceDisconnected,
            "remote node server is shutting down".to_string(),
        );
    }

    let (device, _deploy_mode) = match state.device_factory.create_device(&req.endpoint).await {
        Ok(pair) => pair,
        Err(DeviceFactoryError::Unsupported { code, message }) => {
            return node_error_response(
                StatusCode::NOT_IMPLEMENTED,
                NodeErrorKind::Unsupported,
                code,
                message,
            );
        }
        Err(DeviceFactoryError::PermissionDenied { code, message }) => {
            return node_error_response(
                StatusCode::FORBIDDEN,
                NodeErrorKind::PermissionDenied,
                code,
                message,
            );
        }
        Err(DeviceFactoryError::Unavailable { code, message }) => {
            return node_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                NodeErrorKind::Disconnected,
                code,
                message,
            );
        }
    };

    let id_num = state.next_id.fetch_add(1, Ordering::Relaxed);
    let node_session_id = format!("node_{id_num:06}");
    let (closed_tx, _closed_rx) = watch::channel(false);
    let hosted = Arc::new(HostedSession {
        fence: state.devices.attach(&device.device_key(), &node_session_id),
        device: Arc::clone(&device),
        closed_tx,
    });

    let rejected_by_shutdown = {
        let mut map = state.sessions.write().await;
        if state.shutting_down.load(Ordering::SeqCst) {
            true
        } else {
            map.insert(node_session_id.clone(), hosted);
            false
        }
    };
    if rejected_by_shutdown {
        device.shutdown().await;
        return node_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            NodeErrorKind::Disconnected,
            AtomErrorCode::DeviceDisconnected,
            "remote node server is shutting down".to_string(),
        );
    }

    let key = device.device_key();
    (
        StatusCode::CREATED,
        [
            ("omni-device-key", key.as_str()),
            ("omni-direct-seal", "1"),
            (
                "omni-managed-input",
                if device.physical_input_available() {
                    "2"
                } else {
                    "0"
                },
            ),
        ],
        Json(NodeCreateSessionResponse { node_session_id }),
    )
        .into_response()
}

impl HostedSession {
    // Seal all entry points before releasing the session map. Cleanup
    // belongs to the node even if the caller drops the DELETE response.
    fn close(
        self: Arc<Self>,
        shared: bool,
    ) -> impl Future<Output = Result<(), DeviceNodeError>> + Send + 'static {
        self.fence.direct.seal();
        let (active, mut release) = self.fence.close();
        self.closed_tx.send_replace(true);
        async move {
            let result = if release.is_some() {
                self.fence.direct.stop(self.device.as_ref(), u64::MAX).await
            } else if let Some(g) = active {
                self.device.revoke_managed(&g).await
            } else {
                Ok(())
            };
            if !shared {
                self.device.shutdown().await;
            }
            result?;
            if let Some(guard) = &mut release {
                guard.confirmed = true;
            }
            self.fence.detached();
            Ok(())
        }
    }
}

async fn delete_session_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
) -> Response {
    let cleanup = {
        let mut map = state.sessions.write().await;
        let Some(hosted) = map.remove(&id) else {
            return not_found_response(&id);
        };
        let shared = map.values().any(|s| Arc::ptr_eq(&s.device, &hosted.device));
        let finish = hosted.clone().close(shared);
        let key = id.clone();
        let owner = state.clone();
        tokio::spawn(async move {
            let result = finish.await;
            if result.is_err() {
                // Keep a sealed entry for DELETE retries only. No new
                // grant or input can arrive through this session.
                let mut map = owner.sessions.write().await;
                if !owner.shutting_down.load(Ordering::SeqCst) {
                    map.insert(key, hosted);
                }
            }
            result
        })
    };
    match cleanup.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return device_node_error_response(&err),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "deleted": true,
            "node_session_id": id,
        })),
    )
        .into_response()
}

async fn scan_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
    Json(req): Json<ScanRequest>,
) -> Response {
    let Some(hosted) = lookup_session(&state, &id).await else {
        return not_found_response(&id);
    };
    match hosted.device.scan(req).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => device_node_error_response(&err),
    }
}

async fn list_displays_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
) -> Response {
    let Some(hosted) = lookup_session(&state, &id).await else {
        return not_found_response(&id);
    };
    match hosted.device.list_displays().await {
        Ok(displays) => (StatusCode::OK, Json(NodeDisplaysResponse { displays })).into_response(),
        Err(err) => device_node_error_response(&err),
    }
}

async fn select_display_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
    Json(req): Json<NodeDisplaySelectRequest>,
) -> Response {
    let Some(hosted) = lookup_session(&state, &id).await else {
        return not_found_response(&id);
    };
    let Ok(_permit) = hosted.fence.register(&axum::http::HeaderMap::new()) else {
        return StatusCode::CONFLICT.into_response();
    };
    let mut closed_rx = hosted.closed_tx.subscribe();
    if *closed_rx.borrow() {
        return not_found_response(&id);
    }
    let res = tokio::select! {
        biased;
        _ = async {
            while !*closed_rx.borrow() {
                if closed_rx.changed().await.is_err() {
                    break;
                }
            }
        } => {
            return node_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                NodeErrorKind::Disconnected,
                AtomErrorCode::DeviceDisconnected,
                "remote node session closed during display switch".to_string(),
            );
        }
        res = hosted.device.select_display(&req.display_id) => res,
    };
    match res {
        Ok(display) => (StatusCode::OK, Json(display)).into_response(),
        Err(err) => device_node_error_response(&err),
    }
}

async fn locate_display_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
    Json(req): Json<NodeLocateDisplayRequest>,
) -> Response {
    let Some(hosted) = lookup_session(&state, &id).await else {
        return not_found_response(&id);
    };
    match hosted
        .device
        .locate_app_display(req.app_id.as_deref())
        .await
    {
        Ok(display_id) => (
            StatusCode::OK,
            Json(NodeLocateDisplayResponse { display_id }),
        )
            .into_response(),
        Err(err) => device_node_error_response(&err),
    }
}

async fn grant(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> StatusCode {
    let Some(s) = lookup_session(&state, &id).await else {
        return StatusCode::NOT_FOUND;
    };
    if !s.device.physical_input_available() {
        return StatusCode::FORBIDDEN;
    }
    match s.fence.reserve(&headers) {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::CONFLICT,
        Err(()) => StatusCode::BAD_REQUEST,
    }
}
async fn release(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> StatusCode {
    let Some(s) = lookup_session(&state, &id).await else {
        return StatusCode::NOT_FOUND;
    };
    match s.fence.release(&headers) {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(()) => StatusCode::BAD_REQUEST,
    }
}

async fn execute_atoms_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<NodeAtomsRequest>,
) -> Response {
    let Some(hosted) = lookup_session(&state, &id).await else {
        return not_found_response(&id);
    };
    if let Err((code, msg)) = validate_atoms_batch(&req.atoms) {
        let kind = if code == AtomErrorCode::InvalidCoordinate {
            NodeErrorKind::Driver
        } else {
            NodeErrorKind::Internal
        };
        return node_error_response(StatusCode::BAD_REQUEST, kind, code, msg.to_string());
    }
    let Ok(serial) = managed::sequence(&headers, "omni-direct-input") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(mut permit) = hosted.fence.register(&headers) else {
        return StatusCode::CONFLICT.into_response();
    };
    let result = if let Some((g, op, rx)) = &mut permit.command {
        // This node protocol does not transport business evidence. Never
        // downgrade a protected operation to a receipt-only physical batch.
        if !hosted.device.physical_input_available()
            || hosted.device.business_object(&req.atoms).is_some()
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        tokio::select! {biased;
            _=rx.changed()=>return StatusCode::CONFLICT.into_response(),
            result=hosted.device.execute_managed(g,op,req.atoms)=>result
        }
    } else {
        let Some(result) = hosted
            .fence
            .direct
            .run(
                hosted.device.as_ref(),
                serial.unwrap_or_default(),
                req.atoms,
            )
            .await
        else {
            return StatusCode::CONFLICT.into_response();
        };
        result
    };
    match result {
        Ok(receipts) => (StatusCode::OK, Json(NodeAtomsResponse { receipts })).into_response(),
        Err(err) => device_node_error_response(&err),
    }
}

async fn emergency_stop_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    let Some(hosted) = lookup_session(&state, &id).await else {
        return not_found_response(&id);
    };
    let Ok(retire) = managed::sequence(&headers, "omni-direct-retire") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let result = match hosted.fence.revoke(&headers) {
        Ok(managed::Stop::Generation(g)) => {
            let result = hosted.device.revoke_managed(&g).await;
            if result.is_ok() && hosted.fence.stopped(&g).is_err() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            result
        }
        Ok(managed::Stop::Legacy(mut guard)) => {
            let result = hosted
                .fence
                .direct
                .stop(hosted.device.as_ref(), retire.unwrap_or_default())
                .await;
            guard.confirmed = result.is_ok();
            if guard.confirmed
                && let Some(id) = retire
            {
                return (
                    [("omni-direct-retired", id.to_string())],
                    Json(serde_json::json!({"stopped":true})),
                )
                    .into_response();
            }
            result
        }
        Ok(managed::Stop::Retired) => Ok(()),
        Err(()) => return StatusCode::BAD_REQUEST.into_response(),
    };
    match result {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "stopped": true }))).into_response(),
        Err(err) => device_node_error_response(&err),
    }
}

async fn subscribe_frames_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
    Json(cfg): Json<StreamConfig>,
) -> Response {
    let Some(hosted) = lookup_session(&state, &id).await else {
        return not_found_response(&id);
    };
    let mut frame_rx = match hosted.device.subscribe_frames(cfg).await {
        Ok(rx) => rx,
        Err(err) => return device_node_error_response(&err),
    };

    // Keep disconnect and shutdown observable even while the client is backpressured.
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(2);
    let device = Arc::clone(&hosted.device);
    let mut closed_rx = hosted.closed_tx.subscribe();

    tokio::spawn(async move {
        let observer = frame_rx.clone();
        let send_frames = async {
            let mut last_sent_seq = 0u64;
            while frame_rx
                .wait_for(|pkt| pkt.as_ref().is_some_and(|p| p.frame_seq > last_sent_seq))
                .await
                .is_ok()
            {
                let Ok(permit) = sse_tx.reserve().await else {
                    break;
                };
                // Fetch the newest frame only after obtaining capacity.
                let Some(pkt) = frame_rx.borrow_and_update().clone() else {
                    continue;
                };
                if pkt.frame_seq <= last_sent_seq {
                    continue;
                }
                last_sent_seq = pkt.frame_seq;
                if let Some(ev) = build_frame_sse_event(&device, pkt).await {
                    permit.send(Ok(ev));
                }
            }
        };
        tokio::select! {
            biased;
            _ = closed_rx.wait_for(|closed| *closed) => {}
            _ = omni_cua_runtime::wait_disconnected(&observer) => {}
            _ = sse_tx.closed() => {}
            _ = send_frames => {}
        }
        drop(sse_tx);
        // Also release inputs held by an already acknowledged batch. The
        // client may not see EOF or be able to send /stop for another RTT.
        if observer.has_changed().is_err() {
            let _ = device.emergency_stop().await;
        }
    });

    Sse::new(ReceiverStream::new(sse_rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn build_frame_sse_event(device: &Arc<dyn DeviceNode>, packet: FramePacket) -> Option<Event> {
    let image = device.latest_frame_image(packet.frame_seq).await;
    let (image_mime, image_base64) = match image {
        Some(img) => (
            Some(img.mime_type.to_string()),
            Some(base64::engine::general_purpose::STANDARD.encode(img.bytes.as_ref())),
        ),
        None => (None, None),
    };
    let envelope = NodeFrameEnvelope {
        packet,
        image_mime,
        image_base64,
    };
    let json = serde_json::to_string(&envelope).ok()?;
    Some(Event::default().event("frame").data(json))
}

async fn lookup_session(state: &NodeServerState, id: &str) -> Option<Arc<HostedSession>> {
    let map = state.sessions.read().await;
    map.get(id).filter(|s| !*s.closed_tx.borrow()).cloned()
}

fn not_found_response(id: &str) -> Response {
    node_error_response(
        StatusCode::NOT_FOUND,
        NodeErrorKind::Disconnected,
        AtomErrorCode::DeviceDisconnected,
        format!("remote node session '{id}' not found"),
    )
}

fn node_error_response(
    status: StatusCode,
    kind: NodeErrorKind,
    error_code: AtomErrorCode,
    message: String,
) -> Response {
    (
        status,
        Json(NodeErrorBody {
            kind,
            error_code,
            message,
        }),
    )
        .into_response()
}

fn device_node_error_response(err: &DeviceNodeError) -> Response {
    match err {
        DeviceNodeError::Disconnected { code, message } => node_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            NodeErrorKind::Disconnected,
            *code,
            message.clone(),
        ),
        DeviceNodeError::ActionFailed(ActionExecError::Driver { code, message }) => {
            let status = match code {
                AtomErrorCode::AppNotFound => StatusCode::NOT_FOUND,
                AtomErrorCode::PermissionDenied => StatusCode::FORBIDDEN,
                AtomErrorCode::InvalidCoordinate => StatusCode::BAD_REQUEST,
                AtomErrorCode::UnsupportedOnPlatform => StatusCode::NOT_IMPLEMENTED,
                _ => StatusCode::BAD_GATEWAY,
            };
            node_error_response(status, NodeErrorKind::Driver, *code, message.clone())
        }
        DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped) => node_error_response(
            StatusCode::CONFLICT,
            NodeErrorKind::EmergencyStopped,
            AtomErrorCode::Cancelled,
            "emergency_stop".to_string(),
        ),
        DeviceNodeError::ScanFailed(msg) => node_error_response(
            StatusCode::BAD_GATEWAY,
            NodeErrorKind::ScanFailed,
            AtomErrorCode::InternalError,
            msg.clone(),
        ),
    }
}
