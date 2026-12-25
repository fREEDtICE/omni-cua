//! Standalone remote `DeviceNode` server crate (`docs/01-architecture-design.md` §2.2).
//!
//! Hosts any `DeviceFactory` (defaulting to `NativeDesktopDeviceFactory`) behind the canonical
//! `/node/v1` HTTP + SSE boundary consumed by `omni_cua_runtime::RemoteDeviceNode`.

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
    device: Arc<dyn DeviceNode>,
    closed_tx: watch::Sender<bool>,
}

#[derive(Clone)]
struct NodeServerState {
    device_factory: Arc<dyn DeviceFactory>,
    sessions: Arc<RwLock<HashMap<String, Arc<HostedSession>>>>,
    shutting_down: Arc<AtomicBool>,
    next_id: Arc<AtomicU64>,
}

/// Builds the Axum HTTP + SSE router exposing the `/node/v1` remote `DeviceNode` boundary.
pub fn build_node_router(device_factory: Arc<dyn DeviceFactory>) -> Router {
    let state = NodeServerState {
        device_factory,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        shutting_down: Arc::new(AtomicBool::new(false)),
        next_id: Arc::new(AtomicU64::new(1)),
    };
    build_node_router_with_state(state)
}

fn build_node_router_with_state(state: NodeServerState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/node/v1/sessions", post(create_session_handler))
        .route("/node/v1/sessions/{id}", delete(delete_session_handler))
        .route("/node/v1/sessions/{id}/scan", post(scan_handler))
        .route(
            "/node/v1/sessions/{id}/displays",
            get(list_displays_handler),
        )
        .route(
            "/node/v1/sessions/{id}/display",
            post(select_display_handler),
        )
        .route(
            "/node/v1/sessions/{id}/locate-display",
            post(locate_display_handler),
        )
        .route("/node/v1/sessions/{id}/atoms", post(execute_atoms_handler))
        .route("/node/v1/sessions/{id}/stop", post(emergency_stop_handler))
        .route(
            "/node/v1/sessions/{id}/frames",
            post(subscribe_frames_handler),
        )
        .with_state(state)
}

/// Starts the standalone `omni-cua-node-server` TCP listener with `NativeDesktopDeviceFactory`.
pub async fn serve(bind_addr: &str) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    println!("omni-cua-node-server listening on http://{local_addr}");
    let _ = std::io::stdout().flush();

    serve_with_shutdown(listener, Arc::new(NativeDesktopDeviceFactory), async {
        let _ = tokio::signal::ctrl_c().await;
    })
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
    let state = NodeServerState {
        device_factory,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        shutting_down: Arc::new(AtomicBool::new(false)),
        next_id: Arc::new(AtomicU64::new(1)),
    };
    let cleanup_sessions = Arc::clone(&state.sessions);
    let cleanup_flag = Arc::clone(&state.shutting_down);
    let (drain_done_tx, mut drain_done_rx) = watch::channel(false);
    let app = build_node_router_with_state(state);

    let mut serve_fut = std::pin::pin!(std::future::IntoFuture::into_future(
        axum::serve(listener, app).with_graceful_shutdown(async move {
            shutdown.await;
            let remaining: Vec<Arc<HostedSession>> = {
                let mut map = cleanup_sessions.write().await;
                cleanup_flag.store(true, Ordering::SeqCst);
                map.drain().map(|(_, s)| s).collect()
            };
            for session in remaining {
                let _ = session.closed_tx.send(true);
                session.device.shutdown().await;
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

    (
        StatusCode::CREATED,
        Json(NodeCreateSessionResponse { node_session_id }),
    )
        .into_response()
}

async fn delete_session_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
) -> Response {
    let removed = {
        let mut map = state.sessions.write().await;
        map.remove(&id)
    };
    let Some(hosted) = removed else {
        return not_found_response(&id);
    };
    let _ = hosted.closed_tx.send(true);
    hosted.device.shutdown().await;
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

async fn execute_atoms_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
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
    let execution = hosted.device.execute_atoms(req.atoms);
    // Poll the actual device first. A pending batch loses its RPC before the
    // response, dropping the same future as a disconnected caller would.
    #[cfg(feature = "failpoints")]
    let execution = async {
        tokio::select! {
            biased;
            result = execution => result,
            message = async {
                match omni_cua_failpoints::omni_fail_point_return!(
                    "runtime::remote::rpc_disconnect_mid_batch", "in-flight RPC disconnected"
                ) {
                    Some(message) => message,
                    None => std::future::pending().await,
                }
            } => Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message,
            }),
        }
    };
    match execution.await {
        Ok(receipts) => (StatusCode::OK, Json(NodeAtomsResponse { receipts })).into_response(),
        Err(err) => device_node_error_response(&err),
    }
}

async fn emergency_stop_handler(
    State(state): State<NodeServerState>,
    Path(id): Path<String>,
) -> Response {
    let Some(hosted) = lookup_session(&state, &id).await else {
        return not_found_response(&id);
    };
    match hosted.device.emergency_stop().await {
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

    // Bounded 2-slot channel preserves LatestFrame drop-stale semantics under backpressure while
    // watching `closed_rx` during permit reservation so server shutdown can never deadlock.
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(2);
    let device = Arc::clone(&hosted.device);
    let mut closed_rx = hosted.closed_tx.subscribe();

    tokio::spawn(async move {
        let mut last_sent_seq = 0u64;
        loop {
            if *closed_rx.borrow() {
                break;
            }
            let has_newer = frame_rx
                .borrow()
                .as_ref()
                .is_some_and(|p| p.frame_seq > last_sent_seq);
            if !has_newer {
                tokio::select! {
                    biased;
                    _ = sse_tx.closed() => break,
                    changed = closed_rx.changed() => {
                        if changed.is_err() || *closed_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    res = frame_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                    }
                }
            }
            if *closed_rx.borrow() {
                break;
            }
            let permit = tokio::select! {
                biased;
                changed = closed_rx.changed() => {
                    if changed.is_err() || *closed_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = sse_tx.reserve() => match res {
                    Ok(p) => p,
                    Err(_) => break,
                }
            };
            let latest_pkt = frame_rx.borrow_and_update().clone();
            let Some(pkt) = latest_pkt else {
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
    map.get(id).cloned()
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
