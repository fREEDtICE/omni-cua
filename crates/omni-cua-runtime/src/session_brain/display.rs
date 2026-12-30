use super::*;

impl SessionBrain {
    pub async fn select_display(&self, display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
        let slot = if self.managed.is_some() {
            Some(
                self.try_acquire_task_slot()
                    .ok_or_else(|| DeviceNodeError::ScanFailed("display busy".into()))?,
            )
        } else {
            None
        };
        self.switch_display(display_id, slot).await
    }

    /// A disconnected client must not release the slot between switching
    /// the capture source and installing the matching pointer transform.
    pub(crate) async fn switch_display(
        &self,
        display_id: &str,
        slot: Option<OwnedMutexGuard<()>>,
    ) -> Result<DisplayInfo, DeviceNodeError> {
        if *self.closed_tx.borrow() {
            return Err(Self::session_closed_err());
        }
        let mut closed_rx = self.closed_tx.subscribe();
        let closed = closed_rx.clone();
        let device = Arc::clone(&self.device);
        let id = display_id.to_owned();
        // Dropping a JoinHandle detaches the switch, including the slot.
        let switching = tokio::spawn(async move {
            let _slot = slot;
            if *closed.borrow() {
                return Err(Self::session_closed_err());
            }
            device.select_display(&id).await
        });
        tokio::select! {
            biased;
            _ = wait_single_cancel(&mut closed_rx) => Err(Self::session_closed_err()),
            res = switching => res.map_err(|_| DeviceNodeError::ScanFailed("display switch interrupted".into()))?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::{
        Json, Router,
        response::sse::{Event, Sse},
        routing::post,
    };
    use omni_cua_capture::EncodedFrameImage;
    use omni_cua_model::OpenAiCompatibleTransport;
    use omni_cua_protocol::{FramePacket, Rotation, StreamConfig};
    use serde_json::{Value, json};
    use std::convert::Infallible;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot, watch};
    use tokio::time::timeout;

    struct TestNode {
        frames: watch::Sender<Option<FramePacket>>,
        calls: Mutex<Vec<String>>,
        selected: DisplayInfo,
    }

    impl TestNode {
        fn new() -> Self {
            let frame = FramePacket {
                frame_seq: 1,
                ts_ms: 1,
                width: 2,
                height: 2,
                is_keyframe: true,
                changed_ratio: 1.0,
                dirty_rects: vec![],
            };
            Self {
                frames: watch::channel(Some(frame)).0,
                calls: Mutex::new(Vec::new()),
                selected: DisplayInfo {
                    id: Some("display_2".into()),
                    is_primary: false,
                    origin: [-1280, 0],
                    logical_size: [1280, 720],
                    physical_size: [2560, 1440],
                    scale_factor: 2.0,
                    rotation: Rotation::Deg0,
                },
            }
        }
    }

    #[async_trait]
    impl DeviceNode for TestNode {
        async fn subscribe_frames(
            &self,
            _: StreamConfig,
        ) -> Result<FrameReceiver, DeviceNodeError> {
            Ok(self.frames.subscribe())
        }

        async fn latest_frame_image(&self, _: u64) -> Option<EncodedFrameImage> {
            let mut bytes = Cursor::new(Vec::new());
            image::RgbImage::new(2, 2)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            Some(EncodedFrameImage {
                mime_type: "image/png",
                bytes: bytes.into_inner().into(),
            })
        }

        async fn scan(&self, _: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
            Ok(serde_json::from_value(json!({
                "profile": {
                    "os": "macos",
                    "display": {
                        "id": "display_1",
                        "is_primary": true,
                        "origin": [0, 0],
                        "logical_size": [2, 2],
                        "physical_size": [2, 2],
                        "scale_factor": 1.0,
                        "rotation": 0
                    }
                }
            }))
            .unwrap())
        }

        async fn execute_atoms(&self, _: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
            Ok(vec![])
        }

        async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
            Ok(())
        }

        async fn select_display(&self, display_id: &str) -> Result<DisplayInfo, DeviceNodeError> {
            self.calls.lock().unwrap().push(display_id.to_string());
            Ok(self.selected.clone())
        }
    }

    #[tokio::test]
    async fn managed_sdk_select_display_rejects_busy_and_succeeds_after_release() {
        let node = Arc::new(TestNode::new());
        let (request_tx, mut requests) = mpsc::channel::<(Value, oneshot::Sender<()>)>(8);
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let request_tx = request_tx.clone();
                async move {
                    let (release, rx) = oneshot::channel();
                    request_tx.send((body, release)).await.unwrap();
                    let _ = rx.await;
                    Sse::new(tokio_stream::iter([
                        Ok::<_, Infallible>(
                            Event::default().data(
                                json!({
                                    "choices": [{
                                        "delta": {"content": "{}"},
                                        "finish_reason": "stop"
                                    }]
                                })
                                .to_string(),
                            ),
                        ),
                        Ok(Event::default().data("[DONE]")),
                    ]))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[roles]
planner="p"
[models.p]
model="isolated"
base_url="{url}"
provider="openai_compatible"
coord_space="normalized1"
image_max_long_edge=640
stream=true
capabilities=["text","image","json"]
"#
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let transport = OpenAiCompatibleTransport::new(
            serde_json::from_value(json!({
                "model": "unused",
                "base_url": "http://127.0.0.1:1",
                "provider": "openai_compatible",
                "coord_space": "normalized1",
                "stream": true,
                "image_max_long_edge": 640
            }))
            .unwrap(),
        )
        .unwrap();
        let brain = Arc::new(
            SessionBrain::new(
                "sdk-display",
                DeployMode::Local,
                node.clone(),
                Arc::new(transport),
            )
            .with_role_models(&path)
            .unwrap(),
        );
        let (sse_tx, mut sse_rx) = mpsc::channel(16);
        let req = serde_json::from_value(json!({"goal": "hold slot", "timeout_ms": 5000})).unwrap();
        let (_cancel, handle) = brain.try_spawn_task(req, sse_tx).unwrap();
        let (body, release) = timeout(Duration::from_secs(4), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(body["model"], "isolated");

        let err = brain.select_display("display_2").await.unwrap_err();
        assert!(matches!(err, DeviceNodeError::ScanFailed(_)));
        assert!(node.calls.lock().unwrap().is_empty());

        brain.stop().await.unwrap();
        drop(release);
        let terminal = timeout(Duration::from_secs(4), async {
            loop {
                match sse_rx.recv().await {
                    Some(event) if event.is_terminal() => return event,
                    Some(_) => {}
                    None => panic!("task stream ended without terminal"),
                }
            }
        })
        .await
        .unwrap();
        assert!(matches!(terminal, SseEvent::TaskCancelled { .. }));
        timeout(Duration::from_secs(4), handle)
            .await
            .unwrap()
            .unwrap();

        let selected = brain.select_display("display_2").await.unwrap();
        assert_eq!(selected.id.as_deref(), Some("display_2"));
        assert_eq!(*node.calls.lock().unwrap(), vec!["display_2".to_string()]);
        server.abort();
    }
}
