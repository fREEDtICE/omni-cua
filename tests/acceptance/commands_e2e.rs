//! E2E-02/08/13/16. Exercise the packaged commands and actual remote HTTP session.
use crate::e2e_harness::*;
use crate::require_binary;
use crate::safety_e2e::{Fault, Session};
use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

fn run(args: &[&str], input: &str) -> Output {
    let mut child = Command::new(require_binary("omni-cua"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if !input.is_empty() {
        stdin.write_all(input.as_bytes()).unwrap();
    }
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn read_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn e2e_08_builtin_skills_and_primitive_commands_are_packaged() {
    let index = read_json(&run(&["commands"], ""));
    let entries = index.as_array().unwrap();
    let contract = read_json(&run(&["--check-contract"], ""));
    let ops = contract["atom_ops"].as_array().unwrap();
    assert_eq!(ops.len(), 13);
    assert_eq!(
        entries.iter().filter(|row| row["kind"] == "atom").count(),
        13
    );
    assert_eq!(
        entries
            .iter()
            .filter(|row| row["kind"] == "composite")
            .count(),
        7
    );
    for row in entries
        .iter()
        .filter(|row| matches!(row["kind"].as_str(), Some("atom" | "composite")))
    {
        let op = row["name"].as_str().unwrap();
        assert_eq!(
            row["read_only"],
            matches!(op, "scan_device" | "scan_apps" | "clipboard_get")
        );
        assert_eq!(
            row["result"],
            if matches!(op, "scan_device" | "scan_apps") {
                "profile"
            } else {
                "receipts"
            }
        );
    }
    for op in ops {
        assert!(entries.iter().any(|row| row["name"] == *op), "{op}");
    }
    for skill in [
        "pointer",
        "keyboard",
        "clipboard",
        "device",
        "launch",
        "timing",
    ] {
        let result = run(&["skill", skill], "");
        assert!(result.status.success());
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(text.contains(&format!("name: {skill}\n")));
        assert!(text.contains("omni-cua "));
        for entry in entries.iter().filter(|row| row["skill"] == skill) {
            assert!(text.contains(entry["cli"].as_str().unwrap()), "{entry}");
        }
    }
    assert!(!run(&["skill", "../Cargo.toml"], "").status.success());
}

fn cli(url: &str, command: &str, input: Value) -> Output {
    let (server, id) = url.split_once("/v1/sessions/").unwrap();
    let mut args = vec!["--session", id, "--server", server];
    args.extend(command.split_whitespace());
    args.push("--json-stdin");
    run(&args, &input.to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_16_cli_drag_is_one_batch_and_invalid_tail_is_never_sent() {
    let dev = MockRemoteDevice::new();
    let session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    for (command, input) in [
        ("pointer invalid", json!({})),
        ("key combo", json!({"keys":[]})),
        ("key combo", json!({"keys":["shift","shift"]})),
        ("pointer up", json!({"button":"left"})),
        ("key down", json!({"key":"ctrl"})),
        (
            "atoms",
            json!({"atoms":[{"op":"key_down","key":"shift"},{"op":"sleep","ms":65000},{"op":"sleep","ms":55000},{"op":"key_up","key":"shift"}]}),
        ),
        (
            "atoms",
            json!({"atoms":[{"op":"key_down","key":"ctrl"},{"op":"key_down","key":"ctrl"},{"op":"key_up","key":"ctrl"}]}),
        ),
        (
            "pointer path",
            json!({"points":[[0.2,0.5]],"duration_ms":30}),
        ),
        (
            "pointer drag",
            json!({"from":[0.2,0.5],"to":[1.1,0.5],"duration_ms":80}),
        ),
        ("pointer click", json!({"x":0.25,"y":0.4,"session":"other"})),
        (
            "atoms",
            json!({"atoms":[{"op":"text_input","text":"do not send"},{"op":"key_down","key":{"char":"end"}}]}),
        ),
        (
            "atoms",
            json!({"atoms":[{"op":"text_input","text":"do not send"},{"op":"pointer_move","x":0.4,"y":2}]}),
        ),
    ] {
        assert!(!cli(&session.url, command, input).status.success());
        assert!(dev.received.lock().unwrap().is_empty());
    }
    let drag = cli(
        &session.url,
        "pointer drag",
        json!({"from":[0.2,0.5],"to":[0.8,0.5],"duration_ms":80}),
    );
    let response = read_json(&drag);
    let atoms = dev.received.lock().unwrap();
    let receipts = response["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), atoms.len());
    for (i, op) in atoms.iter().enumerate() {
        assert_eq!(receipts[i]["index"], i);
        assert_eq!(receipts[i]["op"], op["op"]);
    }
    assert_eq!(
        atoms.iter().filter(|a| a["op"] == "pointer_down").count(),
        1
    );
    assert_eq!(atoms.iter().filter(|a| a["op"] == "pointer_up").count(), 1);
    assert_eq!(atoms.iter().filter(|a| a["op"] == "sleep").count(), 8);
    assert_eq!(atoms.last().unwrap()["op"], "pointer_up");
}

fn emit(command: &str, args: &Value) -> Value {
    let mut argv = vec!["--emit"];
    argv.extend(command.split_whitespace());
    argv.push("--json-stdin");
    read_json(&run(&argv, &args.to_string()))
}

#[test]
fn e2e_17_examples_expand_once_and_named_tools_match_cli() {
    let index = read_json(&run(&["commands"], ""));
    for entry in index
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| matches!(row["kind"].as_str(), Some("atom" | "composite")))
    {
        let args = &entry["example"];
        let name = entry["name"].as_str().unwrap();
        let cli = emit(entry["cli"].as_str().unwrap(), args);
        assert_eq!(cli, emit(&format!("tool {name}"), args));
        let batch = cli["atoms"].as_array().unwrap();
        assert!(!batch.is_empty());
        if entry["kind"] == "atom" {
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0]["op"], name);
        }
    }
    let combo = emit("key combo", &json!({"keys":["primary",{"char":"v"}]}));
    assert_eq!(combo["atoms"][0], json!({"op":"key_down","key":"primary"}));
    assert_eq!(combo["atoms"][3], json!({"op":"key_up","key":{"char":"v"}}));
    assert_eq!(combo["atoms"][4], json!({"op":"key_up","key":"primary"}));
    let drag = read_json(&run(
        &[
            "--emit",
            "pointer",
            "drag",
            "--from",
            "0.2,0.5",
            "--to",
            "0.8,0.5",
            "--duration-ms",
            "500",
        ],
        "",
    ));
    assert_eq!(
        drag,
        emit(
            "tool drag",
            &json!({"from":[0.2,0.5],"to":[0.8,0.5],"duration_ms":500})
        )
    );
}
#[test]
fn e2e_18_user_path_preserves_every_point_and_total_duration() {
    let points = json!([[0.1, 0.6], [0.3, 0.5], [0.4, 0.65], [0.75, 0.8]]);
    let path = emit("pointer path", &json!({"points":points,"duration_ms":32}));
    let atoms = path["atoms"].as_array().unwrap();
    let positions: Vec<_> = atoms
        .iter()
        .filter(|a| a["op"] == "pointer_move")
        .map(|a| json!([a["x"], a["y"]]))
        .collect();
    assert_eq!(json!(positions), points);
    assert_eq!(
        atoms.iter().filter(|a| a["op"] == "pointer_down").count(),
        1
    );
    assert_eq!(atoms.iter().filter(|a| a["op"] == "pointer_up").count(), 1);
    assert_eq!(
        atoms.iter().filter_map(|a| a["ms"].as_u64()).sum::<u64>(),
        32
    );
    assert_eq!(atoms.last().unwrap()["op"], "pointer_up");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_13_cli_and_direct_atoms_cannot_interrupt_managed_input_but_stop_can() {
    let dev = MockRemoteDevice::new();
    let mut session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let task = session.task("wait for prompt", 4200);
    let (_, _hold) = session.turn().await;
    let response = session
        .client
        .post(format!("{}/atoms", session.url))
        .json(&json!({"atoms":[{"op":"text_input","text":"concurrent"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    assert!(
        !cli(&session.url, "key press", json!({"key":"escape"}))
            .status
            .success()
    );
    assert!(dev.received.lock().unwrap().is_empty());
    assert!(
        session
            .client
            .post(format!("{}/stop", session.url))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert_terminal(&task.await.unwrap(), "task_cancelled");
    let output = cli(&session.url, "key press", json!({"key":"escape"}));
    let result = read_json(&output);
    assert_eq!(result["receipts"].as_array().unwrap().len(), 3);
    assert_eq!(
        dev.executed_ops.lock().unwrap().as_slice(),
        ["key_down", "sleep", "key_up"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_01_device_commands_observe_the_bound_session() {
    let dev = MockRemoteDevice::new();
    let session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let raw = read_json(&cli(
        &session.url,
        "atoms",
        json!({"atoms":[{"op":"scan_device"}]}),
    ));
    assert_eq!(raw["receipts"][0]["op"], "scan_device");
    assert_eq!(dev.executed_ops.lock().unwrap().as_slice(), ["scan_device"]);
    let start = dev.scans.lock().unwrap().len();
    let profile = read_json(&cli(&session.url, "device scan", json!({})));
    assert_eq!(profile["profile"]["display"]["id"], "display_0");
    let apps = read_json(&cli(
        &session.url,
        "device apps",
        json!({"query":"missing"}),
    ));
    assert_eq!(apps["profile"]["installed_apps"], json!([]));
    assert_eq!(
        &dev.scans.lock().unwrap()[start..],
        &[
            json!({"include_installed_apps":false}),
            json!({"include_installed_apps":true,"app_query":"missing"}),
        ]
    );
    assert_eq!(dev.received.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_17_raw_batch_covers_every_wire_atom_with_matching_receipts() {
    let dev = MockRemoteDevice::new();
    let session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let mut atoms = Vec::new();
    for item in read_json(&run(&["commands"], "")).as_array().unwrap() {
        if item["kind"] == "atom" {
            let batch = emit(item["cli"].as_str().unwrap(), &item["example"]);
            atoms.push(batch["atoms"][0].clone());
        }
    }
    assert_eq!(atoms.len(), 13);
    let response = read_json(&cli(&session.url, "atoms", json!({"atoms":atoms})));
    assert_eq!(*dev.received.lock().unwrap(), atoms);
    let receipts = response["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), atoms.len());
    for (i, atom) in atoms.iter().enumerate() {
        assert_eq!(receipts[i]["index"], i);
        assert_eq!(receipts[i]["op"], atom["op"]);
        assert_eq!(receipts[i]["ok"], true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_01_invalid_launch_target_rejects_the_whole_batch_before_dispatch() {
    let dev = MockRemoteDevice::new();
    let session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    for (kind, value) in [
        ("url", "not a url"),
        ("url", "https://"),
        ("url", "https://exa\nmple.org"),
        ("app_id", "--version"),
        ("app_id", "app\u{0}id"),
    ] {
        let body = json!({"atoms":[{"op":"clipboard_set","text":"unchanged"},{"op":"os_open","target":{"kind":kind,"value":value}}]});
        let execution = cli(&session.url, "atoms", body.clone());
        assert!(
            !execution.status.success(),
            "{kind} unexpectedly dispatched"
        );
        assert!(dev.received.lock().unwrap().is_empty());
        assert!(
            !run(
                &["--emit", "tool", "execute_atoms", "--json-stdin"],
                &body.to_string()
            )
            .status
            .success()
        );
    }
    let good = cli(
        &session.url,
        "open",
        json!({"target":{"kind":"url","value":"https://example.org/path"}}),
    );
    assert_eq!(read_json(&good)["receipts"][0]["op"], "os_open");
    assert_eq!(dev.executed_ops.lock().unwrap().as_slice(), ["os_open"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_13_stop_cancels_direct_input_and_prevents_late_success() {
    let dev = MockRemoteDevice::with_block_atoms(true);
    let session =
        Session::attach(build_external_device_router(dev.clone()), Fault::default()).await;
    let url = session.url.clone();
    let pending =
        tokio::task::spawn_blocking(move || cli(&url, "key press", json!({"key":"escape"})));
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        dev.atom_started.notified(),
    )
    .await
    .unwrap();
    let concurrent = session
        .client
        .post(format!("{}/tasks", session.url))
        .json(&json!({"goal":"test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(concurrent.status(), reqwest::StatusCode::CONFLICT);
    assert!(
        session
            .client
            .post(format!("{}/stop", session.url))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert!(dev.stop_calls.load(std::sync::atomic::Ordering::SeqCst) > 0);
    dev.atom_release.notify_one();
    let output = tokio::time::timeout(std::time::Duration::from_secs(3), pending)
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("stopped"));
}
