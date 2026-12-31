//! True black-box acceptance tests for remote node URL validation and Bearer authentication.
//!
//! Spawns real compiled `omni-cua` and `omni-cua-node-server` binaries and communicates strictly
//! over TCP/HTTP without importing internal engine crates.

use crate::{ChildKillGuard, require_binary};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn test_client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build loopback HTTP client")
}

fn valid_model_json() -> Value {
    json!({
        "provider": "deepseek",
        "model": "deepseek-flash",
        "base_url": "https://api.deepseek.com/v1",
        "api_key_env": "DEEPSEEK_API_KEY",
        "coord_space": "normalized_1000",
        "image_max_long_edge": 1280,
        "stream": true
    })
}

fn android_scrcpy_endpoint() -> Value {
    json!({
        "kind": "android_scrcpy",
        "video_addr": "127.0.0.1:27183",
        "control_addr": "127.0.0.1:27184",
        "adb_target": "emulator-5554"
    })
}

fn spawn_with_env(
    bin_name: &str,
    args: &[&str],
    prefix: &str,
    envs: &[(&str, Option<&str>)],
) -> (String, ChildKillGuard) {
    let bin = require_binary(bin_name);
    let mut cmd = Command::new(&bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (key, val) in envs {
        match val {
            Some(v) => {
                cmd.env(key, v);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    let mut child = cmd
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

fn run_expect_fast_exit_failure(
    bin_name: &str,
    args: &[&str],
    envs: &[(&str, Option<&str>)],
) -> (i32, String, String) {
    let bin = require_binary(bin_name);
    let mut cmd = Command::new(&bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (key, val) in envs {
        match val {
            Some(v) => {
                cmd.env(key, v);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {bin_name}: {e}"));
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait().expect("poll child exit") {
            Some(_) => break,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let out = child.wait_with_output().expect("collect timed-out child");
                panic!(
                    "{bin_name} {:?} stayed running instead of failing closed; stdout='{}' stderr='{}'",
                    args,
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                );
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let output = child.wait_with_output().expect("wait child output");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        !output.status.success(),
        "{bin_name} {:?} unexpectedly succeeded; stdout='{stdout}' stderr='{stderr}'",
        args
    );
    (code, stdout, stderr)
}

async fn send_raw_http(addr: &str, raw_request: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect raw TCP");
    stream
        .write_all(raw_request.as_bytes())
        .await
        .expect("write raw HTTP request");
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .await
        .expect("read raw HTTP response");
    String::from_utf8_lossy(&buf).to_string()
}

#[test]
fn node_server_refuses_non_loopback_bind_and_invalid_token_config() {
    let (_code, stdout, stderr) = run_expect_fast_exit_failure(
        "omni-cua-node-server",
        &["serve", "--bind", "0.0.0.0:0"],
        &[("OMNI_CUA_NODE_TOKEN", None)],
    );
    assert!(
        stdout.trim().is_empty(),
        "server must not emit listening banner on rejected non-loopback bind: {stdout}"
    );
    assert!(
        stderr.contains("OMNI_CUA_NODE_TOKEN") || stderr.contains("non-loopback"),
        "expected clear non-loopback rejection message, got: {stderr}"
    );

    let (_code, _stdout, stderr_bad_env) = run_expect_fast_exit_failure(
        "omni-cua-node-server",
        &[
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--auth-token-env",
            "raw-secret-not-env-name",
        ],
        &[("OMNI_CUA_NODE_TOKEN", None)],
    );
    assert!(
        !stderr_bad_env.contains("raw-secret-not-env-name"),
        "stderr must not echo rejected --auth-token-env argument: {stderr_bad_env}"
    );

    let (_code, _stdout, stderr_blank) = run_expect_fast_exit_failure(
        "omni-cua-node-server",
        &["serve", "--bind", "127.0.0.1:0"],
        &[("OMNI_CUA_NODE_TOKEN", Some("   "))],
    );
    assert!(
        !stderr_blank.trim().is_empty(),
        "blank OMNI_CUA_NODE_TOKEN must fail closed with error message"
    );

    let (_code, stdout_unset, stderr_unset) = run_expect_fast_exit_failure(
        "omni-cua-node-server",
        &[
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--auth-token-env",
            "PROD_NODE_TOKEN",
        ],
        &[("PROD_NODE_TOKEN", None), ("OMNI_CUA_NODE_TOKEN", None)],
    );
    assert!(
        stdout_unset.trim().is_empty(),
        "server must not emit listening banner when explicit --auth-token-env is unset: {stdout_unset}"
    );
    assert!(
        stderr_unset.contains("PROD_NODE_TOKEN"),
        "expected unset --auth-token-env error mentioning variable name, got: {stderr_unset}"
    );
}

#[tokio::test]
async fn omni_cua_rejects_non_loopback_plaintext_http_and_non_root_urls() {
    let (api_url, _api_guard) = spawn_with_env(
        "omni-cua",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua listening on ",
        &[("OMNI_CUA_NODE_TOKEN", None)],
    );
    let client = test_client();
    let model = valid_model_json();

    for bad_url in [
        "http://192.0.2.10:8788",
        "http://node.example.com:8788",
        "http://0.0.0.0:8788",
        "http://127.0.0.1:8788/api/v1",
        "https://user:pass@node.example.com:8443",
    ] {
        let resp = client
            .post(format!("{api_url}/v1/sessions"))
            .json(&json!({
                "remote_node_url": bad_url,
                "model": model
            }))
            .send()
            .await
            .unwrap_or_else(|e| panic!("POST /v1/sessions for {bad_url}: {e}"));
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 BAD_REQUEST for remote_node_url '{bad_url}'"
        );
    }
}

#[tokio::test]
async fn omni_cua_rejects_non_loopback_https_without_node_token() {
    let (api_url, _api_guard) = spawn_with_env(
        "omni-cua",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua listening on ",
        &[("OMNI_CUA_NODE_TOKEN", None)],
    );
    let client = test_client();
    let model = valid_model_json();

    for target_url in ["https://192.0.2.10:8443", "HTTPS://192.0.2.10:8443"] {
        let resp = client
            .post(format!("{api_url}/v1/sessions"))
            .json(&json!({
                "remote_node_url": target_url,
                "model": model
            }))
            .send()
            .await
            .expect("POST /v1/sessions non-loopback https");
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 FORBIDDEN without OMNI_CUA_NODE_TOKEN for '{target_url}'"
        );
        let body: Value = resp.json().await.expect("parse 403 JSON");
        assert_eq!(body["error_code"], "PERMISSION_DENIED");
    }
}

#[tokio::test]
async fn node_server_bearer_auth_end_to_end_and_token_redaction() {
    let good_token = "test-node-secret-alpha-0123456789";
    let wrong_token = "wrong-node-secret-beta-9876543210";

    let (node_url, _node_guard) = spawn_with_env(
        "omni-cua-node-server",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua-node-server listening on ",
        &[("OMNI_CUA_NODE_TOKEN", Some(good_token))],
    );
    let client = test_client();

    // 1. `/health` remains public without Authorization.
    let health = client
        .get(format!("{node_url}/health"))
        .send()
        .await
        .expect("GET /health");
    assert_eq!(health.status(), StatusCode::OK);
    let health_json: Value = health.json().await.expect("parse /health JSON");
    assert_eq!(health_json["binary"], "omni-cua-node-server");

    // 2. Unauthenticated `POST /node/v1/sessions` returns 401 with structured error body.
    let unauth = client
        .post(format!("{node_url}/node/v1/sessions"))
        .json(&json!({ "endpoint": android_scrcpy_endpoint() }))
        .send()
        .await
        .expect("unauthenticated POST /node/v1/sessions");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let unauth_text = unauth.text().await.expect("read 401 body");
    assert!(!unauth_text.contains(good_token));
    let unauth_json: Value = serde_json::from_str(&unauth_text).expect("parse 401 JSON");
    assert_eq!(unauth_json["kind"], "permission_denied");
    assert_eq!(unauth_json["error_code"], "PERMISSION_DENIED");

    // 3. Wrong token returns 401 without echoing token.
    let wrong = client
        .post(format!("{node_url}/node/v1/sessions"))
        .header("Authorization", format!("Bearer {wrong_token}"))
        .json(&json!({ "endpoint": android_scrcpy_endpoint() }))
        .send()
        .await
        .expect("wrong-token POST /node/v1/sessions");
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let wrong_text = wrong.text().await.expect("read wrong-token 401 body");
    assert!(!wrong_text.contains(good_token));
    assert!(!wrong_text.contains(wrong_token));

    // 4. Duplicate Authorization headers (even both valid) are rejected with 401.
    let addr = node_url
        .strip_prefix("http://")
        .expect("loopback http node_url");
    let body = serde_json::to_string(&json!({ "endpoint": android_scrcpy_endpoint() })).unwrap();
    let raw_dup = format!(
        "POST /node/v1/sessions HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAuthorization: Bearer {good_token}\r\nAuthorization: Bearer {good_token}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let raw_resp = send_raw_http(addr, &raw_dup).await;
    assert!(
        raw_resp.starts_with("HTTP/1.1 401 "),
        "duplicate Authorization headers must be rejected with 401, got: {raw_resp}"
    );
    assert!(!raw_resp.contains(good_token));

    // 5. `omni-cua` with wrong OMNI_CUA_NODE_TOKEN receives 403 without leaking either token.
    let (bad_api_url, _bad_api_guard) = spawn_with_env(
        "omni-cua",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua listening on ",
        &[("OMNI_CUA_NODE_TOKEN", Some(wrong_token))],
    );
    let bad_proxy = client
        .post(format!("{bad_api_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "endpoint": android_scrcpy_endpoint(),
            "model": valid_model_json()
        }))
        .send()
        .await
        .expect("omni-cua with wrong token");
    assert_eq!(bad_proxy.status(), StatusCode::FORBIDDEN);
    let bad_proxy_text = bad_proxy.text().await.expect("read 403 body");
    assert!(!bad_proxy_text.contains(wrong_token));
    assert!(!bad_proxy_text.contains(good_token));
    let bad_proxy_json: Value = serde_json::from_str(&bad_proxy_text).expect("parse 403 JSON");
    assert_eq!(bad_proxy_json["error_code"], "PERMISSION_DENIED");

    // 6. `omni-cua` with matching OMNI_CUA_NODE_TOKEN passes auth and reaches 501 UNSUPPORTED_ON_PLATFORM.
    let (good_api_url, _good_api_guard) = spawn_with_env(
        "omni-cua",
        &["serve", "--bind", "127.0.0.1:0"],
        "omni-cua listening on ",
        &[("OMNI_CUA_NODE_TOKEN", Some(good_token))],
    );
    let ok_proxy = client
        .post(format!("{good_api_url}/v1/sessions"))
        .json(&json!({
            "remote_node_url": node_url,
            "endpoint": android_scrcpy_endpoint(),
            "model": valid_model_json()
        }))
        .send()
        .await
        .expect("omni-cua with matching token");
    assert_eq!(ok_proxy.status(), StatusCode::NOT_IMPLEMENTED);
    let ok_proxy_json: Value = ok_proxy.json().await.expect("parse 501 JSON");
    assert_eq!(ok_proxy_json["error_code"], "UNSUPPORTED_ON_PLATFORM");
}

#[tokio::test]
async fn node_server_supports_custom_auth_token_env_flag() {
    let custom_token = "custom-node-secret-gamma-11223344";
    let (node_url, _node_guard) = spawn_with_env(
        "omni-cua-node-server",
        &[
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--auth-token-env",
            "CUSTOM_NODE_TOKEN",
        ],
        "omni-cua-node-server listening on ",
        &[
            ("OMNI_CUA_NODE_TOKEN", None),
            ("CUSTOM_NODE_TOKEN", Some(custom_token)),
        ],
    );
    let client = test_client();

    let unauth = client
        .post(format!("{node_url}/node/v1/sessions"))
        .json(&json!({ "endpoint": android_scrcpy_endpoint() }))
        .send()
        .await
        .expect("unauthenticated request with custom env");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let authed = client
        .post(format!("{node_url}/node/v1/sessions"))
        .header("Authorization", format!("Bearer {custom_token}"))
        .json(&json!({ "endpoint": android_scrcpy_endpoint() }))
        .send()
        .await
        .expect("authenticated request with custom env");
    assert_eq!(authed.status(), StatusCode::NOT_IMPLEMENTED);
}
