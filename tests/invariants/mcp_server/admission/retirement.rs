use super::*;
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn node_refuses_a_batch_delivered_after_its_stop() {
    let driver = Arc::new(TrackingDriver::default());
    let (device, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let (url, server) = spawn_router(build_node_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(device),
    })))
    .await
    .unwrap();
    let client = reqwest::Client::new();
    let api = format!("{url}/node/v1/sessions");
    let created: Value = client
        .post(&api)
        .json(&local())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let endpoint = format!("{api}/{}", created["node_session_id"].as_str().unwrap());
    let stop = client
        .post(format!("{endpoint}/stop"))
        .header("omni-direct-retire", "3")
        .send()
        .await
        .unwrap();
    assert!(stop.status().is_success());
    let send = |id| {
        client
            .post(format!("{endpoint}/atoms"))
            .header("omni-direct-input", id)
            .json(&json!({"atoms":[{"op":"key_down","key":"shift"}]}))
    };
    for id in ["1", "3"] {
        let rejected = send(id).send().await.unwrap();
        assert_eq!(rejected.status(), reqwest::StatusCode::CONFLICT);
        assert!(driver.log.lock().unwrap().is_empty());
    }
    assert_eq!(stop.headers()["omni-direct-retired"], "3");
    assert!(send("4").send().await.unwrap().status().is_success());
    assert_eq!(driver.log.lock().unwrap().len(), 1);
    // A timed-out request can arrive after its retry and the next press.
    for id in ["3", "1"] {
        let old = client
            .post(format!("{endpoint}/stop"))
            .header("omni-direct-retire", id)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(old.headers()["omni-direct-retired"], id);
        assert_eq!(
            driver.log.lock().unwrap().len(),
            1,
            "stale stop released the next batch"
        );
    }
    client
        .post(format!("{endpoint}/stop"))
        .header("omni-direct-retire", "4")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(matches!(
        driver.log.lock().unwrap().last(),
        Some(AtomOp::KeyUp { .. })
    ));
    server.abort();
}

// Deliberately close the first /atoms connection before any HTTP headers.
// The device must confirm the exact retirement, not merely a generic stop.
#[tokio::test]
async fn unconfirmed_remote_write_can_recover_after_verified_retirement() {
    for legacy in [false, true] {
        recover_after_loss(legacy, None).await;
    }
}

#[tokio::test]
async fn dropped_input_needs_proof_before_stop_delete_or_handoff() {
    recover_after_loss(true, Some("")).await;
}

#[tokio::test]
async fn gateway_timeout_needs_proof_before_stop_delete_or_handoff() {
    recover_after_loss(
        true,
        Some("HTTP/1.1 504 Gateway Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"),
    )
    .await;
}

#[tokio::test]
async fn incomplete_success_needs_proof_before_handoff() {
    recover_after_loss(
        true,
        Some("HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{"),
    )
    .await;
}

