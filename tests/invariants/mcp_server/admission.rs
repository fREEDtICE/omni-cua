use super::*;
use omni_cua_action::{SystemScanner, scanner::ScanError};
use omni_cua_protocol::{AtomReceipt, ScanRequest, ScanResult};
use omni_cua_runtime::{DeviceFactory, DeviceNodeError, FrameReceiver};
use std::collections::HashMap;
use tokio::{sync::Semaphore, time::timeout};

type Server = tokio::task::JoinHandle<std::io::Result<()>>;

fn connect(
    factory: impl DeviceFactory + 'static,
) -> (DuplexStream, BufReader<DuplexStream>, Server) {
    let (tx, input) = tokio::io::duplex(65536);
    let (output, rx) = tokio::io::duplex(65536);
    let server = tokio::spawn(serve_mcp_io(Arc::new(factory), input, output));
    (tx, BufReader::new(rx), server)
}
fn local() -> Value {
    json!({"endpoint":{"kind":"local_desktop"}})
}

fn call(id: u32, tool: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":arguments}})
}

async fn create(
    tx: &mut DuplexStream,
    rx: &mut BufReader<DuplexStream>,
    mut args: Value,
) -> String {
    args["model"] = json!({"provider":"openai_compatible","model":"mock-vlm","stream":true,
        "base_url":"http://127.0.0.1:9999/v1","coord_space":"normalized_1000","image_max_long_edge":1280});
    send_rpc(tx, &call(1, "create_session", args)).await;
    recv_rpc(rx).await["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

struct Paused {
    entered: Semaphore,
    resume: Semaphore,
}

#[async_trait]
impl SystemScanner for Paused {
    async fn scan(&self, args: &ScanRequest) -> Result<ScanResult, ScanError> {
        self.entered.add_permits(1);
        let _guard = self.resume.acquire().await.unwrap();
        StaticScanner::default().scan(args).await
    }
}

#[tokio::test]
async fn full_ordinary_pool_does_not_delay_stop_or_swallow_responses() {
    let scanner = Arc::new(Paused {
        entered: Semaphore::new(0),
        resume: Semaphore::new(0),
    });
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(scanner.clone(), driver.clone());
    let node = Arc::new(node);
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: node.clone(),
    });
    let sid = create(&mut tx, &mut rx, local()).await;
    send_rpc(&mut tx,&call(2,"execute_atoms",json!({"session_id":sid,"atoms":[
        {"op":"key_down","key":"shift"},{"op":"pointer_down","pointer_id":0,"button":"left"},
        {"op":"sleep","ms":4000},{"op":"pointer_up","pointer_id":0,"button":"left"},{"op":"key_up","key":"shift"}]}))).await;
    timeout(Duration::from_secs(2), driver.on_pointer_down.notified())
        .await
        .unwrap();
    let args = json!({"session_id":sid});
    for id in 10..73 {
        send_rpc(&mut tx, &call(id, "scan_device", args.clone())).await;
    }
    timeout(Duration::from_secs(2), scanner.entered.acquire_many(63))
        .await
        .unwrap()
        .unwrap()
        .forget();
    send_rpc(&mut tx, &json!({"jsonrpc":"2.0","method":"ping","id":3})).await;
    send_rpc(
        &mut tx,
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    send_rpc(&mut tx, &call(4, "stop_session", args)).await;
    let mut responses = HashMap::new();
    timeout(Duration::from_millis(250), async {
        for _ in 0..3 {
            let reply = recv_rpc(&mut rx).await;
            let id = reply["id"].as_u64().unwrap();
            assert!(responses.insert(id, reply).is_none());
        }
    })
    .await
    .expect("stop must complete while all ordinary slots are held");
    assert_eq!(responses[&3]["error"]["code"], -32000);
    assert_eq!(
        responses[&4]["result"]["structuredContent"]["stopped"],
        true
    );
    assert_eq!(
        responses[&2]["result"]["structuredContent"]["error_code"],
        "CANCELLED"
    );
    assert!(node.is_action_state_clean().await);
    let log = driver.log.lock().unwrap().clone();
    assert!(log.contains(&AtomOp::KeyUp {
        key: KeyCode::Shift
    }));
    assert!(log.contains(&AtomOp::PointerUp {
        button: PointerButton::Left,
        pointer_id: 0
    }));
    scanner.resume.add_permits(63);
    for _ in 0..63 {
        let reply = recv_rpc(&mut rx).await;
        assert_eq!(reply["result"]["isError"], false);
        let id = reply["id"].as_u64().unwrap();
        assert!((10..73).contains(&id) && responses.insert(id, reply).is_none());
    }
    drop(tx);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn slow_stops_are_isolated_during_requests_and_disconnect() {
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(Semaphore::new(0));
    let gate = release.clone();
    let serial = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/node/v1/sessions",
            post(move || {
                let number = serial.fetch_add(1, Ordering::SeqCst);
                async move { Json(json!({"node_session_id":number.to_string()})) }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/stop",
            post(
                move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let gate = gate.clone();
                    let started = started.clone();
                    async move {
                        started.send(id).unwrap();
                        gate.acquire().await.unwrap().forget();
                        Json(json!({"stopped":true}))
                    }
                },
            ),
        );
    let (url, node_server) = spawn_router(router).await.unwrap();
    let (mut tx, mut rx, server) = connect(GuardedLocalFactory::default());
    let args = json!({"remote_node_url":url});
    let a = create(&mut tx, &mut rx, args.clone()).await;
    let b = create(&mut tx, &mut rx, args).await;
    for id in 2..10 {
        send_rpc(&mut tx, &call(id, "stop_session", json!({"session_id":a}))).await;
    }
    send_rpc(&mut tx, &call(10, "stop_session", json!({"session_id":b}))).await;
    let both = |x: String, y: String| {
        let mut ids = [x, y];
        ids.sort();
        assert_eq!(ids, ["0", "1"]);
    };
    let next = async |starts: &mut tokio::sync::mpsc::UnboundedReceiver<String>| {
        timeout(Duration::from_millis(350), starts.recv())
            .await
            .expect("stops must not wait for another device")
            .unwrap()
    };
    both(next(&mut starts).await, next(&mut starts).await);
    release.add_permits(2);
    let mut ids = std::collections::HashSet::new();
    for _ in 2..=10 {
        let msg = recv_rpc(&mut rx).await;
        let id = msg["id"].as_u64().unwrap();
        assert!(ids.insert(id));
        if matches!(id, 2 | 10) {
            assert_eq!(msg["result"]["structuredContent"]["stopped"], true);
        } else {
            assert_eq!(msg["error"]["code"], -32000);
        }
    }
    drop(rx);
    send_rpc(&mut tx, &json!({"jsonrpc":"2.0","id":11,"method":"ping"})).await;
    both(next(&mut starts).await, next(&mut starts).await);
    release.add_permits(2);
    assert!(
        timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    node_server.abort();
}

#[tokio::test]
async fn queued_writes_cannot_cross_a_pipelined_stop() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: Arc::new(node),
    });
    let sid = create(&mut tx, &mut rx, local()).await;
    let atoms = json!([{"op":"key_down","key":"shift"}]);
    let requests = [
        call(2, "execute_atoms", json!({"session_id":sid,"atoms":atoms})),
        call(3, "run_task", json!({"session_id":sid,"goal":"check"})),
        call(4, "stop_session", json!({"session_id":sid})),
        call(5, "execute_atoms", json!([sid, atoms])),
    ];
    let lines: String = requests.iter().map(|v| format!("{v}\n")).collect();
    tx.write_all(lines.as_bytes()).await.unwrap();
    let mut results = HashMap::new();
    for _ in 0..requests.len() {
        let msg = recv_rpc(&mut rx).await;
        results.insert(msg["id"].as_u64().unwrap(), msg);
    }
    assert!(driver.log.lock().unwrap().is_empty());
    for id in [2, 3] {
        assert_eq!(
            results[&id]["result"]["structuredContent"]["error_code"],
            "CANCELLED"
        );
    }
    assert_eq!(results[&4]["result"]["structuredContent"]["stopped"], true);
    assert_eq!(results[&5]["error"]["code"], -32602);
    let retry = json!({"session_id":sid,"atoms":[{"op":"sleep","ms":1}]});
    send_rpc(&mut tx, &call(6, "execute_atoms", retry)).await;
    assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], false);
    drop(tx);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn failed_stop_fences_writes_until_a_confirmed_retry() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let stops = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/node/v1/sessions",
            post(|| async { Json(json!({"node_session_id":"n"})) }),
        )
        .route(
            "/node/v1/sessions/n/stop",
            post(move || {
                let stopped = stops.fetch_add(1, Ordering::SeqCst) > 0;
                async move { Json(json!({"stopped":stopped})) }
            }),
        )
        .route(
            "/node/v1/sessions/n/atoms",
            post(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(json!({"receipts":[{"index":0,"op":"sleep","ok":true,"elapsed_ms":1}]}))
                }
            }),
        );
    let (url, node_server) = spawn_router(router).await.unwrap();
    let (mut tx, mut rx, server) = connect(GuardedLocalFactory::default());
    let sid = create(&mut tx, &mut rx, json!({"remote_node_url":url})).await;
    for (id, confirmed) in [(2, false), (4, true)] {
        send_rpc(
            &mut tx,
            &call(id, "stop_session", json!({"session_id":sid})),
        )
        .await;
        assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], !confirmed);
        let args = json!({"session_id":sid,"atoms":[{"op":"sleep","ms":1}]});
        send_rpc(&mut tx, &call(id + 1, "execute_atoms", args)).await;
        let response = recv_rpc(&mut rx).await;
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(confirmed));
        if confirmed {
            assert_eq!(response["result"]["isError"], false);
        } else {
            assert!(response["error"].is_object());
        }
    }
    drop(tx);
    server.await.unwrap().unwrap();
    node_server.abort();
}

