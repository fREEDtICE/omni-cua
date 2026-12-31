//! Hard Mechanical Defense #1: True Black-Box Binary Acceptance Suite.
//!
//! Statically forbidden from importing internal engine crates (`omni_cua_capture`,
//! `omni_cua_action`, `omni_cua_model`, `omni_cua_runtime`, `omni_cua_node_server`)
//! or out-of-tree `#[path = ...]` / `include!(`. Always spawns real compiled workspace binaries.

mod commands_e2e;
mod completion_e2e;
mod e2e_harness;
#[cfg(all(target_os = "macos", feature = "live-device"))]
mod live_macos;
mod mcp_stdio;
mod native_tools;
mod node_security_e2e;
mod number_shuffle;
mod planner;
mod playbook;
mod private_trace;
mod safety_e2e;
mod session_e2e;
mod steer_e2e;
mod user_evidence;

use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn target_bin_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("resolve current test exe");
    // Support both classic `target/<profile>/deps/<bin>` and Cargo 1.100+ `target/<profile>/build/<pkg>/<hash>/out/<bin>`.
    for ancestor in exe.ancestors() {
        if let Some(name) = ancestor.file_name().and_then(|s| s.to_str())
            && matches!(name, "debug" | "release")
        {
            return ancestor.to_path_buf();
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target")
        .join("debug")
}

fn require_binary(name: &str) -> PathBuf {
    let bin_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path = target_bin_dir().join(bin_name);
    assert!(
        path.is_file(),
        "compiled binary missing at {}; run `cargo build -p omni-cua-runtime -p omni-cua-node-server` first",
        path.display()
    );
    path
}

#[test]
fn blackbox_omni_cua_binary_exposes_v11_contract_and_zero_failpoints_default() {
    let bin = require_binary("omni-cua");
    let output = Command::new(&bin)
        .arg("--check-contract")
        .output()
        .expect("spawn omni-cua --check-contract");
    assert!(
        output.status.success(),
        "omni-cua failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: Value = serde_json::from_slice(&output.stdout).expect("parse contract JSON");
    assert_eq!(json["binary"], "omni-cua");
    assert_eq!(json["protocol_version"], "1.1");
    assert_eq!(json["atom_primitive_count"], 13);
    assert_eq!(json["atom_ops"].as_array().unwrap().len(), 13);
    assert_eq!(json["providers"].as_array().unwrap().len(), 3);
    assert_eq!(json["failpoints_enabled"], false);
}

#[test]
fn blackbox_omni_cua_binary_redacts_api_keys_and_bearer_tokens_from_stdin() {
    let bin = require_binary("omni-cua");
    let mut child = Command::new(&bin)
        .arg("--redact-stdin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn omni-cua --redact-stdin");

    let secret_line = "Authorization: Bearer super_secret_token_987654321 \
         lower=bearer   lower_secret_987654321 \
         key=sk-testsecret987654321 benign=task-manager_service,desk-dive-capture\n";
    child
        .stdin
        .take()
        .unwrap()
        .write_all(secret_line.as_bytes())
        .unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("[REDACTED]"));
    assert!(!stdout.contains("super_secret_token_987654321"));
    assert!(!stdout.contains("lower_secret_987654321"));
    assert!(!stdout.contains("sk-testsecret987654321"));
    assert!(stdout.contains("task-manager_service,desk-dive-capture"));
}

#[test]
fn blackbox_node_server_binary_reports_healthy_device_node_role() {
    let bin = require_binary("omni-cua-node-server");
    let output = Command::new(&bin)
        .arg("--health-check")
        .output()
        .expect("spawn omni-cua-node-server --health-check");
    assert!(
        output.status.success(),
        "omni-cua-node-server failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: Value = serde_json::from_slice(&output.stdout).expect("parse health JSON");
    assert_eq!(json["binary"], "omni-cua-node-server");
    assert_eq!(json["role"], "device_node_server");
    assert_eq!(json["protocol_version"], "1.1");
    assert_eq!(json["atom_primitive_count"], 13);
    assert_eq!(json["failpoints_enabled"], false);
}

struct ChildKillGuard(std::process::Child);

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn blackbox_omni_cua_serve_health_validation_and_honest_unwired_rejection() {
    use std::io::{BufRead, BufReader};
    let bin = require_binary("omni-cua");
    let mut child = Command::new(&bin)
        .args(["serve", "--bind", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn omni-cua serve");

    let stdout = child.stdout.take().expect("capture serve stdout");
    let _guard = ChildKillGuard(child);
    let mut reader = BufReader::new(stdout);
    let mut banner = String::new();
    reader
        .read_line(&mut banner)
        .expect("read server listening banner");
    let base_url = banner
        .trim()
        .strip_prefix("omni-cua listening on ")
        .expect("expected listening URL banner")
        .to_string();

    let client = reqwest::Client::new();
    let health_resp = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .expect("GET /health");
    assert_eq!(health_resp.status(), reqwest::StatusCode::OK);
    let health: Value = health_resp.json().await.expect("parse health JSON");
    assert_eq!(health["binary"], "omni-cua");
    assert_eq!(health["protocol_version"], "1.1");
    assert_eq!(health["atom_primitive_count"], 13);
    assert_eq!(health["failpoints_enabled"], false);

    // 1. Raw secret in api_key_env must be rejected with 400 and never echoed back.
    let bad_resp = client
        .post(format!("{base_url}/v1/sessions"))
        .json(&serde_json::json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "base_url": "https://api.deepseek.com/v1",
                "api_key_env": "sk-rawsecret999999999",
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true
            }
        }))
        .send()
        .await
        .expect("POST /v1/sessions invalid secret");
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let bad_body = bad_resp.text().await.unwrap();
    assert!(!bad_body.contains("sk-rawsecret999999999"));

    // 2. Valid config against unwired AndroidScrcpy must honestly return 501 (zero fake success).
    let unwired_resp = client
        .post(format!("{base_url}/v1/sessions"))
        .json(&serde_json::json!({
            "endpoint": {
                "kind": "android_scrcpy",
                "video_addr": "127.0.0.1:27183",
                "control_addr": "127.0.0.1:27184",
                "adb_target": "emulator-5554"
            },
            "model": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "base_url": "https://api.deepseek.com/v1",
                "api_key_env": "DEEPSEEK_API_KEY",
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true
            }
        }))
        .send()
        .await
        .expect("POST /v1/sessions unwired endpoint");
    assert_eq!(unwired_resp.status(), reqwest::StatusCode::NOT_IMPLEMENTED);
    let unwired_json: Value = unwired_resp.json().await.unwrap();
    assert_eq!(unwired_json["error_code"], "UNSUPPORTED_ON_PLATFORM");

    // 3. LocalDesktop is wired on macOS (returns 201 / 403 PERMISSION_DENIED / 503 DEVICE_DISCONNECTED,
    //    never 501 UNSUPPORTED_ON_PLATFORM) and honestly 501 on not-yet-wired OSes.
    let local_resp = client
        .post(format!("{base_url}/v1/sessions"))
        .json(&serde_json::json!({
            "endpoint": { "kind": "local_desktop" },
            "model": {
                "provider": "deepseek",
                "model": "deepseek-flash",
                "base_url": "https://api.deepseek.com/v1",
                "api_key_env": "DEEPSEEK_API_KEY",
                "coord_space": "normalized_1000",
                "image_max_long_edge": 1280,
                "stream": true
            }
        }))
        .send()
        .await
        .expect("POST /v1/sessions local_desktop");
    #[cfg(target_os = "macos")]
    {
        let status = local_resp.status();
        assert_ne!(
            status,
            reqwest::StatusCode::NOT_IMPLEMENTED,
            "macOS LocalDesktop must be wired rather than returning 501"
        );
        let body: Value = local_resp.json().await.unwrap();
        if status == reqwest::StatusCode::CREATED {
            let sid = body["session_id"].as_str().expect("session_id");
            let scan_resp = client
                .get(format!("{base_url}/v1/sessions/{sid}/scan"))
                .send()
                .await
                .expect("GET /v1/sessions/{id}/scan");
            assert_eq!(scan_resp.status(), reqwest::StatusCode::OK);
            let scan_json: Value = scan_resp.json().await.unwrap();
            assert_eq!(scan_json["profile"]["os"], "macos");

            let del_resp = client
                .delete(format!("{base_url}/v1/sessions/{sid}"))
                .send()
                .await
                .expect("DELETE /v1/sessions/{id}");
            assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
        } else if status == reqwest::StatusCode::FORBIDDEN {
            assert_eq!(body["error_code"], "PERMISSION_DENIED");
        } else if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(body["error_code"], "DEVICE_DISCONNECTED");
        } else {
            panic!("unexpected macOS LocalDesktop status {status}: {body}");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(local_resp.status(), reqwest::StatusCode::NOT_IMPLEMENTED);
        let local_json: Value = local_resp.json().await.unwrap();
        assert_eq!(local_json["error_code"], "UNSUPPORTED_ON_PLATFORM");
    }

    // 4. Unknown session must return 404.
    let missing_resp = client
        .post(format!("{base_url}/v1/sessions/sess_missing/stop"))
        .send()
        .await
        .expect("POST /v1/sessions/sess_missing/stop");
    assert_eq!(missing_resp.status(), reqwest::StatusCode::NOT_FOUND);
}