async fn recover_after_loss(legacy: bool, gateway_reply: Option<&'static str>) {
    let held = Arc::new(AtomicBool::new(false));
    let pressed = held.clone();
    let resume = Arc::new(Notify::new());
    let paused = resume.clone();
    let finished = Arc::new(Notify::new());
    let applied = finished.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let proof = Arc::new(AtomicBool::new(false));
    let enabled = proof.clone();
    let writes = Arc::new(AtomicUsize::new(0));
    let calls = writes.clone();
    let deletes = Arc::new(AtomicUsize::new(0));
    let closes = deletes.clone();
    let node = tokio::spawn(async move {
        let mut serial = 0;
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            let mut headers = HashMap::new();
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let size = headers
                .get("content-length")
                .map_or(0, |n| n.parse::<usize>().unwrap());
            let mut payload = vec![0; size];
            stream.read_exact(&mut payload).await.unwrap();
            let route = request.split_whitespace().nth(1).unwrap();
            let mut extra = String::new();
            let body = if request.starts_with("DELETE ") {
                let id = route.rsplit('/').next().unwrap();
                if id == "1" {
                    closes.fetch_add(1, Ordering::SeqCst);
                }
                json!({"deleted":true,"node_session_id":id})
            } else if route.ends_with("/sessions") {
                serial += 1;
                json!({"node_session_id":serial.to_string()})
            } else if route.ends_with("/atoms") {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    if let Some(proxy) = gateway_reply {
                        let (pressed, paused, applied) =
                            (pressed.clone(), paused.clone(), applied.clone());
                        tokio::spawn(async move {
                            paused.notified().await;
                            pressed.store(true, Ordering::SeqCst);
                            applied.notify_one();
                        });
                        stream.write_all(proxy.as_bytes()).await.unwrap();
                    }
                    continue;
                }
                batch_receipts(&serde_json::from_slice(&payload).unwrap())
            } else {
                assert!(route.ends_with("/stop"));
                pressed.store(false, Ordering::SeqCst);
                if (!legacy || (gateway_reply.is_some() && enabled.load(Ordering::SeqCst)))
                    && let Some(id) = headers.get("omni-direct-retire")
                {
                    let ack = if enabled.load(Ordering::SeqCst) {
                        id.as_str()
                    } else {
                        "99"
                    };
                    extra = format!("omni-direct-retired: {ack}\r\n");
                }
                json!({"stopped":true})
            }
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n{extra}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let (mut tx, mut rx, server) = connect(GuardedLocalFactory::default());
    let args = json!({"remote_node_url":url});
    let a = create(&mut tx, &mut rx, args.clone()).await;
    let b = create(&mut tx, &mut rx, args).await;
    let batch = if gateway_reply.is_some() {
        json!([{"op":"sleep","ms":1},{"op":"key_down","key":"shift"}])
    } else {
        json!([{"op":"sleep","ms":1}])
    };
    let atoms = |sid: &str| json!({"session_id":sid,"atoms":batch});
    send_rpc(&mut tx, &call(2, "execute_atoms", atoms(&a))).await;
    assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], true);
    send_rpc(&mut tx, &call(3, "execute_atoms", atoms(&b))).await;
    assert_eq!(recv_rpc(&mut rx).await["error"]["code"], -32000);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert_eq!(deletes.load(Ordering::SeqCst), 0);
    if gateway_reply.is_some() {
        for (id, action) in [(7, "stop_session"), (8, "delete_session")] {
            send_rpc(&mut tx, &call(id, action, json!({"session_id":a}))).await;
            let reply = recv_rpc(&mut rx).await;
            assert_eq!(reply["result"]["isError"], true, "{action}: {reply}");
        }
        assert_eq!(deletes.load(Ordering::SeqCst), 0);
        resume.notify_one();
        timeout(Duration::from_secs(1), finished.notified())
            .await
            .unwrap();
        assert!(held.load(Ordering::SeqCst));
        send_rpc(&mut tx, &call(9, "execute_atoms", atoms(&b))).await;
        assert_eq!(recv_rpc(&mut rx).await["error"]["code"], -32000);
        assert_eq!(writes.load(Ordering::SeqCst), 1);
    }
    proof.store(true, Ordering::SeqCst);
    if !legacy {
        send_rpc(&mut tx, &call(6, "stop_session", json!({"session_id":a}))).await;
        assert_eq!(
            recv_rpc(&mut rx).await["result"]["structuredContent"]["stopped"],
            true
        );
        assert_eq!(deletes.load(Ordering::SeqCst), 0);
    }
    send_rpc(&mut tx, &call(4, "delete_session", json!({"session_id":a}))).await;
    assert_eq!(
        recv_rpc(&mut rx).await["result"]["structuredContent"]["deleted"],
        true
    );
    assert!(!held.load(Ordering::SeqCst));
    send_rpc(&mut tx, &call(5, "execute_atoms", atoms(&b))).await;
    assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], false);
    assert_eq!(writes.load(Ordering::SeqCst), 2);
    assert_eq!(deletes.load(Ordering::SeqCst), 1);
    drop(tx);
    server.await.unwrap().unwrap();
    node.abort();
}

