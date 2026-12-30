use crate::config::WireModelConfig;
use crate::device_node::{DeviceNode, DeviceNodeError};
use crate::remote_node::{RemoteDeviceNode, validate_remote_node_url};
use crate::session_brain::{Limits, SessionBrain, Submission};
use crate::steer::{SteerError, SteerRequest};
use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use omni_cua_action::ActionExecError;
use omni_cua_failpoints::failpoints_enabled;
use omni_cua_model::redact_secrets;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, DeployMode, DeviceEndpoint, NormalizedCoord, PROTOCOL_VERSION,
    ScanRequest, SseEvent,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use thiserror::Error;
use tokio::sync::{RwLock, mpsc, watch};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;

/// Error returned when attaching a `DeviceNode` for a requested `DeviceEndpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DeviceFactoryError {
    #[error("{message}")]
    Unsupported {
        code: AtomErrorCode,
        message: String,
    },
    #[error("{message}")]
    PermissionDenied {
        code: AtomErrorCode,
        message: String,
    },
    #[error("{message}")]
    Unavailable {
        code: AtomErrorCode,
        message: String,
    },
}

/// Pluggable factory attaching a `DeviceNode` for each `POST /v1/sessions` request.
#[async_trait]
pub trait DeviceFactory: Send + Sync {
    async fn create_device(
        &self,
        endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError>;
}

/// Default desktop device factory: binds native macOS `ScreenCaptureKit` + `MacosSystemScanner` +
/// `MacosActionDriver` for `DeviceEndpoint::LocalDesktop` on macOS, and honestly reports
/// `501 UNSUPPORTED_ON_PLATFORM` for not-yet-wired OSes or mobile endpoints (never fakes success).
#[derive(Debug, Default)]
pub struct NativeDesktopDeviceFactory;

#[async_trait]
impl DeviceFactory for NativeDesktopDeviceFactory {
    async fn create_device(
        &self,
        endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        match endpoint {
            #[cfg(target_os = "macos")]
            DeviceEndpoint::LocalDesktop => create_macos_local_desktop().await,
            #[cfg(not(target_os = "macos"))]
            DeviceEndpoint::LocalDesktop => Err(DeviceFactoryError::Unsupported {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: "no native device driver is attached for endpoint 'local_desktop' on this OS yet"
                    .to_string(),
            }),
            DeviceEndpoint::AndroidScrcpy { .. } => Err(DeviceFactoryError::Unsupported {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: "no native device driver is attached for endpoint 'android_scrcpy' in this build"
                    .to_string(),
            }),
            DeviceEndpoint::IosWda { .. } => Err(DeviceFactoryError::Unsupported {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: "no native device driver is attached for endpoint 'ios_wda' in this build"
                    .to_string(),
            }),
        }
    }
}

#[cfg(target_os = "macos")]
async fn create_macos_local_desktop()
-> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
    use crate::device_node::LocalDeviceNode;
    use omni_cua_action::{MacosActionDriver, MacosSystemScanner};
    use omni_cua_capture::{CaptureError, FrameEncoding, MacosScreenCapture};
    use omni_cua_protocol::StreamConfig;

    if !MacosScreenCapture::is_screen_capture_authorized() {
        return Err(DeviceFactoryError::PermissionDenied {
            code: AtomErrorCode::PermissionDenied,
            message: "macOS Screen Recording permission is required \
                      (System Settings -> Privacy & Security -> Screen & System Audio Recording)"
                .to_string(),
        });
    }

    let scanner = Arc::new(MacosSystemScanner::new());
    let displays = scanner
        .list_displays()
        .map_err(|err| DeviceFactoryError::Unavailable {
            code: AtomErrorCode::DeviceDisconnected,
            message: err.to_string(),
        })?;
    let primary_display = displays
        .iter()
        .find(|d| d.origin == [0, 0])
        .cloned()
        .or_else(|| displays.into_iter().next())
        .ok_or_else(|| DeviceFactoryError::Unavailable {
            code: AtomErrorCode::DeviceDisconnected,
            message: "no active macOS display available".to_string(),
        })?;
    let initial_display_id = primary_display
        .id
        .as_deref()
        .and_then(|raw| raw.parse::<u32>().ok());
    let driver = Arc::new(MacosActionDriver::new(primary_display).map_err(|err| {
        DeviceFactoryError::Unavailable {
            code: AtomErrorCode::InternalError,
            message: err.to_string(),
        }
    })?);