#[tokio::test]
async fn dropping_the_server_also_revokes_dispatched_input() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let node = Arc::new(node);
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: node.clone(),
    });
    let sid = create(&mut tx, &mut rx, local()).await;
    send_rpc(
        &mut tx,
        &call(
            2,
            "execute_atoms",
            json!({"session_id":sid,"atoms":[
        {"op":"key_down","key":"shift"},{"op":"pointer_down","pointer_id":0,"button":"left"},
        {"op":"sleep","ms":4000}]}),
        ),
    )
    .await;
    timeout(Duration::from_secs(2), driver.on_pointer_down.notified())
        .await
        .unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    timeout(Duration::from_millis(300), async {
        while !node.is_action_state_clean().await {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("server cancellation left input active");
    let log = driver.log.lock().unwrap();
    assert!(log.iter().any(|op| matches!(op, AtomOp::PointerUp { .. })));
    assert!(log.iter().any(|op| matches!(op, AtomOp::KeyUp { .. })));
}

#[tokio::test]
async fn aliases_share_unconfirmed_stops_but_cannot_ack_for_each_other() {
    let ids = AtomicUsize::new(0);
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = stopped.clone();
    let ids = Arc::new(ids);
    let router = Router::new()
        .route(
            "/node/v1/sessions",
            post(move || {
                let id = ids.fetch_add(1, Ordering::SeqCst);
                async move {
                    (
                        [(
                            "omni-device-key",
                            match id {
                                2 => "cd",
                                4 => "",
                                _ => "ab",
                            }
                            .repeat(32),
                        )],
                        Json(json!({"node_session_id":id.to_string()})),
                    )
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/stop",
            post(
                move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let ok = !matches!(id.as_str(), "0" | "4") || flag.load(Ordering::SeqCst);
                    async move { Json(json!({"stopped":ok})) }
                },
            ),
        )
        .route(
            "/node/v1/sessions/{id}/atoms",
            post(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(json!({"receipts":[{"index":0,"op":"sleep","ok":true,"elapsed_ms":1}]}))
                }
            }),
        );
    let (url, node_server) = spawn_router(router).await.unwrap();
    let (mut tx, mut rx, server) = connect(GuardedLocalFactory::default());
    let a = create(&mut tx, &mut rx, json!({"remote_node_url":url})).await;
    let b = create(&mut tx, &mut rx, json!({"remote_node_url":url})).await;
    send_rpc(&mut tx, &call(2, "stop_session", json!({"session_id":a}))).await;
    assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], true);
    let other = create(&mut tx, &mut rx, json!({"remote_node_url":url})).await;
    let new_alias = create(&mut tx, &mut rx, json!({"remote_node_url":url})).await;
    let unknown = create(&mut tx, &mut rx, json!({"remote_node_url":url})).await;
    send_rpc(&mut tx, &call(3, "stop_session", json!({"session_id":b}))).await;
    assert_eq!(
        recv_rpc(&mut rx).await["result"]["structuredContent"]["stopped"],
        true
    );
    for (id, sid, allowed) in [
        (4, &b, false),
        (5, &new_alias, false),
        (6, &other, true),
        (9, &unknown, false),
        (8, &b, true),
        (11, &b, false),
        (12, &other, false),
    ] {
        if id == 11 {
            stopped.store(false, Ordering::SeqCst);
            send_rpc(
                &mut tx,
                &call(10, "stop_session", json!({"session_id":unknown})),
            )
            .await;
            assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], true);
        }
        if id == 8 {
            stopped.store(true, Ordering::SeqCst);
            send_rpc(&mut tx, &call(7, "stop_session", json!({"session_id":a}))).await;
            assert_eq!(
                recv_rpc(&mut rx).await["result"]["structuredContent"]["stopped"],
                true
            );
        }
        send_rpc(
            &mut tx,
            &call(
                id,
                "execute_atoms",
                json!({"session_id":sid,"atoms":[{"op":"sleep","ms":1}]}),
            ),
        )
        .await;
        let msg = recv_rpc(&mut rx).await;
        assert_eq!(msg["error"].is_null(), allowed);
        if allowed {
            assert_eq!(msg["result"]["isError"], false);
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    stopped.store(true, Ordering::SeqCst);
    drop(tx);
    server.await.unwrap().unwrap();
    node_server.abort();
}