#[test]
fn blackbox_omni_cua_validates_deepseek_qwen_byom_toml_configs() {
    let bin = require_binary("omni-cua");
    let tmp_dir = std::env::temp_dir().join(format!("omni_cua_bb_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let cases = [
        (
            "deepseek.toml",
            "[model]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\nbase_url = \"https://api.deepseek.com/v1\"\napi_key_env = \"DEEPSEEK_API_KEY\"\ncoord_space = \"normalized_1000\"\nimage_max_long_edge = 1280\nstream = true\n",
            "deepseek",
        ),
        (
            "qwen.toml",
            "[model]\nprovider = \"qwen\"\nmodel = \"qwen3-vl-flash\"\nbase_url = \"https://dashscope.aliyuncs.com/compatible-mode/v1\"\napi_key_env = \"DASHSCOPE_API_KEY\"\ncoord_space = \"normalized_1000\"\nimage_max_long_edge = 1280\nstream = true\n",
            "qwen",
        ),
        (
            "byom.toml",
            "[model]\nprovider = \"openai_compatible\"\nmodel = \"custom-vl\"\nbase_url = \"http://127.0.0.1:8000/v1\"\ncoord_space = \"pixel_resized\"\nimage_max_long_edge = 1280\nstream = false\n",
            "openai_compatible",
        ),
        (
            "ollama_custom_bounds.toml",
            "[model]\nprovider = \"openai_compatible\"\nmodel = \"qwen2.5vl:7b\"\nbase_url = \"http://127.0.0.1:11434/v1\"\ncoord_space = \"pixel_resized\"\nimage_max_long_edge = 1280\nstream = true\nrequest_timeout_secs = 180\ncontext_window = 32768\nmax_context_images = 4\ncompaction_mode = \"deterministic\"\ncompaction_trigger_ratio = 0.75\nkeep_recent_images = 2\n",
            "openai_compatible",
        ),
    ];

    for (file, content, expected_provider) in cases {
        let path = tmp_dir.join(file);
        std::fs::write(&path, content).unwrap();
        let output = Command::new(&bin)
            .arg("--validate-model-config")
            .arg(&path)
            .output()
            .expect("spawn --validate-model-config");
        assert!(
            output.status.success(),
            "expected valid config for {file}, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["provider"], expected_provider);
    }

    for (file, bad_field) in [
        ("bad_timeout.toml", "request_timeout_secs = 0"),
        ("bad_context_window.toml", "context_window = 0"),
        ("bad_context_images.toml", "max_context_images = 0"),
        ("bad_trigger_ratio.toml", "compaction_trigger_ratio = 1.5"),
        ("bad_keep_images.toml", "keep_recent_images = 0"),
        (
            "bad_keep_gt_max.toml",
            "max_context_images = 2\nkeep_recent_images = 3",
        ),
    ] {
        let path = tmp_dir.join(file);
        std::fs::write(
            &path,
            format!(
                "[model]\nprovider = \"openai_compatible\"\nmodel = \"qwen2.5vl:7b\"\nbase_url = \"http://127.0.0.1:11434/v1\"\ncoord_space = \"pixel_resized\"\nimage_max_long_edge = 1280\nstream = true\n{bad_field}\n"
            ),
        )
        .unwrap();
        let out = Command::new(&bin)
            .arg("--validate-model-config")
            .arg(&path)
            .output()
            .expect("spawn --validate-model-config invalid bounds");
        assert!(
            !out.status.success(),
            "expected rejection for {file} ({bad_field})"
        );
    }

    let bad_path = tmp_dir.join("bad_secret.toml");
    std::fs::write(
        &bad_path,
        "[model]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\nbase_url = \"https://api.deepseek.com/v1\"\napi_key_env = \"sk-plaintext123456789\"\ncoord_space = \"normalized_1000\"\nimage_max_long_edge = 1280\nstream = true\n",
    )
    .unwrap();
    let bad_out = Command::new(&bin)
        .arg("--validate-model-config")
        .arg(&bad_path)
        .output()
        .expect("spawn --validate-model-config bad");
    assert!(!bad_out.status.success());
    let stderr = String::from_utf8_lossy(&bad_out.stderr);
    assert!(!stderr.contains("sk-plaintext123456789"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

fn spawn_listening_binary(bin_name: &str, args: &[&str], prefix: &str) -> (String, ChildKillGuard) {
    use std::io::{BufRead, BufReader};
    let bin = require_binary(bin_name);
    let mut child = Command::new(&bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {bin_name}: {e}"));
    let stdout = child.stdout.take().expect("capture stdout");
    let guard = ChildKillGuard(child);
    let mut banner = String::new();
    BufReader::new(stdout)
        .read_line(&mut banner)
        .expect("read listening banner");
    let url = banner
        .trim()
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("expected banner starting with '{prefix}', got '{banner}'"))
        .to_string();
    (url, guard)
}

#[tokio::test]
async fn blackbox_dual_process_omni_cua_to_node_server_remote_lifecycle() {
    // 1. Spawn both real compiled binaries over real TCP loopback.
    let (node_url, node_guard) = spawn_listening_binary(
        "omni-cua-node-server",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua-node-server listening on ",
    );
    let mut node_guard = Some(node_guard);
    let (api_url, _api_guard) = spawn_listening_binary(
        "omni-cua",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua listening on ",
    );

    let client = reqwest::Client::new();

    // 3. Real HTTP `/health` on `omni-cua-node-server`.
    let node_health: Value = client
        .get(format!("{node_url}/health"))
        .send()
        .await
        .expect("GET node /health")
        .json()
        .await
        .unwrap();
    assert_eq!(node_health["binary"], "omni-cua-node-server");
    assert_eq!(node_health["role"], "device_node_server");
    assert_eq!(node_health["protocol_version"], "1.1");
    assert_eq!(node_health["atom_primitive_count"], 13);

    let valid_model = serde_json::json!({
        "provider": "deepseek",
        "model": "deepseek-flash",
        "base_url": "https://api.deepseek.com/v1",
        "api_key_env": "DEEPSEEK_API_KEY",
        "coord_space": "normalized_1000",
        "image_max_long_edge": 1280,
        "stream": true
    });

    // 4. Invalid `remote_node_url` and missing endpoint/remote_node_url are rejected with 400.
    let bad_url_resp = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&serde_json::json!({
            "remote_node_url": "ftp://127.0.0.1:9999",
            "model": valid_model
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_url_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    let missing_target_resp = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&serde_json::json!({ "model": valid_model }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        missing_target_resp.status(),
        reqwest::StatusCode::BAD_REQUEST
    );

    // 5. Unwired endpoint proxied across both real binaries returns honest 501.
    let unwired_remote = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&serde_json::json!({
            "remote_node_url": node_url,
            "endpoint": {
                "kind": "android_scrcpy",
                "video_addr": "127.0.0.1:27183",
                "control_addr": "127.0.0.1:27184",
                "adb_target": "emulator-5554"
            },
            "model": valid_model
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        unwired_remote.status(),
        reqwest::StatusCode::NOT_IMPLEMENTED
    );
    let unwired_body: Value = unwired_remote.json().await.unwrap();
    assert_eq!(unwired_body["error_code"], "UNSUPPORTED_ON_PLATFORM");

    // 6. Remote LocalDesktop across both real binaries matches platform wiring honestly.
    let remote_local = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&serde_json::json!({
            "remote_node_url": node_url,
            "model": valid_model
        }))
        .send()
        .await
        .unwrap();
    #[cfg(target_os = "macos")]
    {
        let status = remote_local.status();
        assert_ne!(
            status,
            reqwest::StatusCode::NOT_IMPLEMENTED,
            "macOS remote LocalDesktop must be wired on omni-cua-node-server"
        );
        let body: Value = remote_local.json().await.unwrap();
        if status == reqwest::StatusCode::CREATED {
            assert_eq!(body["deploy_mode"], "remote");
            let sid = body["session_id"].as_str().expect("session_id");
            let scan_resp = client
                .get(format!("{api_url}/v1/sessions/{sid}/scan"))
                .send()
                .await
                .unwrap();
            assert_eq!(scan_resp.status(), reqwest::StatusCode::OK);
            let scan_json: Value = scan_resp.json().await.unwrap();
            assert_eq!(scan_json["profile"]["os"], "macos");
            let del_resp = client
                .delete(format!("{api_url}/v1/sessions/{sid}"))
                .send()
                .await
                .unwrap();
            assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
        } else if status == reqwest::StatusCode::FORBIDDEN {
            assert_eq!(body["error_code"], "PERMISSION_DENIED");
        } else if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(body["error_code"], "DEVICE_DISCONNECTED");
        } else {
            panic!("unexpected macOS remote LocalDesktop status {status}: {body}");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(remote_local.status(), reqwest::StatusCode::NOT_IMPLEMENTED);
        let body: Value = remote_local.json().await.unwrap();
        assert_eq!(body["error_code"], "UNSUPPORTED_ON_PLATFORM");
    }

    // 7. Kill real `omni-cua-node-server` process and verify fast 503 DEVICE_DISCONNECTED.
    drop(node_guard.take());
    let dead_resp = client
        .post(format!("{api_url}/v1/sessions"))
        .json(&serde_json::json!({
            "remote_node_url": node_url,
            "model": valid_model
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dead_resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let dead_json: Value = dead_resp.json().await.unwrap();
    assert_eq!(dead_json["error_code"], "DEVICE_DISCONNECTED");
}

#[test]
fn blackbox_omni_cua_mcp_stdio_handshake_tools_and_dual_process_remote_session() {
    use std::io::{BufRead, BufReader};

    let (node_url, _node_guard) = spawn_listening_binary(
        "omni-cua-node-server",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua-node-server listening on ",
    );

    let bin = require_binary("omni-cua");
    let mut child = Command::new(&bin)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn omni-cua mcp");

    let mut stdin = child.stdin.take().expect("mcp stdin");
    let stdout = child.stdout.take().expect("mcp stdout");
    let mut reader = BufReader::new(stdout);

    fn send_rpc(
        stdin: &mut std::process::ChildStdin,
        reader: &mut BufReader<std::process::ChildStdout>,
        line: &str,
    ) -> Value {
        writeln!(stdin, "{line}").expect("write mcp stdin");
        stdin.flush().expect("flush mcp stdin");
        let mut resp = String::new();
        let n = reader.read_line(&mut resp).expect("read mcp stdout");
        assert!(n > 0, "unexpected EOF from omni-cua mcp stdout");
        serde_json::from_str(resp.trim()).expect("valid JSON-RPC response")
    }

    // 1. MCP initialize + notification + ping + tools/list
    let init = send_rpc(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
    );
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "omni-cua");
    assert_eq!(
        init["result"]["serverInfo"]["omniCuaProtocolVersion"],
        "1.1"
    );

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    stdin.flush().unwrap();

    let ping = send_rpc(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
    );
    assert_eq!(ping["id"], 2);
    assert!(ping["result"].is_object());

    let tools = send_rpc(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
    );
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "create_session",
            "scan_device",
            "execute_atoms",
            "run_task",
            "stop_session",
            "delete_session"
        ]
    );

    // 2. Raw secret in api_key_env must be rejected & redacted.
    let bad_secret = send_rpc(
        &mut stdin,
        &mut reader,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "create_session",
                "arguments": {
                    "endpoint": { "kind": "local_desktop" },
                    "model": {
                        "provider": "deepseek",
                        "model": "deepseek-flash",
                        "base_url": "https://api.deepseek.com/v1",
                        "api_key_env": "sk-mcpsecret999999999",
                        "coord_space": "normalized_1000",
                        "image_max_long_edge": 1280,
                        "stream": true
                    }
                }
            }
        })
        .to_string(),
    );
    assert_eq!(bad_secret["result"]["isError"], true);
    assert!(!bad_secret.to_string().contains("sk-mcpsecret999999999"));

    // 3. Real dual-process remote call (omni-cua mcp -> omni-cua-node-server) with unwired android_scrcpy.
    let unwired = send_rpc(
        &mut stdin,
        &mut reader,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "create_session",
                "arguments": {
                    "remote_node_url": node_url,
                    "endpoint": {
                        "kind": "android_scrcpy",
                        "video_addr": "127.0.0.1:27183",
                        "control_addr": "127.0.0.1:27184",
                        "adb_target": "emulator-5554"
                    },
                    "model": {
                        "provider": "deepseek",
                        "model": "deepseek-flash",
                        "base_url": "https://api.deepseek.com/v1",
                        "api_key_env": "DEEPSEEK_API_KEY",
                        "coord_space": "normalized_1000",
                        "image_max_long_edge": 1280,
                        "stream": true
                    }
                }
            }
        })
        .to_string(),
    );
    assert_eq!(unwired["result"]["isError"], true);
    assert_eq!(
        unwired["result"]["structuredContent"]["error_code"],
        "UNSUPPORTED_ON_PLATFORM"
    );

    // 4. Unknown method (-32601) and malformed JSON (-32700).
    let unknown = send_rpc(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":6,"method":"nonexistent/method"}"#,
    );
    assert_eq!(unknown["error"]["code"], -32601);

    let parse_err = send_rpc(&mut stdin, &mut reader, "{not valid json");
    assert_eq!(parse_err["error"]["code"], -32700);

    // 5. Close stdin EOF -> real `omni-cua mcp` process exits cleanly with code 0.
    drop(stdin);
    let status = child.wait().expect("wait omni-cua mcp exit");
    assert!(status.success(), "omni-cua mcp exited with {status}");
}
