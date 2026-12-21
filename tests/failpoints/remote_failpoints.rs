use async_trait::async_trait;
use omni_cua_action::SystemScanner;
use omni_cua_harness_tests::{FixedDeviceFactory, GuardedLocalFactory, NoopDriver, StaticScanner};
use omni_cua_model::{ModelEvent, ModelTransport, ModelTransportError};
use omni_cua_node_server::serve_with_shutdown;
use omni_cua_protocol::{
    AtomErrorCode, AtomOp, CoordSpace, DeployMode, DeviceEndpoint, ModelConfig, ModelProvider,
    ScanRequest, ScanResult, SseEvent, StreamConfig,
};
use omni_cua_runtime::{
    DeviceFactory, DeviceFactoryError, DeviceNode, LocalDeviceNode, RemoteDeviceNode, SessionBrain,
    TaskRequest,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

#[derive(Debug)]
struct NeverCalledTransport {
    cfg: ModelConfig,
}

#[async_trait]
impl ModelTransport for NeverCalledTransport {
    fn config(&self) -> &ModelConfig {
        &self.cfg
    }

    async fn next_turn(&self) -> Result<Vec<ModelEvent>, ModelTransportError> {
        Ok(vec![ModelEvent::Done { summary: None }])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_remote_node_server_crash_mid_task_fails_fast_with_device_disconnected() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let server_handle = tokio::spawn(async move {
        let _ = serve_with_shutdown(
            listener,
            Arc::new(GuardedLocalFactory::default()),
            async move {
                let _ = shutdown_rx.changed().await;
            },
        )
        .await;
    });

    let remote =
        RemoteDeviceNode::connect(&format!("http://{addr}"), &DeviceEndpoint::LocalDesktop)
            .await
            .unwrap();
    let transport = Arc::new(NeverCalledTransport {
        cfg: ModelConfig {
            provider: ModelProvider::OpenaiCompatible,
            model: "mock-vlm".to_string(),
            base_url: "http://127.0.0.1:9999/v1".to_string(),
            api_key_env: None,
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        },
    });
    let brain = Arc::new(SessionBrain::new(
        "sess_remote_crash",
        DeployMode::Remote,
        Arc::new(remote),
        transport,
    ));

    let (sse_tx, mut sse_rx) = mpsc::channel(16);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let brain_bg = Arc::clone(&brain);
    let task_handle = tokio::spawn(async move {
        brain_bg
            .run_task(
                TaskRequest {
                    goal: "wait for frame while remote node crashes".to_string(),
                    max_steps: 4,
                    timeout_ms: 15_000,
                    dry_run: false,
                    max_stagnant_steps: 3,
                    stream_config: StreamConfig::default(),
                    context_mode: Default::default(),
                },
                sse_tx,
                cancel_rx,
            )
            .await;
    });

    // Wait until SessionReady confirms remote scan + remote SSE frame stream subscription succeeded.
    let first_ev = tokio::time::timeout(Duration::from_secs(3), sse_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        first_ev,
        SseEvent::SessionReady {
            deploy_mode: DeployMode::Remote,
            ..
        }
    ));

    // Trigger remote node server shutdown mid-task (simulating Host B stop / disconnect).
    let crashed_at = Instant::now();
    let _ = shutdown_tx.send(true);

    let mut events = vec![first_ev];
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(2), sse_rx.recv())
        .await
        .expect("E2E-15: remote disconnect must fail fast within 2s")
    {
        events.push(ev);
    }
    let elapsed = crashed_at.elapsed();
    task_handle.await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), server_handle)
        .await
        .expect("node-server graceful shutdown must not deadlock on open SSE streams")
        .unwrap();

    assert!(
        elapsed <= Duration::from_secs(2),
        "remote disconnect exceeded 2s budget: {elapsed:?}"
    );
    assert!(matches!(
        events.last(),
        Some(SseEvent::TaskFailed {
            error_code: Some(AtomErrorCode::DeviceDisconnected),
            ..
        })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_sse_frame_consumer_does_not_deadlock_node_server_shutdown() {
    use omni_cua_capture::{CapturedFrame, EncodedFrameImage};
    use omni_cua_protocol::FramePacket;

    let (node, slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(NoopDriver));
    let node = Arc::new(node);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let server_handle = tokio::spawn(async move {
        let _ = serve_with_shutdown(
            listener,
            Arc::new(FixedDeviceFactory {
                device: node as Arc<dyn DeviceNode>,
            }),
            async move {
                let _ = shutdown_rx.changed().await;
            },
        )
        .await;
    });

    let client = reqwest::Client::new();
    let created: serde_json::Value = client
        .post(format!("http://{addr}/node/v1/sessions"))
        .json(&serde_json::json!({ "endpoint": { "kind": "local_desktop" } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nid = created["node_session_id"].as_str().unwrap();

    // Open SSE `/frames` and intentionally STOP reading body to simulate a stalled slow consumer.
    let _stalled_resp = client
        .post(format!("http://{addr}/node/v1/sessions/{nid}/frames"))
        .json(&StreamConfig::default())
        .send()
        .await
        .unwrap();

    // Flood 45 frames with 256KB payloads (~15MB base64) so TCP send buffer and SSE channel backpressure fully.
    let big_payload: Arc<[u8]> = Arc::from(vec![0xABu8; 256 * 1024]);
    for seq in 1u64..=45 {
        let pkt = FramePacket {
            frame_seq: seq,
            ts_ms: seq * 16,
            width: 1280,
            height: 720,
            is_keyframe: seq == 1,
            changed_ratio: 1.0,
            dirty_rects: vec![],
        };
        let _ = slot.publish_captured(CapturedFrame::with_image(
            pkt,
            EncodedFrameImage {
                mime_type: "image/png",
                bytes: Arc::clone(&big_payload),
            },
        ));
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    // Server shutdown MUST complete promptly without deadlocking on the backpressured SSE task.
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), server_handle)
        .await
        .expect("node-server shutdown deadlocked on slow SSE consumer")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_remote_device_node_without_shutdown_cleans_up_remote_session() {
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = omni_cua_node_server::build_node_router(Arc::new(GuardedLocalFactory {
        dropped: Some(Arc::clone(&dropped)),
    }));
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let remote =
        RemoteDeviceNode::connect(&format!("http://{addr}"), &DeviceEndpoint::LocalDesktop)
            .await
            .unwrap();
    assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));

    // Drop directly without calling `remote.shutdown().await`.
    drop(remote);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !dropped.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        dropped.load(std::sync::atomic::Ordering::SeqCst),
        "dropping RemoteDeviceNode without explicit shutdown must still release remote session"
    );
    server_handle.abort();
}

struct ShutdownProbeNode {
    shutdown_called: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl DeviceNode for ShutdownProbeNode {
    async fn subscribe_frames(
        &self,
        _cfg: StreamConfig,
    ) -> Result<omni_cua_runtime::FrameReceiver, omni_cua_runtime::DeviceNodeError> {
        let (_tx, rx) = watch::channel(None);
        Ok(rx)
    }

    async fn scan(
        &self,
        req: ScanRequest,
    ) -> Result<ScanResult, omni_cua_runtime::DeviceNodeError> {
        StaticScanner::default()
            .scan(&req)
            .await
            .map_err(|e| omni_cua_runtime::DeviceNodeError::ScanFailed(e.to_string()))
    }

    async fn execute_atoms(
        &self,
        _batch: Vec<AtomOp>,
    ) -> Result<Vec<omni_cua_protocol::AtomReceipt>, omni_cua_runtime::DeviceNodeError> {
        Ok(vec![])
    }

    async fn emergency_stop(&self) -> Result<(), omni_cua_runtime::DeviceNodeError> {
        Ok(())
    }

    async fn shutdown(&self) {
        self.shutdown_called
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

struct RacingCreateFactory {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    shutdown_called: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl DeviceFactory for RacingCreateFactory {
    async fn create_device(
        &self,
        _endpoint: &DeviceEndpoint,
    ) -> Result<(Arc<dyn DeviceNode>, DeployMode), DeviceFactoryError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok((
            Arc::new(ShutdownProbeNode {
                shutdown_called: Arc::clone(&self.shutdown_called),
            }),
            DeployMode::Local,
        ))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_create_session_during_node_server_shutdown_invokes_device_shutdown() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let shutdown_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let server_handle = tokio::spawn(serve_with_shutdown(
        listener,
        Arc::new(RacingCreateFactory {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            shutdown_called: Arc::clone(&shutdown_called),
        }),
        async move {
            let _ = shutdown_rx.changed().await;
        },
    ));

    let client = reqwest::Client::new();
    let create_fut = tokio::spawn(async move {
        client
            .post(format!("http://{addr}/node/v1/sessions"))
            .json(&serde_json::json!({ "endpoint": { "kind": "local_desktop" } }))
            .send()
            .await
            .unwrap()
    });

    entered.notified().await;
    let _ = shutdown_tx.send(true);
    // Give shutdown callback a moment to drain the empty map before `create_device` resolves.
    tokio::time::sleep(Duration::from_millis(40)).await;
    release.notify_one();

    let resp = create_fut.await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), server_handle)
        .await
        .expect("server_handle should exit cleanly")
        .unwrap()
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        shutdown_called.load(std::sync::atomic::Ordering::SeqCst),
        "device created concurrently with shutdown must still have device.shutdown().await called"
    );
}

/// Regression for E2E-15 (`<= 2s` remote disconnect SLA) on Windows loopback TCP SYN retries
/// (~2.05s to closed port) and real blackholed networks: when `/frames` drops and `/stop` stalls,
/// `RemoteDeviceNode::emergency_stop()` must time out well under 2s so `TaskFailed` is emitted
/// promptly without breaching the E2E-15 budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_blackholed_stop_still_fails_fast_within_2s() {
    use axum::http::StatusCode;
    use axum::response::sse::{Event, Sse};
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use std::convert::Infallible;
    use tokio_stream::wrappers::ReceiverStream;

    let (drop_tx, drop_rx) = watch::channel(false);
    let app = Router::new()
        .route(
            "/node/v1/sessions",
            post(|| async {
                (
                    StatusCode::CREATED,
                    Json(json!({ "node_session_id": "node_blackhole_1" })),
                )
            }),
        )
        .route(
            "/node/v1/sessions/{id}/scan",
            post(|| async {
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
                        "installed_apps": []
                    }
                }))
            }),
        )
        .route(
            "/node/v1/sessions/{id}/frames",
            post(move || {
                let mut rx = drop_rx.clone();
                async move {
                    let (tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(2);
                    tokio::spawn(async move {
                        let _keep = tx;
                        let _ = rx.changed().await;
                    });
                    Sse::new(ReceiverStream::new(sse_rx))
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/stop",
            post(|| async {
                // Simulates blackholed remote host or Windows loopback TCP SYN backoff (>2s).
                tokio::time::sleep(Duration::from_secs(5)).await;
                Json(json!({ "stopped": true }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let remote =
        RemoteDeviceNode::connect(&format!("http://{addr}"), &DeviceEndpoint::LocalDesktop)
            .await
            .unwrap();
    let transport = Arc::new(NeverCalledTransport {
        cfg: ModelConfig {
            provider: ModelProvider::OpenaiCompatible,
            model: "mock-vlm".to_string(),
            base_url: "http://127.0.0.1:9999/v1".to_string(),
            api_key_env: None,
            coord_space: CoordSpace::Normalized1000,
            image_max_long_edge: 1280,
            stream: true,
        },
    });
    let brain = Arc::new(SessionBrain::new(
        "sess_blackhole_stop",
        DeployMode::Remote,
        Arc::new(remote),
        transport,
    ));
    let (sse_tx, mut sse_rx) = mpsc::channel(16);
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let brain_bg = Arc::clone(&brain);
    let task_handle = tokio::spawn(async move {
        brain_bg
            .run_task(
                TaskRequest {
                    goal: "detect blackholed remote node within 2s".to_string(),
                    max_steps: 4,
                    timeout_ms: 15_000,
                    dry_run: false,
                    max_stagnant_steps: 3,
                    stream_config: StreamConfig::default(),
                    context_mode: Default::default(),
                },
                sse_tx,
                cancel_rx,
            )
            .await;
    });

    let first_ev = tokio::time::timeout(Duration::from_secs(3), sse_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(first_ev, SseEvent::SessionReady { .. }));

    let dropped_at = Instant::now();
    let _ = drop_tx.send(true);

    let mut terminal = None;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(2), sse_rx.recv())
        .await
        .expect("E2E-15: remote disconnect with stalled /stop must still fail fast within 2s")
    {
        if ev.is_terminal() {
            terminal = Some(ev);
        }
    }
    let elapsed = dropped_at.elapsed();
    task_handle.await.unwrap();
    server_handle.abort();

    assert!(
        elapsed <= Duration::from_secs(2),
        "remote disconnect exceeded 2s budget: {elapsed:?}"
    );
    assert!(matches!(
        terminal,
        Some(SseEvent::TaskFailed {
            error_code: Some(AtomErrorCode::DeviceDisconnected),
            ..
        })
    ));
}

#[cfg(feature = "failpoints")]
mod injected_remote {
    use super::*;
    use omni_cua_failpoints::fail;
    use omni_cua_runtime::DeviceNodeError;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failpoint_remote_node_disconnect_returns_device_disconnected() {
        let scenario = fail::FailScenario::setup();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = omni_cua_node_server::build_node_router(Arc::new(GuardedLocalFactory::default()));
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let remote =
            RemoteDeviceNode::connect(&format!("http://{addr}"), &DeviceEndpoint::LocalDesktop)
                .await
                .unwrap();

        fail::cfg("remote::node::disconnect", "1*return(tcp_reset)").unwrap();
        let err = remote
            .execute_atoms(vec![AtomOp::Sleep { ms: 1 }])
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                ref message
            } if message.contains("tcp_reset")
        ));

        fail::cfg("remote::node::disconnect", "1*return(sse_drop)").unwrap();
        let sub_err = remote
            .subscribe_frames(StreamConfig::default())
            .await
            .unwrap_err();
        assert!(matches!(
            sub_err,
            DeviceNodeError::Disconnected {
                code: AtomErrorCode::DeviceDisconnected,
                ref message
            } if message.contains("sse_drop")
        ));

        remote.shutdown().await;
        server_handle.abort();
        scenario.teardown();
    }
}
