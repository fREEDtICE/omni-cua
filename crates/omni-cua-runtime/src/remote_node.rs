//! Remote `DeviceNode` client and canonical `/node/v1` wire types (`docs/01` §2.2).
//!
//! Enables zero-code dual-mode deployment: `SessionBrain` talks to `RemoteDeviceNode` through
//! the exact same `DeviceNode` trait as in-process `LocalDeviceNode`, transmitting atom batches
//! in a single HTTP RTT and streaming frames + encoded PNGs over SSE (`rustls`).

mod direct;
use crate::device_node::{DeviceNode, DeviceNodeError, FrameReceiver};
use crate::http_server::DeviceFactoryError;
use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use omni_cua_action::ActionExecError;
use omni_cua_capture::{CapturedFrame, EncodedFrameImage, LatestFrameImageReader, LatestFrameSlot};
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_model::redact_secrets;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, AtomReceipt, DeviceEndpoint, DisplayInfo, FramePacket, ScanRequest,
    ScanResult, StreamConfig,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const ATOMS_TIMEOUT: Duration = Duration::from_secs(120);
// Bounded strictly below the E2E-15 2s remote-disconnect fail-fast SLA (Windows loopback TCP SYN
// retries to a closed port take ~2.05s, and blackholed hosts never RST), while leaving >15x margin
// over the <50ms E2E-13 emergency-stop target on healthy links.
const STOP_TIMEOUT: Duration = Duration::from_millis(800);
const MAX_SSE_LINE_BYTES: usize = 32 * 1024 * 1024;

/// Request body for `POST /node/v1/sessions` on `omni-cua-node-server`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCreateSessionRequest {
    pub endpoint: DeviceEndpoint,
}

/// Response body for `POST /node/v1/sessions` on `omni-cua-node-server`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCreateSessionResponse {
    pub node_session_id: String,
}

/// Request body for `POST /node/v1/sessions/{id}/atoms`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeAtomsRequest {
    pub atoms: Vec<AtomOp>,
}

/// Response body for `POST /node/v1/sessions/{id}/atoms`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeAtomsResponse {
    pub receipts: Vec<AtomReceipt>,
}

/// Response body for `GET /node/v1/sessions/{id}/displays`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeDisplaysResponse {
    pub displays: Vec<DisplayInfo>,
}

/// Request body for `POST /node/v1/sessions/{id}/display`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeDisplaySelectRequest {
    pub display_id: String,
}

/// Request body for `POST /node/v1/sessions/{id}/locate-display`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeLocateDisplayRequest {
    #[serde(default)]
    pub app_id: Option<String>,
}

/// Response body for `POST /node/v1/sessions/{id}/locate-display`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeLocateDisplayResponse {
    #[serde(default)]
    pub display_id: Option<String>,
}

/// SSE `event: frame` payload emitted by `POST /node/v1/sessions/{id}/frames`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeFrameEnvelope {
    pub packet: FramePacket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_base64: Option<String>,
}

/// Discriminator preserving exact `DeviceNodeError` / `DeviceFactoryError` semantics over HTTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeErrorKind {
    Unsupported,
    PermissionDenied,
    Disconnected,
    Driver,
    EmergencyStopped,
    ScanFailed,
    Internal,
}

/// Structured error envelope returned by `omni-cua-node-server`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeErrorBody {
    pub kind: NodeErrorKind,
    pub error_code: AtomErrorCode,
    pub message: String,
}

