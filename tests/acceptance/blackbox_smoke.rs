//! Hard Mechanical Defense #1: True Black-Box Binary Acceptance Suite.
//!
//! Statically forbidden from importing internal engine crates (`omni_cua_capture`,
//! `omni_cua_action`, `omni_cua_model`, `omni_cua_runtime`, `omni_cua_node_server`)
//! or out-of-tree `#[path = ...]` / `include!(`. Always spawns real compiled workspace binaries.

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