#[tokio::test]
async fn an_active_alias_loses_input_when_its_peer_stops() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: Arc::new(node),
    });
    let a = create(&mut tx, &mut rx, local()).await;
    let b = create(&mut tx, &mut rx, local()).await;
    send_rpc(
        &mut tx,
        &call(
            3,
            "execute_atoms",
            json!({"session_id":b,"atoms":[
        {"op":"pointer_down","pointer_id":0,"button":"left"},
        {"op":"sleep","ms":4000}]}),
        ),
    )
    .await;
    timeout(Duration::from_secs(2), driver.on_pointer_down.notified())
        .await
        .unwrap();
    send_rpc(&mut tx, &call(4, "stop_session", json!({"session_id":a}))).await;
    let mut replies = HashMap::new();
    for _ in 0..2 {
        let r = timeout(Duration::from_millis(350), recv_rpc(&mut rx))
            .await
            .unwrap();
        replies.insert(r["id"].as_u64().unwrap(), r);
    }
    assert_eq!(
        replies[&3]["result"]["structuredContent"]["error_code"],
        "CANCELLED"
    );
    assert_eq!(replies[&4]["result"]["structuredContent"]["stopped"], true);
    assert!(
        driver
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|op| matches!(op, AtomOp::PointerUp { .. }))
    );
    drop(tx);
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn stopping_an_alias_cancels_a_model_already_in_flight() {
    let driver = Arc::new(TrackingDriver::default());
    let (node, slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let (pixels, stride) = make_bgra_frame(320, 200, 0, [20, 40, 60]);
    let mut proc = BgraFrameProcessor::new(StreamConfig::default());
    assert!(
        slot.publish_captured(
            proc.process_bgra(&pixels, 320, 200, stride, 10)
                .unwrap()
                .unwrap()
        )
    );
    let entered = Arc::new(Notify::new());
    let ready = entered.clone();
    let (url, model) = spawn_router(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            ready.notify_one();
            async { std::future::pending::<String>().await }
        }),
    ))
    .await
    .unwrap();
    let (mut tx, mut rx, server) = connect(FixedDeviceFactory {
        device: Arc::new(node),
    });
    let a = create(&mut tx, &mut rx, local()).await;
    let mut args = local();
    args["model"] = json!({"provider":"openai_compatible","model":"mock-vlm","stream":true,
        "base_url":format!("{url}/v1"),"coord_space":"normalized_1000","image_max_long_edge":1280});
    send_rpc(&mut tx, &call(2, "create_session", args)).await;
    let b = recv_rpc(&mut rx).await["result"]["structuredContent"]["session_id"].clone();
    send_rpc(
        &mut tx,
        &call(
            3,
            "run_task",
            json!({"session_id":b,"goal":"move pointer","timeout_ms":10000}),
        ),
    )
    .await;
    timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    send_rpc(&mut tx, &call(4, "stop_session", json!({"session_id":a}))).await;
    let mut replies = HashMap::new();
    for _ in 0..2 {
        let r = timeout(Duration::from_millis(500), recv_rpc(&mut rx))
            .await
            .expect("model was not cancelled");
        replies.insert(r["id"].as_u64().unwrap(), r);
    }
    assert_eq!(
        replies[&3]["result"]["structuredContent"]["terminal_event"]["event"],
        "task_cancelled"
    );
    assert_eq!(replies[&4]["result"]["structuredContent"]["stopped"], true);
    assert!(driver.log.lock().unwrap().is_empty());
    drop(tx);
    server.await.unwrap().unwrap();
    model.abort();
}