/// Validates and normalizes a `remote_node_url` (`http://` or `https://`, non-empty host,
/// no embedded credentials or control characters).
pub fn validate_remote_node_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("remote_node_url must not be empty".to_string());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "remote_node_url must not contain whitespace or control characters".to_string(),
        );
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| "remote_node_url must use http:// or https:// scheme".to_string())?;
    if rest.contains('?') || rest.contains('#') {
        return Err("remote_node_url must not contain query or fragment components".to_string());
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.starts_with(':') {
        return Err("remote_node_url must include a valid host".to_string());
    }
    if authority.contains('@') {
        return Err("remote_node_url must not embed inline credentials".to_string());
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn canonical_mime_type(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("image/png"),
        "image/jpeg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

/// Remote `DeviceNode` client communicating with a standalone `omni-cua-node-server` over
/// pure-Rust (`rustls`) HTTP + SSE.
pub struct RemoteDeviceNode {
    base_url: String,
    identity: String,
    managed: bool,
    direct: Arc<direct::Pending>,
    node_session_id: String,
    client: reqwest::Client,
    runtime_handle: Option<tokio::runtime::Handle>,
    image_reader: Mutex<Option<LatestFrameImageReader>>,
    pump_handles: Mutex<Vec<tokio::task::AbortHandle>>,
    shutdown_done: AtomicBool,
}

impl std::fmt::Debug for RemoteDeviceNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteDeviceNode")
            .field("base_url", &self.base_url)
            .field("node_session_id", &self.node_session_id)
            .finish()
    }
}

impl Drop for RemoteDeviceNode {
    fn drop(&mut self) {
        self.abort_frame_pumps();
        // Best-effort remote session release if dropped on cancellation/early-return without
        // explicit `shutdown().await`, preventing orphaned remote capture streams.
        if !self.shutdown_done.swap(true, Ordering::SeqCst)
            && let Some(handle) = tokio::runtime::Handle::try_current()
                .ok()
                .or_else(|| self.runtime_handle.clone())
        {
            let client = self.client.clone();
            let delete_url = self.session_url("");
            handle.spawn(async move {
                let _ = client.delete(delete_url).timeout(STOP_TIMEOUT).send().await;
            });
        }
    }
}

impl RemoteDeviceNode {
    /// Connects to a remote `omni-cua-node-server` and attaches `endpoint` as a remote session.
    pub async fn connect(
        base_url: &str,
        endpoint: &DeviceEndpoint,
    ) -> Result<Self, DeviceFactoryError> {
        let normalized =
            validate_remote_node_url(base_url).map_err(|msg| DeviceFactoryError::Unavailable {
                code: AtomErrorCode::InternalError,
                message: msg,
            })?;
        // Never set a global body timeout on `client` because SSE `/frames` is long-lived;
        // every unary control request sets its own per-request timeout instead.
        let client = omni_cua_model::http_transport::webpki_client_builder()
            .map_err(|err| DeviceFactoryError::Unavailable {
                code: AtomErrorCode::InternalError,
                message: format!("failed configuring remote node TLS: {err}"),
            })?
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|err| DeviceFactoryError::Unavailable {
                code: AtomErrorCode::InternalError,
                message: format!("failed creating remote node HTTP client: {err}"),
            })?;

        let url = format!("{normalized}/node/v1/sessions");
        let resp = client
            .post(&url)
            .timeout(SCAN_TIMEOUT)
            .json(&NodeCreateSessionRequest {
                endpoint: endpoint.clone(),
            })
            .send()
            .await
            .map_err(|err| DeviceFactoryError::Unavailable {
                code: AtomErrorCode::DeviceDisconnected,
                message: redact_secrets(
                    &format!("failed connecting to remote node '{normalized}': {err}"),
                    &[],
                ),
            })?;

        let status = resp.status();
        if !status.is_success() {
            return Err(parse_factory_error(status, resp).await);
        }

        // Addresses and session IDs are routing information only.
        let identity = negotiated_key(resp.headers()).unwrap_or_default();
        let managed = !identity.is_empty()
            && resp
                .headers()
                .get("omni-managed-input")
                .is_some_and(|h| h == "2");
        let created: NodeCreateSessionResponse =
            resp.json()
                .await
                .map_err(|err| DeviceFactoryError::Unavailable {
                    code: AtomErrorCode::DeviceDisconnected,
                    message: format!("malformed remote node session response: {err}"),
                })?;

        Ok(Self {
            base_url: normalized,
            identity,
            managed,
            direct: Default::default(),
            node_session_id: created.node_session_id,
            client,
            runtime_handle: tokio::runtime::Handle::try_current().ok(),
            image_reader: Mutex::new(None),
            pump_handles: Mutex::new(Vec::new()),
            shutdown_done: AtomicBool::new(false),
        })
    }

    fn session_url(&self, suffix: &str) -> String {
        format!(
            "{}/node/v1/sessions/{}{}",
            self.base_url, self.node_session_id, suffix
        )
    }

    async fn send_atoms(
        &self,
        managed: Option<(&str, &str)>,
        batch: Vec<AtomOp>,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        if let Some(reason) = omni_fail_point_return!(
            "remote::node::disconnect",
            "simulated remote node disconnect during execute_atoms"
        ) {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: reason,
            });
        }

        let mut req = self.client.post(self.session_url("/atoms"));
        if let Some((generation, operation)) = managed {
            req = req
                .header("omni-generation", generation)
                .header("omni-operation", operation);
        }
        let req = req
            .timeout(ATOMS_TIMEOUT)
            .json(&NodeAtomsRequest { atoms: batch });
        if crate::session_brain::direct::cancelled() {
            return Err(omni_cua_action::ActionExecError::EmergencyStopped.into());
        }
        let resp = if managed.is_none() && crate::session_brain::direct::mcp_input() {
            self.send_direct(req).await?
        } else {
            req.send()
                .await
                .map_err(|err| disconnected_err("execute_atoms", &err))?
        };
        let status = resp.status();
        if !status.is_success() {
            return Err(parse_node_error(status, resp).await);
        }
        let body: NodeAtomsResponse =
            resp.json()
                .await
                .map_err(|err| DeviceNodeError::Disconnected {
                    code: AtomErrorCode::DeviceDisconnected,
                    message: format!("malformed remote atoms response: {err}"),
                })?;
        Ok(body.receipts)
    }

    async fn send_stop(&self, generation: Option<&str>) -> Result<(), DeviceNodeError> {
        let mut req = self.client.post(self.session_url("/stop"));
        if let Some(generation) = generation {
            req = req.header("omni-generation", generation);
        }
        let resp = req
            .timeout(STOP_TIMEOUT)
            .send()
            .await
            .map_err(|err| disconnected_err("emergency_stop", &err))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(parse_node_error(status, resp).await);
        }
        let ack = resp
            .json::<serde_json::Value>()
            .await
            .map_err(|err| disconnected_err("emergency_stop acknowledgment", &err))?;
        if ack["stopped"] != true {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "remote emergency_stop was not acknowledged".into(),
            });
        }
        Ok(())
    }

    fn abort_frame_pumps(&self) {
        let mut handles = match self.pump_handles.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for handle in handles.drain(..) {
            handle.abort();
        }
    }
}

