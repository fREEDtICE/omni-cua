//! Shared test fixtures for `tests/invariants/` and `tests/failpoints/`.
//!
//! Never imported by `tests/acceptance/` (which enforces strict black-box binary isolation).

use async_trait::async_trait;
use axum::Router;
use futures_util::StreamExt;
use omni_cua_action::scanner::ScanError;
use omni_cua_action::{ActionDriver, ActionExecError, SystemScanner};
use omni_cua_protocol::{
    AtomOp, DeployMode, DeviceEndpoint, DeviceProfile, DisplayInfo, FramePacket, Rotation,
    ScanRequest, ScanResult, SseEvent, TargetOs,
};
use omni_cua_runtime::{DeviceFactory, DeviceFactoryError, DeviceNode, LocalDeviceNode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Reusable read-only `SystemScanner` fixture returning a configurable `DeviceProfile`.
#[derive(Debug, Clone)]
pub struct StaticScanner {
    pub profile: DeviceProfile,
}

impl Default for StaticScanner {
    fn default() -> Self {
        Self::macos(1280, 800, 2.0)
    }
}

impl StaticScanner {
    pub fn macos(logical_w: u32, logical_h: u32, scale: f32) -> Self {
        let phys_w = ((logical_w as f32) * scale).round().max(1.0) as u32;
        let phys_h = ((logical_h as f32) * scale).round().max(1.0) as u32;
        Self {
            profile: DeviceProfile {
                os: TargetOs::Macos,
                display: DisplayInfo {
                    id: Some("display_0".to_string()),
                    is_primary: true,
                    origin: [0, 0],
                    logical_size: [logical_w, logical_h],
                    physical_size: [phys_w, phys_h],
                    scale_factor: scale,
                    rotation: Rotation::Deg0,
                },
                default_browser: None,
                foreground: None,
                installed_apps: vec![],
            },
        }
    }
}

#[async_trait]
impl SystemScanner for StaticScanner {
    async fn scan(&self, _req: &ScanRequest) -> Result<ScanResult, ScanError> {
        Ok(ScanResult {
            profile: self.profile.clone(),
        })
    }
}

/// Reusable no-op `ActionDriver` fixture.
#[derive(Debug, Default)]
pub struct NoopDriver;

#[async_trait]
impl ActionDriver for NoopDriver {
    async fn execute_atom(&self, _op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        Ok(None)
    }
}

/// Drop probe setting an `AtomicBool` to `true` when dropped (e.g. capture guard teardown tests).
#[derive(Debug)]
pub struct DropFlag(pub Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Reusable `DeviceFactory` returning a pre-constructed `DeviceNode`.
pub struct FixedDeviceFactory {
    pub device: Arc<dyn DeviceNode>,
}

impl std::fmt::Debug for FixedDeviceFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FixedDeviceFactory").finish()
    }
}

#[async_trait]
impl DeviceFactory for FixedDeviceFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        Ok((Arc::clone(&self.device), DeployMode::Local))
    }
}

/// Reusable `DeviceFactory` creating a `LocalDeviceNode` whose `LatestFrameSlot` and optional
/// `DropFlag` are bound to `capture_guard`.
#[derive(Debug, Default)]
pub struct GuardedLocalFactory {
    pub dropped: Option<Arc<AtomicBool>>,
}

#[async_trait]
impl DeviceFactory for GuardedLocalFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        let (node, slot) =
            LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(NoopDriver));
        if let Some(flag) = &self.dropped {
            node.attach_capture_guard(Box::new((DropFlag(Arc::clone(flag)), slot)));
        } else {
            node.attach_capture_guard(Box::new(slot));
        }
        Ok((Arc::new(node), DeployMode::Local))
    }
}

/// Spawns an Axum `Router` on an ephemeral `127.0.0.1:0` port and returns `(base_url, handle)`.
pub async fn spawn_router(router: Router) -> Result<(String, JoinHandle<()>), std::io::Error> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok((format!("http://{addr}"), handle))
}

/// Generates a synthetic 32-bit BGRA frame buffer with arbitrary row-padding stride.
pub fn make_bgra_frame(
    width: u32,
    height: u32,
    padding_bytes: usize,
    bgr: [u8; 3],
) -> (Vec<u8>, usize) {
    let w = usize::try_from(width).unwrap_or(0);
    let h = usize::try_from(height).unwrap_or(0);
    let stride = w.saturating_mul(4).saturating_add(padding_bytes);
    let mut buf = vec![0xAAu8; stride.saturating_mul(h)];
    for y in 0..h {
        let row = y * stride;
        for x in 0..w {
            let off = row + x * 4;
            buf[off] = bgr[0];
            buf[off + 1] = bgr[1];
            buf[off + 2] = bgr[2];
            buf[off + 3] = 0xFF;
        }
    }
    (buf, stride)
}

/// Builds a canonical keyframe `FramePacket` for tests.
pub fn keyframe_packet(seq: u64, width: u32, height: u32) -> FramePacket {
    FramePacket {
        frame_seq: seq,
        ts_ms: seq.saturating_mul(100),
        width,
        height,
        is_keyframe: true,
        changed_ratio: 1.0,
        dirty_rects: vec![],
    }
}

/// Consumes an SSE `reqwest::Response` body into `(raw_text, Vec<(event_name, SseEvent)>)`.
pub async fn read_sse_events(
    resp: reqwest::Response,
) -> Result<(String, Vec<(String, SseEvent)>), String> {
    observe_sse_events(resp, |_| {}).await
}

/// Observe each parsed event before waiting for the next chunk of the same response.
pub async fn observe_sse_events(
    resp: reqwest::Response,
    mut observe: impl FnMut(&SseEvent),
) -> Result<(String, Vec<(String, SseEvent)>), String> {
    let mut stream = resp.bytes_stream();
    let mut raw = String::new();
    let mut buf = String::new();
    let mut current_event = String::new();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&bytes);
        raw.push_str(&text);
        buf.push_str(&text);
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim_end_matches('\r').to_string();
            buf.drain(..=pos);
            if let Some(name) = line.strip_prefix("event:") {
                current_event = name.trim().to_string();
            } else if let Some(data) = line.strip_prefix("data:") {
                let trimmed = data.trim();
                if !trimmed.is_empty() {
                    let parsed: SseEvent =
                        serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
                    observe(&parsed);
                    out.push((current_event.clone(), parsed));
                }
            }
        }
    }
    Ok((raw, out))
}