#[tokio::test]
async fn held_input_outlives_a_batch_and_joined_stop_covers_its_own_scope() {
    let serial = Arc::new(AtomicUsize::new(0));
    let (send, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let wait = release.clone();
    let router = Router::new()
        .route(
            "/node/v1/sessions",
            post(move || {
                let id = serial.fetch_add(1, Ordering::SeqCst);
                async move {
                    (
                        [(
                            "omni-device-key",
                            match id {
                                0 => "ab",
                                1 => "",
                                _ => "cd",
                            }
                            .repeat(32),
                        )],
                        Json(json!({"node_session_id":id.to_string()})),
                    )
                }
            }),
        )
        .route(
            "/node/v1/sessions/{id}/atoms",
            post(|| async {
                Json(json!({"receipts":[{"index":0,"op":"key_down","ok":true,"elapsed_ms":0}]}))
            }),
        )
        .route(
            "/node/v1/sessions/{id}/stop",
            post(
                move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let notify = wait.clone();
                    send.send(id.clone()).unwrap();
                    async move {
                        if id == "1" {
                            notify.notified().await;
                        }
                        Json(json!({"stopped":true}))
                    }
                },
            ),
        );
    let (url, node_server) = spawn_router(router).await.unwrap();
    let (mut tx, mut rx, server) = connect(GuardedLocalFactory::default());
    let args = json!({"remote_node_url":url});
    let a = create(&mut tx, &mut rx, args.clone()).await;
    let b = create(&mut tx, &mut rx, args.clone()).await;
    let c = create(&mut tx, &mut rx, args).await;
    for (i, sid) in [(2, &b), (3, &c)] {
        send_rpc(
            &mut tx,
            &call(
                i,
                "execute_atoms",
                json!({"session_id":sid,"atoms":[{"op":"key_down","key":"shift"}]}),
            ),
        )
        .await;
        assert_eq!(
            recv_rpc(&mut rx).await["result"]["structuredContent"]["receipts"][0]["ok"],
            true
        );
    }
    send_rpc(&mut tx, &call(4, "stop_session", json!({"session_id":a}))).await;
    let mut started = vec![];
    for _ in 0..2 {
        started.push(
            timeout(Duration::from_millis(400), calls.recv())
                .await
                .expect("completed batch still holds Shift")
                .unwrap(),
        );
    }
    started.sort();
    assert_eq!(started, ["0", "1"]);
    send_rpc(&mut tx, &call(5, "stop_session", json!({"session_id":b}))).await;
    assert_eq!(
        timeout(Duration::from_millis(400), calls.recv())
            .await
            .unwrap()
            .unwrap(),
        "2"
    );
    release.notify_one();
    for _ in 0..2 {
        assert_eq!(
            recv_rpc(&mut rx).await["result"]["structuredContent"]["stopped"],
            true
        );
    }
    release.notify_one();
    drop(tx);
    server.await.unwrap().unwrap();
    node_server.abort();
}