#[async_trait]
impl DeviceNode for RemoteDeviceNode {
    async fn subscribe_frames(&self, cfg: StreamConfig) -> Result<FrameReceiver, DeviceNodeError> {
        crate::device_node::validate_frame_thresholds(&cfg)?;
        if self.shutdown_done.load(Ordering::SeqCst) {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "remote device node already shut down".to_string(),
            });
        }
        if let Some(reason) = omni_fail_point_return!(
            "remote::node::disconnect",
            "simulated remote node disconnect during subscribe_frames"
        ) {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: reason,
            });
        }

        let resp = self
            .client
            .post(self.session_url("/frames"))
            .json(&cfg)
            .send()
            .await
            .map_err(|err| disconnected_err("subscribe_frames", &err))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(parse_node_error(status, resp).await);
        }

        self.abort_frame_pumps();
        let (slot, rx) = LatestFrameSlot::new();
        {
            let mut reader_guard = match self.image_reader.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *reader_guard = Some(slot.image_reader());
        }

        let handle = tokio::spawn(async move {
            pump_remote_frame_sse(resp, slot).await;
        });
        {
            let mut handles = match self.pump_handles.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            handles.push(handle.abort_handle());
        }
        if self.shutdown_done.load(Ordering::SeqCst) {
            self.abort_frame_pumps();
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: "remote device node shut down during subscribe_frames".to_string(),
            });
        }

        Ok(rx)
    }

    async fn latest_frame_image(&self, frame_seq: u64) -> Option<EncodedFrameImage> {
        let reader = {
            let guard = match self.image_reader.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.clone()
        };
        reader.and_then(|r| r.image_for_seq(frame_seq))
    }

    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        if let Some(reason) = omni_fail_point_return!(
            "remote::node::disconnect",
            "simulated remote node disconnect during scan"
        ) {
            return Err(DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: reason,
            });
        }

        let resp = self
            .client
            .post(self.session_url("/scan"))
            .timeout(SCAN_TIMEOUT)
            .json(&req)
            .send()
            .await
            .map_err(|err| disconnected_err("scan", &err))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(parse_node_error(status, resp).await);
        }
        resp.json::<ScanResult>()
            .await
            .map_err(|err| DeviceNodeError::ScanFailed(format!("invalid remote scan JSON: {err}")))
    }

    fn device_identity(&self) -> &str {
        &self.identity
    }
    fn device_key(&self) -> String {
        self.identity.clone()
    }
    fn physical_input_available(&self) -> bool {
        self.managed
    }
    async fn grant_managed(&self, goal: &str, generation: &str) -> Result<bool, DeviceNodeError> {
        let resp = self
            .client
            .post(self.session_url("/grant"))
            .header("omni-goal", goal)
            .header("omni-generation", generation)
            .timeout(STOP_TIMEOUT)
            .send()
            .await
            .map_err(|e| disconnected_err("grant", &e))?;
        match resp.status() {
            reqwest::StatusCode::NO_CONTENT => Ok(true),
            reqwest::StatusCode::CONFLICT => Ok(false),
            status => Err(parse_node_error(status, resp).await),
        }
    }
    async fn release_managed(&self, goal: &str) -> Result<(), DeviceNodeError> {
        let resp = self
            .client
            .post(self.session_url("/release"))
            .header("omni-goal", goal)
            .timeout(STOP_TIMEOUT)
            .send()
            .await
            .map_err(|e| disconnected_err("release", &e))?;
        if resp.status() == reqwest::StatusCode::NO_CONTENT {
            Ok(())
        } else {
            Err(parse_node_error(resp.status(), resp).await)
        }
    }
    async fn execute_managed(
        &self,
        generation: &str,
        operation: &str,
        batch: Vec<AtomOp>,
    ) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        self.send_atoms(Some((generation, operation)), batch).await
    }
    async fn execute_atoms(&self, batch: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        self.send_atoms(None, batch).await
    }
    async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
        if crate::session_brain::direct::mcp_input() {
            self.stop_direct(&self.direct).await
        } else {
            self.send_stop(None).await
        }
    }
    async fn revoke_managed(&self, generation: &str) -> Result<(), DeviceNodeError> {
        self.send_stop(Some(generation)).await
    }
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, DeviceNodeError> {
        let resp = self
            .client
            .get(self.session_url("/displays"))
            .timeout(SCAN_TIMEOUT)
            .send()
            .await
            .map_err(|err| disconnected_err("list_displays", &err))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(parse_node_error(status, resp).await);
        }
        let body: NodeDisplaysResponse = resp.json().await.map_err(|err| {
            DeviceNodeError::ScanFailed(format!("invalid remote displays JSON: {err}"))
        })?;
        Ok(body.displays)
    }

    async fn select_display(&self, display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
        let resp = self
            .client
            .post(self.session_url("/display"))
            .timeout(SCAN_TIMEOUT)
            .json(&NodeDisplaySelectRequest {
                display_id: display_id.to_string(),
            })
            .send()
            .await
            .map_err(|err| disconnected_err("select_display", &err))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(parse_node_error(status, resp).await);
        }
        resp.json::<DisplayInfo>()
            .await
            .map_err(|err| DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                message: format!("malformed remote display response: {err}"),
            })
    }

    async fn locate_app_display(
        &self,
        app_id: Option<&str>,
    ) -> Result<Option<String>, DeviceNodeError> {
        let resp = self
            .client
            .post(self.session_url("/locate-display"))
            .timeout(SCAN_TIMEOUT)
            .json(&NodeLocateDisplayRequest {
                app_id: app_id.map(ToOwned::to_owned),
            })
            .send()
            .await
            .map_err(|err| disconnected_err("locate_app_display", &err))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(parse_node_error(status, resp).await);
        }
        let body: NodeLocateDisplayResponse = resp.json().await.map_err(|err| {
            DeviceNodeError::ScanFailed(format!("invalid remote locate-display JSON: {err}"))
        })?;
        Ok(body.display_id)
    }

    async fn shutdown(&self) {
        if self.shutdown_done.swap(true, Ordering::SeqCst) {
            return;
        }
        self.abort_frame_pumps();
        {
            let mut reader_guard = match self.image_reader.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *reader_guard = None;
        }
        let _ = self
            .client
            .delete(self.session_url(""))
            .timeout(STOP_TIMEOUT)
            .send()
            .await;
    }
}

