use super::*;

#[tokio::test]
async fn remote_stop_must_cover_late_atom_completion() {
    delayed_remote(false, None).await;
}

#[tokio::test]
async fn factory_remote_stop_must_cover_late_atom_completion() {
    delayed_remote(true, None).await;
}

#[tokio::test]
async fn the_remote_writer_outlives_a_failed_or_timed_out_stop() {
    for fail in [false, true] {
        delayed_remote(false, Some(fail)).await;
    }
}

async fn delayed_remote(factory: bool, failed_stop: Option<bool>) {
    let entered = Arc::new(Notify::new());
    let started = entered.clone();
    let resume = Arc::new(Semaphore::new(0));
    let gate = resume.clone();
    let held = Arc::new(AtomicBool::new(false));
    let (down, up) = (held.clone(), held.clone());
    let flushed = Arc::new(Notify::new());
    let released = flushed.clone();
    let reply = Arc::new(Notify::new());
    let headers = reply.clone();
    let failing = Arc::new(AtomicBool::new(failed_stop == Some(true)));
    let unavailable = failing.clone();
    let stopping = Arc::new(Notify::new());
    let stopped = stopping.clone();
    let app = Router::new()
        .route(
            "/node/v1/sessions",
            post(|| async {
                (
                    [
                        ("omni-device-key", "ab".repeat(32)),
                        ("omni-managed-input", "2".into()),
                    ],
                    Json(json!({"node_session_id":"s"})),
                )
            }),
        )
        .route(
            "/node/v1/sessions/s/atoms",
            post(move |Json(body): Json<Value>| {
                let headers = headers.clone();
                let (started, gate, down) = (started.clone(), gate.clone(), down.clone());
                async move {
                    assert_eq!(body["atoms"][0]["op"], "key_down");
                    started.notify_one();
                    gate.acquire().await.unwrap().forget();
                    down.store(true, Ordering::SeqCst);
                    headers.notified().await;
                    Json(batch_receipts(&body))
                }
            }),
        )
        .route(
            "/node/v1/sessions/s/stop",
            post(move || {
                let (up, stopped) = (up.clone(), stopped.clone());
                let released = released.clone();
                let unavailable = unavailable.clone();
                async move {
                    if unavailable.load(Ordering::SeqCst) {
                        stopped.notify_one();
                        return Json(json!({"stopped":false}));
                    }
                    if up.swap(false, Ordering::SeqCst) {
                        released.notify_one();
                    }
                    stopped.notify_one();
                    Json(json!({"stopped":true}))
                }
            }),
        );
    let (url, srv) = spawn_router(app).await.unwrap();
    let ((mut tx, mut rx, server), args) = if factory {
        let node = omni_cua_runtime::RemoteDeviceNode::connect(
            &url,
            &omni_cua_protocol::DeviceEndpoint::LocalDesktop,
        )
        .await
        .unwrap();
        (
            connect(FixedDeviceFactory {
                device: Arc::new(node),
            }),
            local(),
        )
    } else {
        (
            connect(GuardedLocalFactory::default()),
            json!({"remote_node_url":url}),
        )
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
    timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    send_rpc(&mut tx, &call(3, "stop_session", json!({"session_id":sid}))).await;
    timeout(Duration::from_millis(250), stopping.notified())
        .await
        .unwrap();
    let mut replies = Vec::new();
    if failed_stop.is_some() {
        // Wait for a real failure response, then let the legacy node
        // execute the original request while still withholding its headers.
        while replies.len() < 2 {
            replies.push(recv_rpc(&mut rx).await);
        }
        assert_eq!(
            replies.iter().find(|r| r["id"] == 3).unwrap()["result"]["isError"],
            true
        );
        failing.store(false, Ordering::SeqCst);
    } else {
        let early = timeout(Duration::from_millis(100), async {
            while replies.len() < 2 {
                replies.push(recv_rpc(&mut rx).await);
            }
        })
        .await;
        assert!(
            early.is_err(),
            "stop acknowledged before delayed write settled"
        );
    }
    resume.add_permits(1);
    // An older node may press after the first stop and stall before
    // returning any response. Cleanup must not depend on those headers.
    timeout(Duration::from_millis(250), flushed.notified())
        .await
        .unwrap();
    reply.notify_one();
    while replies.len() < 2 {
        replies.push(recv_rpc(&mut rx).await);
    }
    if failed_stop.is_none() {
        assert_eq!(
            replies.iter().find(|r| r["id"] == 3).unwrap()["result"]["structuredContent"]["stopped"],
            true
        );
    } else {
        send_rpc(&mut tx, &call(4, "stop_session", json!({"session_id":sid}))).await;
        assert_eq!(
            recv_rpc(&mut rx).await["result"]["structuredContent"]["stopped"],
            true
        );
    }
    assert!(!held.load(Ordering::SeqCst));
    drop(tx);
    server.await.unwrap().unwrap();
    srv.abort();
}

#[tokio::test]
async fn failed_task_cleanup_or_lost_write_reply_fences_an_alias() {
    for lost in [false, true] {
        let serial = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let seen = writes.clone();
        let clean = Arc::new(AtomicBool::new(false));
        let release = clean.clone();
        let stops = Arc::new(AtomicUsize::new(0));
        let calls = stops.clone();
        let app = Router::new()
            .route(
                "/node/v1/sessions",
                post(move || {
                    let n = serial.fetch_add(1, Ordering::SeqCst);
                    async move {
                        (
                            [("omni-device-key", "ab".repeat(32))],
                            Json(json!({"node_session_id":n.to_string()})),
                        )
                    }
                }),
            )
            .route(
                "/node/v1/sessions/{id}/atoms",
                post(move |Json(body): Json<Value>| {
                    let n = seen.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if lost && n == 0 {
                            String::from("incomplete").into_response()
                        } else {
                            Json(batch_receipts(&body)).into_response()
                        }
                    }
                }),
            )
            .route(
                "/node/v1/sessions/{id}/scan",
                post(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route(
                "/node/v1/sessions/{id}/stop",
                post(move |req: axum::http::HeaderMap| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let ok = release.load(Ordering::SeqCst);
                    let mut headers = axum::http::HeaderMap::new();
                    if lost && ok {
                        headers.insert("omni-direct-retired", req["omni-direct-retire"].clone());
                    }
                    async move { (headers, Json(json!({"stopped":ok}))) }
                }),
            );
        let (url, srv) = spawn_router(app).await.unwrap();
        let (mut tx, mut rx, server) = connect(GuardedLocalFactory::default());
        let args = json!({"remote_node_url":url});
        let a = create(&mut tx, &mut rx, args.clone()).await;
        let b = create(&mut tx, &mut rx, args).await;
        send_rpc(
            &mut tx,
            &call(
                2,
                "execute_atoms",
                json!({"session_id":a,"atoms":[{"op":"key_down","key":"shift"}]}),
            ),
        )
        .await;
        assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], lost);
        if !lost {
            send_rpc(
                &mut tx,
                &call(
                    3,
                    "run_task",
                    json!({"session_id":a,"goal":"move","timeout_ms":4000}),
                ),
            )
            .await;
            let r = recv_rpc(&mut rx).await;
            assert_eq!(
                r["result"]["structuredContent"]["terminal_event"]["event"],
                "task_failed"
            );
        }
        let command = json!({"session_id":b,"atoms":[{"op":"sleep","ms":1}]});
        send_rpc(&mut tx, &call(4, "execute_atoms", command.clone())).await;
        assert_eq!(recv_rpc(&mut rx).await["error"]["code"], -32000);
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert!(stops.load(Ordering::SeqCst) >= 1);
        clean.store(true, Ordering::SeqCst);
        send_rpc(&mut tx, &call(5, "stop_session", json!({"session_id":a}))).await;
        assert_eq!(
            recv_rpc(&mut rx).await["result"]["structuredContent"]["stopped"],
            true
        );
        send_rpc(&mut tx, &call(6, "execute_atoms", command)).await;
        assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], false);
        assert_eq!(writes.load(Ordering::SeqCst), 2);
        drop(tx);
        server.await.unwrap().unwrap();
        srv.abort();
    }
}

