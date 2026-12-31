use async_trait::async_trait;
use omni_cua_action::macos::keymap::keycode_to_macos;
use omni_cua_action::{ActionDriver, ActionExecError, BatchRunner};
use omni_cua_harness_tests::{FixedDeviceFactory, StaticScanner, spawn_router};
use omni_cua_node_server::build_node_router;
use omni_cua_protocol::DeviceEndpoint;
use omni_cua_protocol::{AtomErrorCode, AtomOp, KeyCode, PointerButton};
use omni_cua_runtime::{DeviceNode, LocalDeviceNode, build_router, commands, serve_mcp_io};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::Notify;

#[derive(Debug, Default)]
struct PlatformKeyDriver {
    executed: Mutex<Vec<AtomOp>>,
}

fn platform_check(op: &AtomOp) -> Result<(), ActionExecError> {
    match op {
        AtomOp::KeyDown { key } | AtomOp::KeyUp { key } => keycode_to_macos(key).map(|_| ()),
        AtomOp::PointerDown { button, pointer_id } | AtomOp::PointerUp { button, pointer_id } => {
            if *pointer_id != 0 {
                return Err(ActionExecError::Driver {
                    code: AtomErrorCode::UnsupportedOnPlatform,
                    message: format!("pointer_id {pointer_id} unsupported"),
                });
            }
            if *button == PointerButton::Touch {
                return Err(ActionExecError::Driver {
                    code: AtomErrorCode::UnsupportedOnPlatform,
                    message: "touch unsupported".into(),
                });
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[async_trait]
impl ActionDriver for PlatformKeyDriver {
    fn validate_down(&self, op: &AtomOp) -> Result<(), ActionExecError> {
        if matches!(op, AtomOp::PointerDown { .. } | AtomOp::KeyDown { .. }) {
            platform_check(op)?;
        }
        Ok(())
    }

    fn validate_batch(&self, batch: &[AtomOp]) -> Result<(), ActionExecError> {
        for op in batch {
            platform_check(op)?;
        }
        Ok(())
    }

    async fn execute_atom(&self, op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        platform_check(op)?;
        self.executed.lock().unwrap().push(op.clone());
        Ok(None)
    }
}

fn executed(driver: &PlatformKeyDriver) -> Vec<AtomOp> {
    driver.executed.lock().unwrap().clone()
}

#[tokio::test]
async fn key_batch_preflights_whole_batch_before_first_side_effect() {
    let unsupported = [
        KeyCode::Char('\r'),
        KeyCode::Char('\n'),
        KeyCode::Char('中'),
        KeyCode::Back,
        KeyCode::Recents,
    ];
    for key in unsupported {
        for is_down in [true, false] {
            let driver = Arc::new(PlatformKeyDriver::default());
            let runner = BatchRunner::new(Arc::clone(&driver));
            let bad = if is_down {
                AtomOp::KeyDown { key: key.clone() }
            } else {
                AtomOp::KeyUp { key: key.clone() }
            };
            let batch = vec![
                AtomOp::TextInput {
                    text: "2+34".to_string(),
                },
                bad,
            ];
            let result = runner.execute_batch(&batch).await;
            assert!(
                matches!(
                    result,
                    Err(ActionExecError::Driver {
                        code: AtomErrorCode::UnsupportedOnPlatform,
                        ..
                    })
                ),
                "expected structured UNSUPPORTED_ON_PLATFORM for {key:?} down={is_down}, got {result:?}"
            );
            assert!(
                executed(&driver).is_empty(),
                "preflight rejected batch must leave zero prefix effects for {key:?} down={is_down}: {:?}",
                executed(&driver)
            );
            assert!(runner.is_state_clean().await);
        }
    }
}

#[tokio::test]
async fn key_batch_interrupted_before_preflight_returns_emergency_stopped() {
    let driver = Arc::new(PlatformKeyDriver::default());
    let runner = BatchRunner::new(Arc::clone(&driver));
    let result = runner
        .execute_until(
            &[
                AtomOp::Sleep { ms: 2 },
                AtomOp::KeyUp {
                    key: KeyCode::Char('\r'),
                },
            ],
            || std::future::ready(()),
        )
        .await;
    assert_eq!(result, Err(ActionExecError::EmergencyStopped));
    assert!(executed(&driver).is_empty());
}

#[derive(Debug)]
struct BlockingPreflightDriver {
    entered: Arc<Notify>,
    release: Arc<Barrier>,
    executed: AtomicUsize,
}

impl BlockingPreflightDriver {
    fn new() -> Self {
        Self {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Barrier::new(2)),
            executed: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ActionDriver for BlockingPreflightDriver {
    fn validate_batch(&self, batch: &[AtomOp]) -> Result<(), ActionExecError> {
        self.entered.notify_one();
        self.release.wait();
        batch.iter().try_for_each(platform_check)
    }

    async fn execute_atom(&self, _op: &AtomOp) -> Result<Option<String>, ActionExecError> {
        self.executed.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_batch_emergency_stop_during_preflight_delivers_no_first_op() {
    for first_op in [
        AtomOp::TextInput {
            text: "never".to_string(),
        },
        AtomOp::ClipboardSet {
            text: "never".to_string(),
        },
        AtomOp::KeyUp {
            key: KeyCode::Enter,
        },
    ] {
        let driver = Arc::new(BlockingPreflightDriver::new());
        let runner = Arc::new(BatchRunner::new(Arc::clone(&driver)));
        let batch = vec![
            first_op,
            AtomOp::KeyUp {
                key: KeyCode::Enter,
            },
        ];
        let run_runner = Arc::clone(&runner);
        let handle = tokio::spawn(async move { run_runner.execute_batch(&batch).await });
        tokio::time::timeout(Duration::from_secs(5), driver.entered.notified())
            .await
            .expect("preflight must start");
        runner.emergency_stop().await;
        driver.release.wait();
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("batch must finish")
            .unwrap();
        assert_eq!(outcome, Err(ActionExecError::EmergencyStopped));
        assert_eq!(driver.executed.load(Ordering::SeqCst), 0);
        assert!(runner.is_state_clean().await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_batch_interrupted_during_preflight_delivers_no_first_op() {
    let text = AtomOp::TextInput {
        text: "never".into(),
    };
    for (first_op, last_key) in [
        (text.clone(), KeyCode::Enter),
        (
            AtomOp::ClipboardSet {
                text: "never".into(),
            },
            KeyCode::Enter,
        ),
        (
            AtomOp::KeyUp {
                key: KeyCode::Enter,
            },
            KeyCode::Enter,
        ),
        (text, KeyCode::Back),
    ] {
        let driver = Arc::new(BlockingPreflightDriver::new());
        let runner = Arc::new(BatchRunner::new(Arc::clone(&driver)));
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&cancelled);
        let batch = vec![first_op, AtomOp::KeyUp { key: last_key }];
        let handle = tokio::spawn(async move {
            runner
                .execute_until(&batch, move || {
                    let stop_flag = Arc::clone(&stop_flag);
                    async move {
                        if stop_flag.load(Ordering::SeqCst) {
                            return;
                        }
                        std::future::pending::<()>().await
                    }
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), driver.entered.notified())
            .await
            .expect("preflight must start");
        cancelled.store(true, Ordering::SeqCst);
        driver.release.wait();
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("batch must finish")
            .unwrap();
        assert_eq!(outcome, Err(ActionExecError::EmergencyStopped));
        assert_eq!(driver.executed.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn key_batch_valid_enter_text_and_cjk_continue_success() {
    let driver = Arc::new(PlatformKeyDriver::default());
    let runner = BatchRunner::new(Arc::clone(&driver));
    let batch = vec![
        AtomOp::TextInput {
            text: "你好 abc 2+34".to_string(),
        },
        AtomOp::KeyDown {
            key: KeyCode::Enter,
        },
        AtomOp::KeyUp {
            key: KeyCode::Enter,
        },
        AtomOp::KeyDown {
            key: KeyCode::Char('a'),
        },
        AtomOp::KeyUp {
            key: KeyCode::Char('a'),
        },
    ];
    let receipts = runner.execute_batch(&batch).await.unwrap();
    assert_eq!(receipts.len(), batch.len());
    assert_eq!(executed(&driver), batch);
    assert!(runner.is_state_clean().await);
}

#[tokio::test]
async fn key_batch_preflight_failure_releases_previously_held_inputs() {
    let driver = Arc::new(PlatformKeyDriver::default());
    let runner = BatchRunner::new(Arc::clone(&driver));
    runner
        .execute_batch(&[AtomOp::KeyDown {
            key: KeyCode::Shift,
        }])
        .await
        .unwrap();
    assert!(!runner.is_state_clean().await);

    let result = runner
        .execute_batch(&[
            AtomOp::TextInput {
                text: "must-not-run".to_string(),
            },
            AtomOp::KeyUp {
                key: KeyCode::Char('\r'),
            },
        ])
        .await;
    assert!(matches!(
        result,
        Err(ActionExecError::Driver {
            code: AtomErrorCode::UnsupportedOnPlatform,
            ..
        })
    ));
    assert!(runner.is_state_clean().await);
    let log = executed(&driver);
    assert!(
        !log.contains(&AtomOp::TextInput {
            text: "must-not-run".to_string()
        }),
        "rejected batch must not execute its prefix: {log:?}"
    );
    assert_eq!(
        log.iter()
            .filter(|op| matches!(
                op,
                AtomOp::KeyUp {
                    key: KeyCode::Shift
                }
            ))
            .count(),
        1,
        "existing cleanup chain must release previously held keys: {log:?}"
    );
}

#[test]
fn platform_keymap_rejects_control_and_non_ascii_but_accepts_enter() {
    for unsupported in [
        KeyCode::Char('\r'),
        KeyCode::Char('\n'),
        KeyCode::Char('中'),
        KeyCode::Back,
        KeyCode::Recents,
    ] {
        assert!(matches!(
            keycode_to_macos(&unsupported),
            Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                ..
            })
        ));
    }
    assert_eq!(keycode_to_macos(&KeyCode::Enter).unwrap().keycode, 0x24);
    assert_eq!(keycode_to_macos(&KeyCode::Char('a')).unwrap().keycode, 0x00);
}

#[test]
fn model_command_compiler_rejects_control_char_keys_without_blocking_text() {
    for (name, args) in [
        ("press_key", json!({"key":{"char":"\r"}})),
        ("press_key", json!({"key":{"char":"\n"}})),
        ("press_key", json!({"key":{"char":"\t"}})),
        ("key_down", json!({"key":{"char":"\n"}})),
        ("key_combo", json!({"keys":["primary",{"char":"\r"}]})),
        (
            "execute_atoms",
            json!({"atoms":[
                {"op":"text_input","text":"2+34"},
                {"op":"key_down","key":{"char":"\r"}},
                {"op":"key_up","key":{"char":"\r"}}
            ]}),
        ),
    ] {
        assert!(
            commands::compile(name, args).is_err(),
            "{name} must reject control character key"
        );
    }
    for (name, args) in [
        ("press_key", json!({"key":"enter"})),
        ("press_key", json!({"key":{"char":"a"}})),
        ("key_combo", json!({"keys":["primary",{"char":"a"}]})),
        ("text_input", json!({"text":"你好 abc 123"})),
    ] {
        assert!(
            commands::compile(name, args).is_ok(),
            "{name} must stay valid"
        );
    }
    // Generic command compilation must not hardcode platform-specific remote key support.
    assert!(commands::compile("press_key", json!({"key":{"char":"中"}})).is_ok());
}

fn model_config() -> Value {
    json!({
        "provider":"deepseek",
        "model":"test",
        "base_url":"https://api.deepseek.com/v1",
        "coord_space":"normalized_1000",
        "image_max_long_edge":640,
        "stream":true
    })
}

fn bad_key_batch() -> Value {
    json!({"atoms":[
        {"op":"text_input","text":"2+34"},
        {"op":"key_down","key":{"char":"\r"}},
        {"op":"key_up","key":{"char":"\r"}}
    ]})
}

fn valid_key_batch() -> Vec<AtomOp> {
    vec![
        AtomOp::TextInput {
            text: "你好 ok".to_string(),
        },
        AtomOp::KeyDown {
            key: KeyCode::Enter,
        },
        AtomOp::KeyUp {
            key: KeyCode::Enter,
        },
    ]
}

#[tokio::test]
async fn direct_http_atom_path_preflights_whole_batch_and_accepts_valid_enter_text() {
    let driver = Arc::new(PlatformKeyDriver::default());
    let (node, _slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::clone(&driver));
    let device = Arc::new(node) as Arc<dyn DeviceNode>;
    let (api, server) = spawn_router(build_router(Arc::new(FixedDeviceFactory { device })))
        .await
        .unwrap();
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{api}/v1/sessions"))
        .json(&json!({"endpoint": DeviceEndpoint::LocalDesktop, "model": model_config()}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap();

    let rejected = client
        .post(format!("{api}/v1/sessions/{sid}/atoms"))
        .json(&bad_key_batch())
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::NOT_IMPLEMENTED);
    let body: Value = rejected.json().await.unwrap();
    assert_eq!(body["error_code"], "UNSUPPORTED_ON_PLATFORM");
    assert!(executed(&driver).is_empty());

    let good = valid_key_batch();
    let accepted = client
        .post(format!("{api}/v1/sessions/{sid}/atoms"))
        .json(&json!({"atoms": good}))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), reqwest::StatusCode::OK);
    let body: Value = accepted.json().await.unwrap();
    assert_eq!(body["receipts"].as_array().unwrap().len(), good.len());
    assert_eq!(executed(&driver), good);
    server.abort();
}

#[tokio::test]
async fn remote_node_atom_route_preflights_whole_batch_and_accepts_valid_enter_text() {
    let driver = Arc::new(PlatformKeyDriver::default());
    let (node, _slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::clone(&driver));
    let device = Arc::new(node) as Arc<dyn DeviceNode>;
    let (url, server) = spawn_router(build_node_router(Arc::new(FixedDeviceFactory { device })))
        .await
        .unwrap();
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{url}/node/v1/sessions"))
        .json(&json!({"endpoint": DeviceEndpoint::LocalDesktop}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let nsid = created["node_session_id"].as_str().unwrap();

    let rejected = client
        .post(format!("{url}/node/v1/sessions/{nsid}/atoms"))
        .json(&bad_key_batch())
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::NOT_IMPLEMENTED);
    let body: Value = rejected.json().await.unwrap();
    assert_eq!(body["error_code"], "UNSUPPORTED_ON_PLATFORM");
    assert!(executed(&driver).is_empty());

    let good = valid_key_batch();
    let accepted = client
        .post(format!("{url}/node/v1/sessions/{nsid}/atoms"))
        .json(&json!({"atoms": good}))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), reqwest::StatusCode::OK);
    let body: Value = accepted.json().await.unwrap();
    assert_eq!(body["receipts"].as_array().unwrap().len(), good.len());
    assert_eq!(executed(&driver), good);
    server.abort();
}

async fn send_rpc(writer: &mut DuplexStream, msg: &Value) {
    let mut line = serde_json::to_string(msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn recv_rpc(reader: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    let n = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_line(&mut line),
    )
    .await
    .expect("timed out reading MCP response")
    .unwrap();
    assert!(n > 0, "unexpected MCP EOF");
    serde_json::from_str(line.trim()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_execute_atoms_preflights_whole_batch_and_accepts_valid_enter_text() {
    let driver = Arc::new(PlatformKeyDriver::default());
    let (node, _slot) =
        LocalDeviceNode::new(Arc::new(StaticScanner::default()), Arc::clone(&driver));
    let device = Arc::new(node) as Arc<dyn DeviceNode>;
    let (mut client_tx, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let mut reader = BufReader::new(client_rx);
    let server = tokio::spawn(serve_mcp_io(
        Arc::new(FixedDeviceFactory { device }),
        server_rx,
        server_tx,
    ));

    send_rpc(
        &mut client_tx,
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
    )
    .await;
    let _ = recv_rpc(&mut reader).await;
    send_rpc(
        &mut client_tx,
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"create_session","arguments":{
                "endpoint":DeviceEndpoint::LocalDesktop,"model":model_config()
            }}
        }),
    )
    .await;
    let created = recv_rpc(&mut reader).await;
    assert_eq!(created["result"]["isError"], false);
    let sid = created["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"execute_atoms","arguments":{
                "session_id":sid,"atoms":bad_key_batch()["atoms"]
            }}
        }),
    )
    .await;
    let rejected = recv_rpc(&mut reader).await;
    assert_eq!(rejected["result"]["isError"], true);
    assert_eq!(
        rejected["result"]["structuredContent"]["error_code"],
        "UNSUPPORTED_ON_PLATFORM"
    );
    assert!(executed(&driver).is_empty());

    let good = valid_key_batch();
    send_rpc(
        &mut client_tx,
        &json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"execute_atoms","arguments":{
                "session_id":sid,"atoms":good
            }}
        }),
    )
    .await;
    let accepted = recv_rpc(&mut reader).await;
    assert_eq!(accepted["result"]["isError"], false);
    assert_eq!(
        accepted["result"]["structuredContent"]["receipts"]
            .as_array()
            .unwrap()
            .len(),
        good.len()
    );
    assert_eq!(executed(&driver), good);
    drop(client_tx);
    server.abort();
}

#[cfg(target_os = "macos")]
#[test]
fn macos_driver_preflight_is_pure_and_rejects_unmappable_keys_before_io() {
    use omni_cua_action::MacosActionDriver;
    use omni_cua_protocol::{DisplayInfo, Rotation};

    let display = DisplayInfo {
        id: Some("display_0".to_string()),
        is_primary: true,
        origin: [0, 0],
        logical_size: [1440, 900],
        physical_size: [2880, 1800],
        scale_factor: 2.0,
        rotation: Rotation::Deg0,
    };
    let driver = MacosActionDriver::new(display).unwrap();
    for op in [
        AtomOp::KeyDown {
            key: KeyCode::Char('\r'),
        },
        AtomOp::KeyUp {
            key: KeyCode::Char('\n'),
        },
        AtomOp::KeyDown {
            key: KeyCode::Char('中'),
        },
        AtomOp::KeyUp { key: KeyCode::Back },
        AtomOp::PointerDown {
            button: PointerButton::Touch,
            pointer_id: 0,
        },
    ] {
        assert!(matches!(
            driver.validate_batch(std::slice::from_ref(&op)),
            Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                ..
            })
        ));
    }
    assert!(
        driver
            .validate_batch(&[AtomOp::TextInput {
                text: "你好 abc 2+34".to_string(),
            }])
            .is_ok()
    );
    let enter = driver.validate_batch(&[
        AtomOp::KeyDown {
            key: KeyCode::Enter,
        },
        AtomOp::KeyUp {
            key: KeyCode::Enter,
        },
    ]);
    if MacosActionDriver::is_accessibility_trusted() {
        assert!(enter.is_ok());
    } else {
        assert!(matches!(
            enter,
            Err(ActionExecError::Driver {
                code: AtomErrorCode::PermissionDenied,
                ..
            })
        ));
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_driver_batch_interrupted_before_preflight_stops_without_io() {
    use omni_cua_action::MacosActionDriver;
    use omni_cua_protocol::{DisplayInfo, Rotation};

    let display = DisplayInfo {
        id: Some("display_0".to_string()),
        is_primary: true,
        origin: [0, 0],
        logical_size: [1440, 900],
        physical_size: [2880, 1800],
        scale_factor: 2.0,
        rotation: Rotation::Deg0,
    };
    let driver = Arc::new(MacosActionDriver::new(display).unwrap());
    let runner = BatchRunner::new(Arc::clone(&driver));
    let result = runner
        .execute_until(
            &[
                AtomOp::Sleep { ms: 2 },
                AtomOp::KeyUp {
                    key: KeyCode::Char('\r'),
                },
            ],
            || std::future::ready(()),
        )
        .await;
    assert_eq!(result, Err(ActionExecError::EmergencyStopped));
    assert!(runner.is_state_clean().await);
}
