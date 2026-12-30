use super::*;

// A worker may be descheduled *inside* the first poll, after the
// cancellation select but before the device samples its own stop epoch.
struct PausedDispatch {
    inner: Arc<dyn DeviceNode>,
    entered: Notify,
    stopped: Notify,
    exited: Notify,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

#[async_trait]
impl DeviceNode for PausedDispatch {
    async fn latest_frame_image(&self, seq: u64) -> Option<omni_cua_capture::EncodedFrameImage> {
        self.inner.latest_frame_image(seq).await
    }
    async fn scan(&self, req: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        self.inner.scan(req).await
    }
    async fn subscribe_frames(&self, cfg: StreamConfig) -> Result<FrameReceiver, DeviceNodeError> {
        self.inner.subscribe_frames(cfg).await
    }
    async fn execute_atoms(&self, batch: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        struct Leaving<'a>(&'a Notify);
        impl Drop for Leaving<'_> {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        let _exit = Leaving(&self.exited);
        self.entered.notify_one();
        self.release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        self.inner.execute_atoms(batch).await
    }
    async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
        self.inner.emergency_stop().await?;
        self.stopped.notify_one();
        Ok(())
    }
    async fn shutdown(&self) {
        self.inner.shutdown().await;
        self.stopped.notify_one();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_cannot_acknowledge_across_a_suspended_device_poll() {
    check_suspended_device(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_stop_revokes_a_suspended_device_poll_before_the_driver() {
    check_suspended_device(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eof_closes_a_suspended_input_even_when_stop_is_unavailable() {
    check_suspended_device(true, true).await;
}

async fn check_suspended_device(remote: bool, eof: bool) {
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let node = Arc::new(node);
    let (release, paused) = std::sync::mpsc::channel();
    let device = Arc::new(PausedDispatch {
        inner: node.clone(),
        entered: Notify::new(),
        stopped: Notify::new(),
        exited: Notify::new(),
        release: Mutex::new(paused),
    });
    let factory = FixedDeviceFactory {
        device: device.clone(),
    };
    let failed = Arc::new(AtomicBool::new(false));
    let blocked = failed.clone();
    let ((mut tx, mut rx, server), args, router) = if remote {
        let node = build_node_router(Arc::new(factory));
        let app = node.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let blocked = blocked.clone();
                async move {
                    if eof && req.uri().path().ends_with("/stop") {
                        blocked.store(true, Ordering::SeqCst);
                        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    next.run(req).await
                }
            },
        ));
        let (url, srv) = spawn_router(app).await.unwrap();
        (
            connect(GuardedLocalFactory::default()),
            json!({"remote_node_url":url}),
            Some(srv),
        )
    } else {
        (connect(factory), local(), None)
    };
    let sid = create(&mut tx, &mut rx, args).await;
    send_rpc(
        &mut tx,
        &call(
            2,
            "execute_atoms",
            json!({"session_id":sid,"atoms":[{"op":"key_down","key":"shift"}]}),
        ),
    )
    .await;
    timeout(Duration::from_secs(2), device.entered.notified())
        .await
        .unwrap();
    let tx = if eof {
        drop(tx);
        None
    } else {
        send_rpc(&mut tx, &call(3, "stop_session", json!({"session_id":sid}))).await;
        Some(tx)
    };
    timeout(Duration::from_secs(1), device.stopped.notified())
        .await
        .unwrap();
    if eof {
        assert!(failed.load(Ordering::SeqCst));
        release.send(()).unwrap();
        timeout(Duration::from_secs(2), device.exited.notified())
            .await
            .unwrap();
    } else {
        let mut replies = Vec::new();
        let early = timeout(Duration::from_millis(150), async {
            loop {
                let response = recv_rpc(&mut rx).await;
                let ack = response["id"] == 3;
                replies.push(response);
                if !remote || ack {
                    break;
                }
            }
        })
        .await
        .is_ok();
        release.send(()).unwrap();
        while replies.len() < 2 {
            replies.push(recv_rpc(&mut rx).await);
        }
        let ack = replies.iter().find(|r| r["id"] == 3).unwrap();
        assert_eq!(ack["result"]["structuredContent"]["stopped"], true);
        assert!(!early);
    }
    assert!(
        node.is_action_state_clean().await,
        "late dispatch after stop: {:?}",
        driver.log.lock().unwrap()
    );
    assert!(driver.log.lock().unwrap().is_empty());
    drop(tx);
    server.await.unwrap().unwrap();
    if let Some(srv) = router {
        srv.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_model_dispatch_never_reaches_the_driver() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let (bytes, stride) = make_bgra_frame(320, 200, 0, [20, 40, 60]);
    let mut frames = BgraFrameProcessor::new(StreamConfig::default());
    assert!(
        slot.publish_captured(
            frames
                .process_bgra(&bytes, 320, 200, stride, 10)
                .unwrap()
                .unwrap()
        )
    );
    let (release, paused) = std::sync::mpsc::channel();
    let device = Arc::new(PausedDispatch {
        inner: Arc::new(node),
        entered: Notify::new(),
        stopped: Notify::new(),
        exited: Notify::new(),
        release: Mutex::new(paused),
    });
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: device.clone(),
    });
    let model = McpMockModelState {
        turn: Arc::default(),
        requests: Arc::default(),
    };
    let (url, srv) = spawn_router(
        Router::new()
            .route("/v1/chat/completions", post(mcp_mock_completions))
            .with_state(model),
    )
    .await
    .unwrap();
    let mut args = local();
    args["model"] = json!({"provider":"openai_compatible","model":"mock-vlm","stream":true,
        "base_url":format!("{url}/v1"),"coord_space":"normalized_1000","image_max_long_edge":1280});
    send_rpc(&mut tx, &call(1, "create_session", args)).await;
    let sid = recv_rpc(&mut rx).await["result"]["structuredContent"]["session_id"].clone();
    send_rpc(
        &mut tx,
        &call(
            2,
            "run_task",
            json!({"session_id":sid,"goal":"move pointer","max_steps":4,"timeout_ms":5000}),
        ),
    )
    .await;
    timeout(Duration::from_secs(2), device.entered.notified())
        .await
        .unwrap();
    send_rpc(&mut tx, &call(3, "stop_session", json!({"session_id":sid}))).await;
    let first = timeout(Duration::from_millis(150), recv_rpc(&mut rx))
        .await
        .ok();
    release.send(()).unwrap();
    let mut replies = Vec::from_iter(first);
    while replies.len() < 2 {
        replies.push(recv_rpc(&mut rx).await);
    }
    let ack = replies.iter().find(|r| r["id"] == 3).unwrap();
    assert_eq!(ack["result"]["structuredContent"]["stopped"], true);
    assert!(
        driver.log.lock().unwrap().is_empty(),
        "model moved after stop"
    );
    drop(tx);
    server.await.unwrap().unwrap();
    srv.abort();
}

struct PausedDriver {
    entered: Notify,
    released: Notify,
    resume: Mutex<std::sync::mpsc::Receiver<()>>,
    late: AtomicBool,
}

#[async_trait]
impl ActionDriver for PausedDriver {
    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        match op {
            AtomOp::PointerMove { .. } => {
                self.entered.notify_one();
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
            }
            AtomOp::KeyUp { .. } => self.released.notify_one(),
            AtomOp::PointerDown { .. } => self.late.store(true, Ordering::SeqCst),
            _ => {}
        }
        Ok(None)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn synchronous_dispatch_cannot_delay_release_or_continue_after_stop() {
    let (resume, pause) = std::sync::mpsc::channel();
    let driver = Arc::new(PausedDriver {
        entered: Notify::new(),
        released: Notify::new(),
        resume: Mutex::new(pause),
        late: AtomicBool::new(false),
    });
    let (node, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: Arc::new(node),
    });
    let sid = create(&mut tx, &mut rx, local()).await;
    send_rpc(&mut tx,&call(2,"execute_atoms",json!({"session_id":sid,"atoms":[{"op":"key_down","key":"shift"},{"op":"pointer_move","x":0.5,"y":0.5,"pointer_id":0},{"op":"pointer_down","button":"left","pointer_id":0}]}))).await;
    timeout(Duration::from_secs(2), driver.entered.notified())
        .await
        .unwrap();
    send_rpc(&mut tx, &call(3, "stop_session", json!({"session_id":sid}))).await;
    let released = timeout(Duration::from_millis(250), driver.released.notified()).await;
    resume.send(()).unwrap();
    let replies = [recv_rpc(&mut rx).await, recv_rpc(&mut rx).await];
    assert_eq!(
        replies.iter().find(|r| r["id"] == 3).unwrap()["result"]["structuredContent"]["stopped"],
        true
    );
    assert!(
        released.is_ok(),
        "held Shift until synchronous poll returned"
    );
    assert!(!driver.late.load(Ordering::SeqCst));
    drop(tx);
    server.await.unwrap().unwrap();
}