async fn pump_remote_frame_sse(resp: reqwest::Response, slot: LatestFrameSlot) {
    let mut byte_stream = resp.bytes_stream();
    let mut line_buf: Vec<u8> = Vec::new();

    while let Some(chunk_res) = tokio::select! {
        biased;
        _ = slot.closed() => return,
        next = byte_stream.next() => next,
    } {
        if omni_fail_point_return!("remote::node::disconnect", "simulated SSE frame disconnect")
            .is_some()
        {
            return;
        }
        let Ok(chunk) = chunk_res else {
            return;
        };
        if line_buf.len().saturating_add(chunk.len()) > MAX_SSE_LINE_BYTES {
            return;
        }
        line_buf.extend_from_slice(&chunk);

        while let Some(pos) = line_buf.iter().position(|b| *b == b'\n') {
            let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
            let Ok(line) = String::from_utf8(raw_line) else {
                return;
            };
            publish_sse_frame_line(&line, &slot);
        }
    }
    if !line_buf.is_empty()
        && let Ok(tail) = String::from_utf8(line_buf)
    {
        publish_sse_frame_line(&tail, &slot);
    }
    // Dropping `slot` here closes `watch::Sender`, immediately signaling `Disconnected` to
    // `FrameReceiver::changed()`.
}

fn publish_sse_frame_line(raw_line: &str, slot: &LatestFrameSlot) {
    let trimmed = raw_line.trim();
    let Some(data) = trimmed.strip_prefix("data:") else {
        return;
    };
    let payload = data.trim();
    if payload.is_empty() {
        return;
    }
    let Ok(envelope) = serde_json::from_str::<NodeFrameEnvelope>(payload) else {
        return;
    };
    let image = match (envelope.image_mime.as_deref(), envelope.image_base64) {
        (Some(mime), Some(b64)) => canonical_mime_type(mime).and_then(|static_mime| {
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .ok()
                .map(|bytes| EncodedFrameImage {
                    mime_type: static_mime,
                    bytes: Arc::from(bytes),
                })
        }),
        _ => None,
    };
    let captured = match image {
        Some(img) => CapturedFrame::with_image(envelope.packet, img),
        None => CapturedFrame::metadata_only(envelope.packet),
    };
    let _ = slot.publish_captured(captured);
}