    let (mut node, slot) = LocalDeviceNode::new(Arc::clone(&scanner), Arc::clone(&driver));
    node.identity = tokio::task::spawn_blocking(|| {
        std::env::home_dir().and_then(|home| crate::runtime::desktop_identity(&home).ok())
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    let encoding = FrameEncoding::from_env();
    let capture = tokio::task::spawn_blocking(move || {
        MacosScreenCapture::start_for_display_with_encoding(
            slot,
            StreamConfig::default(),
            encoding,
            initial_display_id,
        )
    })
    .await
    .map_err(|err| DeviceFactoryError::Unavailable {
        code: AtomErrorCode::InternalError,
        message: format!("capture startup task failed: {err}"),
    })?
    .map_err(|err| match err {
        CaptureError::PermissionDenied(msg) => DeviceFactoryError::PermissionDenied {
            code: AtomErrorCode::PermissionDenied,
            message: msg,
        },
        other => DeviceFactoryError::Unavailable {
            code: AtomErrorCode::DeviceDisconnected,
            message: other.to_string(),
        },
    })?;
    let controller = Arc::new(crate::display_switch::MacosLocalDisplayController::new(
        scanner, driver, capture,
    ));
    node.attach_display_controller(controller);
    Ok((Arc::new(node), DeployMode::Local))
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct CreateSessionRequest {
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
struct SelectDisplayRequest {
    display_id: String,
}

#[derive(Debug, Serialize)]
struct CreateSessionResponse {
    session_id: String,
    deploy_mode: DeployMode,
}

#[derive(Debug, Deserialize)]
struct ExecuteAtomsRequest {
    atoms: Vec<AtomOp>,
}

#[derive(Debug, Serialize)]
struct ApiErrorBody {
    error_code: AtomErrorCode,
    message: String,
}

#[derive(Clone)]
struct ApiState {
    device_factory: Arc<dyn DeviceFactory>,
    sessions: Arc<RwLock<HashMap<String, Arc<SessionBrain>>>>,
    next_id: Arc<AtomicU64>,
}

struct CancelOnDropStream {
    inner: ReceiverStream<SseEvent>,
    cancel_tx: watch::Sender<bool>,
    completed: bool,
}

impl Stream for CancelOnDropStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(ev)) => {
                if ev.is_terminal() {
                    self.completed = true;
                }
                let event_name = sse_event_name(&ev);
                let data = serde_json::to_string(&ev).unwrap_or_else(|_| {
                    r#"{"event":"task_failed","reason":"serialization error","total_steps":0,"total_elapsed_ms":0}"#
                        .to_string()
                });
                Poll::Ready(Some(Ok(Event::default().event(event_name).data(data))))
            }
            Poll::Ready(None) => {
                self.completed = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for CancelOnDropStream {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self.cancel_tx.send(true);
        }
    }
}

/// Builds the Axum HTTP + SSE router exposing `docs/01-architecture-design.md` §8.1 endpoints.
pub fn build_router(device_factory: Arc<dyn DeviceFactory>) -> Router {
    crate::archive::startup();
    let state = ApiState {
        device_factory,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        next_id: Arc::new(AtomicU64::new(1)),
    };
    Router::new()
        .route("/health", get(health_handler))
        .route("/v1/sessions", post(create_session_handler))
        .route("/v1/sessions/{id}", delete(delete_session_handler))
        .route("/v1/sessions/{id}/tasks", post(run_task_handler))
        .route("/v1/sessions/{id}/steer", post(steer_session_handler))
        .route("/v1/sessions/{id}/stop", post(stop_session_handler))
        .route("/v1/sessions/{id}/status", get(status_session_handler))
        .route(
            "/v1/sessions/{id}/scan",
            get(scan_session_handler).post(scan_with_request),
        )
        .route("/v1/sessions/{id}/displays", get(list_displays_handler))
        .route(
            "/v1/sessions/{id}/locate-display",
            post(locate_display_handler),
        )
        .route("/v1/sessions/{id}/display", post(select_display_handler))
        .route("/v1/sessions/{id}/atoms", post(execute_atoms_handler))
        .with_state(state)
}

async fn health_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "binary": "omni-cua",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        "atom_primitive_count": AtomOp::PRIMITIVE_COUNT,
        "failpoints_enabled": failpoints_enabled(),
    }))
}