#[tokio::test]
async fn retry_reaches_the_peer_that_may_still_hold_shift() {
    for action in ["stop_session", "delete_session"] {
        let serial = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let held = Arc::new(AtomicBool::new(false));
        let press = held.clone();
        let release = held.clone();
        let router=Router::new()
        .route("/node/v1/sessions",post(move|| {
            let id=serial.fetch_add(1,Ordering::SeqCst);
            async move {([("omni-device-key","ab".repeat(32))],Json(json!({"node_session_id":id.to_string()})))}
        }))
        .route("/node/v1/sessions/1/atoms",post(move || {
            press.store(true,Ordering::SeqCst);
            async {Json(json!({"receipts":[{"index":0,"op":"key_down","ok":true,"elapsed_ms":0}]}))}
        }))
        .route("/node/v1/sessions/0/stop",post(||async {Json(json!({"stopped":true}))}))
        .route("/node/v1/sessions/1/stop",post(move|| {
            let ok=count.fetch_add(1,Ordering::SeqCst)>0;
            if ok {release.store(false,Ordering::SeqCst);}
            async move {Json(json!({"stopped":ok}))}
        }));
        let (url, node_server) = spawn_router(router).await.unwrap();
        let (mut tx, mut rx, server) = connect(GuardedLocalFactory::default());
        let args = json!({"remote_node_url":url});
        let a = create(&mut tx, &mut rx, args.clone()).await;
        let b = create(&mut tx, &mut rx, args).await;
        send_rpc(
            &mut tx,
            &call(
                2,
                "execute_atoms",
                json!({"session_id":b,"atoms":[{"op":"key_down","key":"shift"}]}),
            ),
        )
        .await;
        assert_eq!(recv_rpc(&mut rx).await["result"]["isError"], false);
        assert!(held.load(Ordering::SeqCst));
        for id in [3, 4] {
            send_rpc(&mut tx, &call(id, action, json!({"session_id":a}))).await;
            let reply = recv_rpc(&mut rx).await;
            assert_eq!(reply["result"]["isError"], id == 3);
            assert_eq!(held.load(Ordering::SeqCst), id == 3);
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        drop(tx);
        server.await.unwrap().unwrap();
        node_server.abort();
    }
}

// A worker may be descheduled *inside* the first poll, after the
// cancellation select but before the device samples its own stop epoch.
struct PausedDispatch {
    inner: Arc<dyn DeviceNode>,
    entered: Notify,
    stopped: Notify,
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
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_cannot_acknowledge_across_a_suspended_device_poll() {
    check_suspended_device(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_stop_revokes_a_suspended_device_poll_before_the_driver() {
    check_suspended_device(true).await;
}

async fn check_suspended_device(remote: bool) {
    let driver = Arc::new(TrackingDriver::default());
    let (node, _slot) = LocalDeviceNode::new(Arc::new(StaticScanner::default()), driver.clone());
    let node = Arc::new(node);
    let (release, paused) = std::sync::mpsc::channel();
    let device = Arc::new(PausedDispatch {
        inner: node.clone(),
        entered: Notify::new(),
        stopped: Notify::new(),
        release: Mutex::new(paused),
    });
    let factory = FixedDeviceFactory {
        device: device.clone(),
    };
    let ((mut tx, mut rx, server), args, router) = if remote {
        let (url, srv) = spawn_router(build_node_router(Arc::new(factory)))
            .await
            .unwrap();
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
    send_rpc(&mut tx, &call(3, "stop_session", json!({"session_id":sid}))).await;
    timeout(Duration::from_secs(1), device.stopped.notified())
        .await
        .unwrap();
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
    assert!(
        node.is_action_state_clean().await,
        "late dispatch after stop: {:?}",
        driver.log.lock().unwrap()
    );
    assert!(!early);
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

mod late;
mod retirement;