#[derive(Default)]
struct FailedRelease {
    recovered: AtomicBool,
    writes: AtomicUsize,
    pause: AtomicBool,
    entered: Notify,
    resume: Notify,
}

#[async_trait]
impl DeviceNode for FailedRelease {
    fn physical_input_available(&self) -> bool {
        true
    }
    async fn scan(&self, _: ScanRequest) -> Result<ScanResult, DeviceNodeError> {
        panic!("unexpected scan")
    }
    async fn subscribe_frames(&self, _: StreamConfig) -> Result<FrameReceiver, DeviceNodeError> {
        panic!("unexpected frames")
    }
    async fn execute_atoms(&self, _: Vec<AtomOp>) -> Result<Vec<AtomReceipt>, DeviceNodeError> {
        if self.pause.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        if self.writes.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(ActionExecError::Driver {
                code: omni_cua_protocol::AtomErrorCode::InternalError,
                message: "write failed".into(),
            }
            .into());
        }
        Ok(vec![])
    }
    async fn emergency_stop(&self) -> Result<(), DeviceNodeError> {
        if self.recovered.load(Ordering::SeqCst) {
            return Ok(());
        }
        Err(ActionExecError::EmergencyStopped.into())
    }
}

#[tokio::test]
async fn a_failed_retirement_keeps_the_node_closed_until_retry() {
    let device = FailedRelease::default();
    let input = omni_cua_runtime::session_brain::HostedInput::default();
    assert!(input.stop(&device, 1).await.is_err());
    let atoms = vec![AtomOp::Sleep { ms: 1 }];
    assert!(input.run(&device, 2, atoms.clone()).await.is_none());
    assert_eq!(device.writes.load(Ordering::SeqCst), 0);
    device.recovered.store(true, Ordering::SeqCst);
    input.stop(&device, 1).await.unwrap();
    assert!(input.run(&device, 1, atoms.clone()).await.is_none());
    assert!(input.run(&device, 2, atoms).await.unwrap().is_err());
    assert_eq!(device.writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn queued_atoms_recheck_a_failed_automatic_release() {
    for alias in [false, true] {
        let node = Arc::new(FailedRelease::default());
        let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
            device: node.clone(),
        });
        let first = create(&mut tx, &mut rx, local()).await;
        let second = if alias {
            create(&mut tx, &mut rx, local()).await
        } else {
            first.clone()
        };
        let write = |id, sid| {
            call(
                id,
                "execute_atoms",
                json!({"session_id":sid,"atoms":[{"op":"key_down","key":"shift"}]}),
            )
        };
        tx.write_all(format!("{}\n{}\n", write(2, first), write(3, second)).as_bytes())
            .await
            .unwrap();
        let replies = [recv_rpc(&mut rx).await, recv_rpc(&mut rx).await];
        assert_eq!(node.writes.load(Ordering::SeqCst), 1);
        assert!(
            replies
                .iter()
                .all(|v| v["result"]["isError"] == true || v["error"]["code"] == -32000)
        );
        drop(tx);
        server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn suspended_alias_rechecks_release_before_dispatch() {
    let node = Arc::new(FailedRelease::default());
    node.pause.store(true, Ordering::SeqCst);
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: node.clone(),
    });
    let a = create(&mut tx, &mut rx, local()).await;
    let b = create(&mut tx, &mut rx, local()).await;
    let write = |id, sid| {
        call(
            id,
            "execute_atoms",
            json!({"session_id":sid,"atoms":[{"op":"key_down","key":"shift"}]}),
        )
    };
    send_rpc(&mut tx, &write(3, b)).await;
    timeout(Duration::from_secs(2), node.entered.notified())
        .await
        .unwrap();
    send_rpc(&mut tx, &write(4, a)).await;
    let failed = recv_rpc(&mut rx).await;
    assert_eq!(failed["id"], 4);
    assert_eq!(failed["result"]["isError"], true);
    node.resume.notify_one();
    let held = recv_rpc(&mut rx).await;
    assert_eq!(node.writes.load(Ordering::SeqCst), 1);
    assert_eq!(held["id"], 3);
    assert_eq!(
        held["result"]["structuredContent"]["error_code"],
        "CANCELLED"
    );
    drop(tx);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn failed_release_blocks_direct_and_managed_handoffs_at_the_node() {
    for (managed, delete) in [(false, false), (true, false), (true, true)] {
        let device = Arc::new(FailedRelease::default());
        device.writes.store(1, Ordering::SeqCst);
        let (url, server) = spawn_router(build_node_router(Arc::new(FixedDeviceFactory {
            device: device.clone(),
        })))
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let sessions = format!("{url}/node/v1/sessions");
        let create = || async {
            let reply: Value = client
                .post(&sessions)
                .json(&local())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            format!("{sessions}/{}", reply["node_session_id"].as_str().unwrap())
        };
        let a = create().await;
        let b = create().await;
        let write = |session: &str| {
            client
                .post(format!("{session}/atoms"))
                .header("omni-direct-input", "2")
                .json(&json!({"atoms":[{"op":"key_down","key":"shift"}]}))
        };
        assert!(write(&a).send().await.unwrap().status().is_success());
        let stop = || {
            client
                .post(format!("{a}/stop"))
                .header("omni-direct-retire", "2")
        };
        assert!(!stop().send().await.unwrap().status().is_success());
        let transfer = || {
            if managed {
                client
                    .post(format!("{b}/grant"))
                    .header("omni-goal", "1".repeat(32))
                    .header("omni-generation", "2".repeat(32))
            } else {
                write(&b)
            }
        };
        assert_eq!(
            transfer().send().await.unwrap().status(),
            reqwest::StatusCode::CONFLICT
        );
        assert_eq!(device.writes.load(Ordering::SeqCst), 2);
        if delete {
            assert!(
                !client
                    .delete(&a)
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .is_success()
            );
            assert_eq!(
                transfer().send().await.unwrap().status(),
                reqwest::StatusCode::CONFLICT
            );
            assert_eq!(
                write(&a).send().await.unwrap().status(),
                reqwest::StatusCode::NOT_FOUND
            );
        }
        device.recovered.store(true, Ordering::SeqCst);
        let retry = if delete { client.delete(&a) } else { stop() };
        assert!(retry.send().await.unwrap().status().is_success());
        assert!(transfer().send().await.unwrap().status().is_success());
        server.abort();
    }
}