#[tokio::test]
async fn deleting_a_stopped_legacy_session_must_not_release_the_new_owner() {
    shared_handoff(false).await;
}

#[tokio::test]
async fn held_direct_input_must_prevent_handoff_until_release() {
    shared_handoff(true).await;
}

async fn shared_handoff(held: bool) {
    use omni_cua_protocol::DeviceEndpoint;
    use omni_cua_runtime::RemoteDeviceNode;
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(
        Arc::new(StaticScanner::macos(640, 400, 1.0)),
        driver.clone(),
    );
    let (url, server) = spawn_router(build_node_router(Arc::new(FixedDeviceFactory {
        device: Arc::new(node),
    })))
    .await
    .unwrap();
    let a = RemoteDeviceNode::connect(&url, &DeviceEndpoint::LocalDesktop)
        .await
        .unwrap();
    let b = RemoteDeviceNode::connect(&url, &DeviceEndpoint::LocalDesktop)
        .await
        .unwrap();
    let (goal, generation) = ("2".repeat(32), "b".repeat(32));
    if held {
        a.execute_atoms(vec![AtomOp::KeyDown {
            key: KeyCode::Shift,
        }])
        .await
        .unwrap();
        assert!(!b.grant_managed(&goal, &generation).await.unwrap());
        assert!(
            b.execute_atoms(vec![AtomOp::KeyDown { key: KeyCode::Ctrl }])
                .await
                .is_err()
        );
        assert_eq!(driver.log.lock().unwrap().len(), 1);
        a.emergency_stop().await.unwrap();
        assert!(matches!(
            driver.log.lock().unwrap().last(),
            Some(AtomOp::KeyUp { .. })
        ));
    } else {
        a.execute_atoms(vec![AtomOp::Sleep { ms: 1 }])
            .await
            .unwrap();
        a.emergency_stop().await.unwrap();
    }
    assert!(b.grant_managed(&goal, &generation).await.unwrap());
    b.execute_managed(
        &generation,
        &"c".repeat(32),
        vec![AtomOp::KeyDown {
            key: KeyCode::Shift,
        }],
    )
    .await
    .unwrap();
    a.shutdown().await;
    assert!(matches!(
        driver.log.lock().unwrap().last(),
        Some(AtomOp::KeyDown { .. })
    ));
    b.revoke_managed(&generation).await.unwrap();
    assert!(matches!(
        driver.log.lock().unwrap().last(),
        Some(AtomOp::KeyUp { .. })
    ));
    b.release_managed(&goal).await.unwrap();
    b.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn local_alias_cannot_write_while_another_session_holds_input() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: Arc::new(node),
    });
    let a = create(&mut tx, &mut rx, local()).await;
    let b = create(&mut tx, &mut rx, local()).await;
    let key = |id, sid: &str, key: &str| {
        call(
            id,
            "execute_atoms",
            json!({"session_id":sid,"atoms":[{"op":"key_down","key":key}]}),
        )
    };
    send_rpc(&mut tx, &key(2, &a, "shift")).await;
    assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], false);
    send_rpc(&mut tx, &key(3, &b, "ctrl")).await;
    let blocked = recv_rpc(&mut rx).await;
    assert_eq!(driver.log.lock().unwrap().len(), 1, "{blocked}");
    assert_eq!(blocked["error"]["code"], -32000);
    send_rpc(&mut tx, &call(4, "stop_session", json!({"session_id":a}))).await;
    assert_eq!(
        recv_rpc(&mut rx).await["result"]["structuredContent"]["stopped"],
        true
    );
    send_rpc(&mut tx, &key(5, &b, "ctrl")).await;
    assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], false);
    drop(tx);
    server.await.unwrap().unwrap();
    assert!(matches!(
        driver.log.lock().unwrap().as_slice(),
        [
            AtomOp::KeyDown {
                key: KeyCode::Shift
            },
            AtomOp::KeyUp {
                key: KeyCode::Shift
            },
            AtomOp::KeyDown { key: KeyCode::Ctrl },
            AtomOp::KeyUp { key: KeyCode::Ctrl }
        ]
    ));
}