async fn create_session_handler(
    State(state): State<ApiState>,
    Json(req): Json<CreateSessionRequest>,
) -> Response {
    let transport = match req.model.into_transport() {
        Ok(t) => Arc::new(t),
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                AtomErrorCode::InternalError,
                redact_secrets(&err.to_string(), &[]),
            );
        }
    };

    let device_res = match (req.remote_node_url, req.endpoint) {
        (Some(raw_url), maybe_ep) => {
            let valid_url = match validate_remote_node_url(&raw_url) {
                Ok(u) => u,
                Err(msg) => {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        AtomErrorCode::InternalError,
                        msg,
                    );
                }
            };
            let ep = maybe_ep.unwrap_or(DeviceEndpoint::LocalDesktop);
            RemoteDeviceNode::connect(&valid_url, &ep)
                .await
                .map(|node| (Arc::new(node) as Arc<dyn DeviceNode>, DeployMode::Remote))
        }
        (None, Some(ep)) => state.device_factory.create_device(&ep).await,
        (None, None) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                AtomErrorCode::InternalError,
                "either 'endpoint' or 'remote_node_url' must be provided".to_string(),
            );
        }
    };

    let (device, deploy_mode) = match device_res {
        Ok(pair) => pair,
        Err(DeviceFactoryError::Unsupported { code, message }) => {
            return error_response(StatusCode::NOT_IMPLEMENTED, code, message);
        }
        Err(DeviceFactoryError::PermissionDenied { code, message }) => {
            return error_response(StatusCode::FORBIDDEN, code, message);
        }
        Err(DeviceFactoryError::Unavailable { code, message }) => {
            return error_response(StatusCode::SERVICE_UNAVAILABLE, code, message);
        }
    };

    if let Some(display_id) = req.display_id.as_deref()
        && let Err(err) = device.select_display(display_id).await
    {
        device.shutdown().await;
        return device_error_response(&err);
    }

    let id_num = state.next_id.fetch_add(1, Ordering::Relaxed);
    let session_id = format!("sess_{id_num:06}");
    let mut brain = SessionBrain::new(session_id.clone(), deploy_mode, device.clone(), transport)
        .with_auto_follow_display(req.auto_follow_display);
    if let Some(path) = std::env::var_os("OMNI_CUA_MODELS") {
        brain = match brain.with_role_models(std::path::Path::new(&path)) {
            Ok(brain) => brain,
            Err(e) => {
                device.shutdown().await;
                return error_response(
                    StatusCode::BAD_REQUEST,
                    AtomErrorCode::InternalError,
                    e.into(),
                );
            }
        };
    }
    let brain = Arc::new(brain);

    {
        let mut map = state.sessions.write().await;
        map.insert(session_id.clone(), brain);
    }

    (
        StatusCode::CREATED,
        Json(CreateSessionResponse {
            session_id,
            deploy_mode,
        }),
    )
        .into_response()
}

async fn delete_session_handler(State(state): State<ApiState>, Path(id): Path<String>) -> Response {
    let removed = {
        let mut map = state.sessions.write().await;
        map.remove(&id)
    };
    let Some(session) = removed else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    // Tear down active tasks and resident capture streams off the Tokio worker thread BEFORE
    // returning 200 OK so concurrent `Arc<SessionBrain>` holders never block async workers on drop.
    session.shutdown().await;
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "deleted": true,
            "session_id": id,
        })),
    )
        .into_response()
}

async fn run_task_handler(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<Submission>,
) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    let (sse_tx, sse_rx) = mpsc::channel::<SseEvent>(64);
    let Some((cancel_tx, _task_handle)) = session.try_spawn_task(req, sse_tx) else {
        return error_response(
            StatusCode::CONFLICT,
            AtomErrorCode::InternalError,
            format!("session '{id}' already has an active task"),
        );
    };

    let stream = CancelOnDropStream {
        inner: ReceiverStream::new(sse_rx),
        cancel_tx,
        completed: false,
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[derive(Deserialize)]
struct WireSteer {
    #[serde(flatten)]
    instruction: SteerRequest,
    #[serde(default)]
    limits: Limits,
}

async fn steer_session_handler(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<WireSteer>,
) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    match session.steer_request(req.instruction, req.limits.timeout_ms.map(Into::into)) {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(err @ SteerError::EmptyInstruction) => error_response(
            StatusCode::BAD_REQUEST,
            AtomErrorCode::InternalError,
            err.to_string(),
        ),
        Err(err @ (SteerError::NoActiveTask | SteerError::SessionClosed)) => error_response(
            StatusCode::CONFLICT,
            AtomErrorCode::InternalError,
            err.to_string(),
        ),
    }
}

async fn stop_session_handler(State(state): State<ApiState>, Path(id): Path<String>) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    match session.stop().await {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "stopped": true,
                "session_id": session.session_id(),
                "deploy_mode": session.deploy_mode(),
            })),
        )
            .into_response(),
        Err(err) => device_error_response(&err),
    }
}

async fn status_session_handler(State(state): State<ApiState>, Path(id): Path<String>) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    (StatusCode::OK, Json(session.status())).into_response()
}

async fn scan_session_handler(State(state): State<ApiState>, Path(id): Path<String>) -> Response {
    scan_with_request(
        State(state),
        Path(id),
        Json(ScanRequest {
            include_installed_apps: true,
            app_query: None,
        }),
    )
    .await
}

async fn scan_with_request(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<ScanRequest>,
) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    match session.scan(req).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => device_error_response(&err),
    }
}

async fn list_displays_handler(State(state): State<ApiState>, Path(id): Path<String>) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    match session.list_displays().await {
        Ok(displays) => (
            StatusCode::OK,
            Json(serde_json::json!({ "displays": displays })),
        )
            .into_response(),
        Err(err) => device_error_response(&err),
    }
}