fn disconnected_err(op: &str, err: &reqwest::Error) -> DeviceNodeError {
    DeviceNodeError::Disconnected {
        code: AtomErrorCode::DeviceDisconnected,
        message: redact_secrets(&format!("remote node {op} transport error: {err}"), &[]),
    }
}

async fn parse_factory_error(
    status: reqwest::StatusCode,
    resp: reqwest::Response,
) -> DeviceFactoryError {
    let text = resp.text().await.unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<NodeErrorBody>(&text) {
        let message = redact_secrets(&body.message, &[]);
        return match body.kind {
            NodeErrorKind::Unsupported => DeviceFactoryError::Unsupported {
                code: body.error_code,
                message,
            },
            NodeErrorKind::PermissionDenied => DeviceFactoryError::PermissionDenied {
                code: body.error_code,
                message,
            },
            _ => DeviceFactoryError::Unavailable {
                code: body.error_code,
                message,
            },
        };
    }
    let clean = redact_secrets(&text, &[]);
    let snippet: String = clean.chars().take(256).collect();
    let msg = format!("remote node returned HTTP {status}: {snippet}");
    match status {
        reqwest::StatusCode::NOT_IMPLEMENTED => DeviceFactoryError::Unsupported {
            code: AtomErrorCode::UnsupportedOnPlatform,
            message: msg,
        },
        reqwest::StatusCode::FORBIDDEN => DeviceFactoryError::PermissionDenied {
            code: AtomErrorCode::PermissionDenied,
            message: msg,
        },
        _ => DeviceFactoryError::Unavailable {
            code: AtomErrorCode::DeviceDisconnected,
            message: msg,
        },
    }
}

async fn parse_node_error(status: reqwest::StatusCode, resp: reqwest::Response) -> DeviceNodeError {
    let text = resp.text().await.unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<NodeErrorBody>(&text) {
        let message = redact_secrets(&body.message, &[]);
        return match body.kind {
            NodeErrorKind::Driver => DeviceNodeError::ActionFailed(ActionExecError::Driver {
                code: body.error_code,
                message,
            }),
            NodeErrorKind::EmergencyStopped => {
                DeviceNodeError::ActionFailed(ActionExecError::EmergencyStopped)
            }
            NodeErrorKind::ScanFailed => DeviceNodeError::ScanFailed(message),
            _ => DeviceNodeError::Disconnected {
                code: body.error_code,
                message,
            },
        };
    }
    let clean = redact_secrets(&text, &[]);
    let snippet: String = clean.chars().take(256).collect();
    DeviceNodeError::Disconnected {
        code: AtomErrorCode::DeviceDisconnected,
        message: format!("remote node returned HTTP {status}: {snippet}"),
    }
}

fn negotiated_key(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let mut keys = headers.get_all("omni-device-key").iter();
    let key = keys.next()?.to_str().ok()?;
    (keys.next().is_none() && key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| key.to_ascii_lowercase())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn negotiated_identity_belongs_to_the_node_across_network_paths() {
        let mut h = reqwest::header::HeaderMap::new();
        let key = "ab".repeat(32);
        assert_eq!(negotiated_key(&h), None);
        h.insert("omni-device-key", key.parse().unwrap());
        for ip in ["127.0.0.1:5000", "192.0.2.1:6000", "[2001:db8::1]:8000"] {
            h.insert("host", ip.parse().unwrap());
            assert_eq!(negotiated_key(&h).as_ref(), Some(&key));
        }
        h.append("omni-device-key", key.parse().unwrap());
        assert_eq!(negotiated_key(&h), None);
    }
}
