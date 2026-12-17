use crate::config::WireModelConfig;
use crate::device_node::{DeviceNode, DeviceNodeError};
use crate::redact::redact_secrets;
use crate::session_brain::{SessionBrain, TaskRequest};
use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use omni_cua_action::ActionExecError;
use omni_cua_failpoints::failpoints_enabled;
use omni_cua_model::OpenAiCompatibleTransport;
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

/// Honest default factory before native OS backends are plugged in (Wave 2+):
/// never fakes success when no physical/virtual device driver is attached.
#[derive(Debug, Default)]
pub struct HonestUnwiredDeviceFactory;

#[async_trait]
impl DeviceFactory for HonestUnwiredDeviceFactory {
    async fn create_device(
        &self,
        endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        let kind = match endpoint {
            DeviceEndpoint::LocalDesktop => "local_desktop",
            DeviceEndpoint::AndroidScrcpy { .. } => "android_scrcpy",
            DeviceEndpoint::IosWda { .. } => "ios_wda",
        };
        Err(DeviceFactoryError::Unsupported {
            code: AtomErrorCode::UnsupportedOnPlatform,
            message: format!(
                "no native device driver is attached for endpoint '{kind}' in this build"
            ),
        })
    }
}

#[derive(Debug, Deserialize)]
struct CreateSessionRequest {
    endpoint: DeviceEndpoint,
    model: WireModelConfig,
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
    let state = ApiState {
        device_factory,
        sessions: Arc::new(RwLock::new(HashMap::new())),
        next_id: Arc::new(AtomicU64::new(1)),
    };
    Router::new()
        .route("/health", get(health_handler))
        .route("/v1/sessions", post(create_session_handler))
        .route("/v1/sessions/{id}/tasks", post(run_task_handler))
        .route("/v1/sessions/{id}/stop", post(stop_session_handler))
        .route("/v1/sessions/{id}/scan", get(scan_session_handler))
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
    let transport = match OpenAiCompatibleTransport::new(req.model.into()) {
        Ok(t) => Arc::new(t),
        Err(err) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                AtomErrorCode::InternalError,
                redact_secrets(&err.to_string(), &[]),
            );
        }
    };

    let (device, deploy_mode) = match state.device_factory.create_device(&req.endpoint).await {
        Ok(pair) => pair,
        Err(DeviceFactoryError::Unsupported { code, message }) => {
            return error_response(StatusCode::NOT_IMPLEMENTED, code, message);
        }
        Err(DeviceFactoryError::Unavailable { code, message }) => {
            return error_response(StatusCode::SERVICE_UNAVAILABLE, code, message);
        }
    };

    let id_num = state.next_id.fetch_add(1, Ordering::Relaxed);
    let session_id = format!("sess_{id_num:06}");
    let brain = Arc::new(SessionBrain::new(
        session_id.clone(),
        deploy_mode,
        device,
        transport,
    ));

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

async fn run_task_handler(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<TaskRequest>,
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
            format!("session '{id}' already has an active task"),
        );
    };

    let (sse_tx, sse_rx) = mpsc::channel::<SseEvent>(64);
    let (cancel_tx, cancel_rx) = session.create_cancel_channel();
    tokio::spawn(async move {
        let _guard = task_slot;
        session.run_task(req, sse_tx, cancel_rx).await;
    });

    let stream = CancelOnDropStream {
        inner: ReceiverStream::new(sse_rx),
        cancel_tx,
        completed: false,
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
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

async fn scan_session_handler(State(state): State<ApiState>, Path(id): Path<String>) -> Response {
    let Some(session) = lookup_session(&state, &id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            AtomErrorCode::InternalError,
            format!("session '{id}' not found"),
        );
    };
    let req = ScanRequest {
        include_installed_apps: true,
        app_query: None,
    };
    match session.scan(req).await {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(err) => device_error_response(&err),
    }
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
    if req.atoms.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            AtomErrorCode::InternalError,
            "atoms batch must not be empty".to_string(),
        );
    }
    for atom in &req.atoms {
        if let AtomOp::PointerMove { x, y, .. } = atom
            && (NormalizedCoord::new(*x).is_err() || NormalizedCoord::new(*y).is_err())
        {
            return error_response(
                StatusCode::BAD_REQUEST,
                AtomErrorCode::InvalidCoordinate,
                "pointer_move coordinates must be finite values in [0.0, 1.0]".to_string(),
            );
        }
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
