use super::{ChildKillGuard, Command, Stdio, Value, Write, require_binary};
use serde_json::json;
use std::io::Read;
use std::time::{Duration, Instant};

fn server() -> ChildKillGuard {
    ChildKillGuard(
        Command::new(require_binary("omni-cua"))
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn ping(input: &mut impl Write, id: impl Into<Value>) {
    let request = json!({"id":id.into(),"jsonrpc":"2.0","method":"ping"});
    writeln!(input, "{request}").unwrap();
}

fn exit_code(child: &mut ChildKillGuard) -> i32 {
    let start = Instant::now();
    loop {
        if let Some(result) = child.0.try_wait().unwrap() {
            return result.code().unwrap();
        }
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "MCP stayed alive after output failure"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn e2e_13_mcp_output_failure_exits_with_other_pipe_open() {
    for broken in [true, false] {
        let mut child = server();
        let mut input = child.0.stdin.take().unwrap();
        if broken {
            drop(child.0.stdout.take());
            ping(&mut input, 1);
        } else {
            ping(&mut input, "a".repeat(1024 * 1024));
            drop(input);
        }
        assert_eq!(exit_code(&mut child), 1);
        let error = std::io::read_to_string(child.0.stderr.take().unwrap()).unwrap();
        assert!(error.contains("MCP server error"), "{error}");
    }
}

#[test]
fn e2e_13_mcp_progressing_reader_can_take_longer_than_a_second_per_line() {
    let mut child = server();
    let mut input = child.0.stdin.take().unwrap();
    let id = Value::from("b".repeat(1024 * 1024));
    ping(&mut input, id.clone());
    let mut output = child.0.stdout.take().unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    let first = output.read(&mut chunk).unwrap();
    assert!(first > 0);
    bytes.extend_from_slice(&chunk[..first]);
    ping(&mut input, 2);
    drop(input);
    loop {
        let n = output.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..n]);
        std::thread::sleep(Duration::from_millis(9));
    }
    assert_eq!(exit_code(&mut child), 0);
    assert_eq!(bytes.last(), Some(&b'\n'));
    let lines = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 2);
    assert!(lines[0]["id"] == id);
    assert_eq!(lines[1]["id"], 2);
    assert!(lines.iter().all(|m| m["result"].is_object()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn e2e_13_managed_mcp_stop_does_not_cancel_another_planner() {
    use super::e2e_harness::*;
    use axum::{Router, routing::post};
    use std::io::{BufRead, BufReader};
    let mut device = MockRemoteDevice::new();
    device.png_frame = Some(|seq| grayscale(&vec![seq as u8; 640 * 400]));
    let (url, node) = spawn_http_router(build_external_device_router(device)).await;
    let (requests, mut seen) = tokio::sync::mpsc::channel(4);
    let (upstream, model) = spawn_http_router(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let requests = requests.clone();
            async move {
                requests.send(()).await.unwrap();
                std::future::pending::<String>().await
            }
        }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("models.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[roles]
planner="p"
vision="p"
[models.p]
model="isolated"
base_url="{upstream}/v1"
provider="openai_compatible"
coord_space="normalized_1"
image_max_long_edge=640
context_window=128000
stream=true
capabilities=["text","image","json","vision"]
"#
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut process = ChildKillGuard(
        Command::new(require_binary("omni-cua"))
            .arg("mcp")
            .env("OMNI_CUA_MODELS", config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = process.0.stdin.take().unwrap();
    let mut send = |id: u32, name: &str, args: Value| {
        let q = json!({"id":id,"jsonrpc":"2.0","method":"tools/call","params":{"name":name,"arguments":args}});
        writeln!(input, "{q}").unwrap();
        input.flush().unwrap();
    };
    let out = process.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            tx.send(serde_json::from_str::<Value>(&line.unwrap()).unwrap())
                .unwrap();
        }
    });
    let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut sessions = Vec::new();
    for id in 1..=2 {
        send(
            id,
            "create_session",
            json!({"remote_node_url":url,"model":{"provider":"openai_compatible","model":"mock","base_url":format!("{upstream}/v1"),"coord_space":"normalized_1000","image_max_long_edge":640,"stream":true}}),
        );
        let reply = next();
        assert_eq!(reply["id"], id, "{reply}");
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let sid = reply["result"]["structuredContent"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        send(
            id + 10,
            "run_task",
            json!({"session_id":sid,"goal":"read title","timeout_ms":15000}),
        );
        tokio::time::timeout(Duration::from_secs(5), seen.recv())
            .await
            .unwrap()
            .unwrap();
        sessions.push(sid);
    }
    for (i, sid) in sessions.iter().enumerate() {
        let stop = 21 + i as u32;
        send(stop, "stop_session", json!({"session_id":sid}));
        let mut replies = [next(), next()];
        replies.sort_by_key(|v| v["id"].as_u64());
        assert_eq!(replies[0]["id"], stop - 10);
        assert_eq!(
            replies[0]["result"]["structuredContent"]["terminal_event"]["event"],
            "task_cancelled"
        );
        assert_eq!(replies[1]["id"], stop);
        assert_eq!(replies[1]["result"]["structuredContent"]["stopped"], true);
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(120)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
    }
    drop(input);
    assert_eq!(exit_code(&mut process), 0);
    reader.join().unwrap();
    model.abort();
    node.abort();
}

#[test]
fn e2e_13_mcp_healthy_reader_receives_every_pipelined_response() {
    let mut child = server();
    let mut input = child.0.stdin.take().unwrap();
    let output = child.0.stdout.take().unwrap();
    let reader = std::thread::spawn(move || std::io::read_to_string(output).unwrap());
    let mut request = Vec::new();
    for id in 0..200 {
        ping(&mut request, id);
    }
    input.write_all(&request).unwrap();
    drop(input);
    assert_eq!(exit_code(&mut child), 0);
    let mut ids: Vec<_> = reader
        .join()
        .unwrap()
        .lines()
        .map(|line| {
            let message: Value = serde_json::from_str(line).unwrap();
            assert!(message["result"].is_object());
            message["id"].as_u64().unwrap()
        })
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (0..200).collect::<Vec<_>>());
}