async fn locate_display_handler(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<crate::NodeLocateDisplayRequest>,
) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    let app_id = req.app_id.as_deref().unwrap_or_default();
    if let Err(reason) = crate::commands::validate_app_id(app_id) {
        return error_response(
            StatusCode::BAD_REQUEST,
            AtomErrorCode::InternalError,
            reason.to_owned(),
        );
    }
    match session.locate_app_display(app_id).await {
        Ok(display_id) => Json(crate::NodeLocateDisplayResponse { display_id }).into_response(),
        Err(err) => device_error_response(&err),
    }
}

async fn select_display_handler(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<SelectDisplayRequest>,
) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    let Some(task_slot) = session.try_acquire_task_slot() else {
        return error_response(
            StatusCode::CONFLICT,
            AtomErrorCode::InternalError,
            format!("session '{id}' has an active task; stop it before switching displays"),
        );
    };
    match session
        .switch_display(&req.display_id, Some(task_slot))
        .await
    {
        Ok(display) => (
            StatusCode::OK,
            Json(serde_json::json!({ "display": display })),
        )
            .into_response(),
        Err(err) => device_error_response(&err),
    }
}

/// Validates an incoming `AtomOp` batch shared by both HTTP runtime and remote node server.
pub fn validate_atoms_batch(atoms: &[AtomOp]) -> Result<(), (AtomErrorCode, &'static str)> {
    if atoms.is_empty() {
        return Err((
            AtomErrorCode::InternalError,
            "atoms batch must not be empty",
        ));
    }
    for atom in atoms {
        if let AtomOp::PointerMove { x, y, .. } = atom
            && (NormalizedCoord::new(*x).is_err() || NormalizedCoord::new(*y).is_err())
        {
            return Err((
                AtomErrorCode::InvalidCoordinate,
                "pointer_move coordinates must be finite values in [0.0, 1.0]",
            ));
        }
    }
    Ok(())
}

async fn execute_atoms_handler(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<ExecuteAtomsRequest>,
) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    if let Err((code, msg)) = validate_atoms_batch(&req.atoms) {
        return error_response(StatusCode::BAD_REQUEST, code, msg.to_string());
    }
    match session.execute_atoms(req.atoms).await {
        Ok(receipts) => (
            StatusCode::OK,
            Json(serde_json::json!({ "receipts": receipts })),
        )
            .into_response(),
        Err(err) => device_error_response(&err),
    }
}

async fn lookup_session(state: &ApiState, id: &str) -> Option<Arc<SessionBrain>> {
    let map = state.sessions.read().await;
    map.get(id).cloned()
}

fn error_response(status: StatusCode, error_code: AtomErrorCode, message: String) -> Response {
    (
        status,
        Json(ApiErrorBody {
            error_code,
            message,
        }),
    )
        .into_response()
}

fn device_error_response(err: &DeviceNodeError) -> Response {
    match err {
        DeviceNodeError::Disconnected { code, message } => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, *code, message.clone())
        }
        DeviceNodeError::ActionFailed(ActionExecError::Driver { code, message }) => {
            let status = match code {
                AtomErrorCode::AppNotFound => StatusCode::NOT_FOUND,
                AtomErrorCode::Cancelled => StatusCode::CONFLICT,
                AtomErrorCode::PermissionDenied => StatusCode::FORBIDDEN,
                AtomErrorCode::InvalidCoordinate => StatusCode::BAD_REQUEST,
                AtomErrorCode::UnsupportedOnPlatform => StatusCode::NOT_IMPLEMENTED,
                _ => StatusCode::BAD_GATEWAY,
            };
            error_response(status, *code, message.clone())
        }
        DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped) => error_response(
            StatusCode::CONFLICT,
            AtomErrorCode::Cancelled,
            "emergency_stop".to_string(),
        ),
        DeviceNodeError::ScanFailed(msg) => error_response(
            StatusCode::BAD_GATEWAY,
            AtomErrorCode::InternalError,
            msg.clone(),
        ),
    }
}

fn sse_event_name(event: &SseEvent) -> &'static str {
    match event {
        SseEvent::SessionReady { .. } => "session_ready",
        SseEvent::FrameDelta { .. } => "frame_delta",
        SseEvent::ActionPlanned { .. } => "action_planned",
        SseEvent::ActionExecuted { .. } => "action_executed",
        SseEvent::UsageUpdate { .. } => "usage_update",
        SseEvent::TaskCompleted { .. } => "task_completed",
        SseEvent::TaskFailed { .. } => "task_failed",
        SseEvent::TaskCancelled { .. } => "task_cancelled",
        SseEvent::TaskStagnated { .. } => "task_stagnated",
    }
}