#[tokio::test]
async fn eof_reports_failure_when_the_local_driver_cannot_release_a_button() {
    struct Stuck;
    #[async_trait]
    impl ActionDriver for Stuck {
        async fn execute_atom(&self, atom: &AtomOp) -> Result<Option<String>, ActionExecError> {
            if matches!(atom, AtomOp::PointerUp { .. }) {
                return Err(ActionExecError::Driver {
                    code: omni_cua_protocol::AtomErrorCode::InternalError,
                    message: "stuck button".into(),
                });
            }
            Ok(None)
        }
    }
    let (node, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::new(Stuck));
    let node = Arc::new(node);
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: node.clone(),
    });
    let a = create(&mut tx, &mut rx, local()).await;
    send_rpc(
        &mut tx,
        &call(
            2,
            "execute_atoms",
            json!({"session_id":a,"atoms":[{"op":"pointer_down","button":"left"}]}),
        ),
    )
    .await;
    assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], false);
    drop(tx);
    let result = server.await.unwrap();
    assert!(!node.is_action_state_clean().await);
    assert!(result.unwrap_err().to_string().contains("unconfirmed"));
}

#[tokio::test]
async fn replayed_down_receipt_cannot_confirm_key_up() {
    let active = Arc::new(AtomicBool::new(false));
    let held = active.clone();
    let reset = active.clone();
    let writes = Arc::new(AtomicUsize::new(0));
    let count = writes.clone();
    let proof = Arc::new(AtomicBool::new(false));
    let enabled = proof.clone();
    let next = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/node/v1/sessions",
            post(move || {
                let sid = next.fetch_add(1, Ordering::SeqCst);
                async move {
                    (
                        [("omni-device-key", "ef".repeat(32))],
                        Json(json!({"node_session_id":sid.to_string()})),
                    )
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/atoms",
            post(move || {
                count.fetch_add(1, Ordering::SeqCst);
                held.store(true, Ordering::SeqCst);
                async {
                    Json(json!({"receipts":[{"index":0,"op":"key_down","ok":true,"elapsed_ms":1}]}))
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/stop",
            post(move |request: axum::http::HeaderMap| {
                let mut headers = axum::http::HeaderMap::new();
                if enabled.load(Ordering::SeqCst) {
                    reset.store(false, Ordering::SeqCst);
                    headers.insert("omni-direct-retired", request["omni-direct-retire"].clone());
                }
                async move { (headers, Json(json!({"stopped":true}))) }
            }),
        );
    let (url, node) = spawn_router(router).await.unwrap();
    let (mut tx, mut rx, server) = connect(GuardedLocalFactory::default());
    let args = json!({"remote_node_url":url});
    let a = create(&mut tx, &mut rx, args.clone()).await;
    let b = create(&mut tx, &mut rx, args).await;
    let key = |id, s: &str, op: &str| {
        call(
            id,
            "execute_atoms",
            json!({"session_id":s,"atoms":[{"op":op,"key":"shift"}]}),
        )
    };
    send_rpc(&mut tx, &key(2, &a, "key_down")).await;
    assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], false);
    send_rpc(&mut tx, &key(3, &a, "key_up")).await;
    let up = recv_rpc(&mut rx).await;
    send_rpc(&mut tx, &key(4, &b, "key_down")).await;
    let blocked = recv_rpc(&mut rx).await;
    assert_eq!(writes.load(Ordering::SeqCst), 2, "{up} {blocked}");
    assert_eq!(up["result"]["isError"], true);
    assert_eq!(blocked["error"]["code"], -32000);
    assert!(active.load(Ordering::SeqCst));
    proof.store(true, Ordering::SeqCst);
    send_rpc(&mut tx, &call(5, "stop_session", json!({"session_id":a}))).await;
    assert_eq!(
        recv_rpc(&mut rx).await["result"]["structuredContent"]["stopped"],
        true
    );
    assert!(!active.load(Ordering::SeqCst));
    drop(tx);
    server.await.unwrap().unwrap();
    node.abort();
}
