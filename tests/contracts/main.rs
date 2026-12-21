use omni_cua_protocol::{
    AppInfo, AtomErrorCode, AtomOp, AtomReceipt, DeployMode, DeviceEndpoint, DeviceProfile,
    DisplayInfo, ForegroundInfo, KeyCode, OpenTarget, PROTOCOL_VERSION, PointerButton, RectNorm,
    Rotation, SseEvent, TargetOs,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn canonical_protocol_snapshot() -> Value {
    let all_13_ops = vec![
        AtomOp::PointerMove {
            x: 0.5,
            y: 0.25,
            pointer_id: 0,
        },
        AtomOp::PointerDown {
            button: PointerButton::Left,
            pointer_id: 0,
        },
        AtomOp::PointerUp {
            button: PointerButton::Left,
            pointer_id: 0,
        },
        AtomOp::Wheel { dx: 0, dy: -120 },
        AtomOp::KeyDown {
            key: KeyCode::Primary,
        },
        AtomOp::KeyUp {
            key: KeyCode::Primary,
        },
        AtomOp::TextInput {
            text: "omni-cua".to_string(),
        },
        AtomOp::ClipboardSet {
            text: "clip".to_string(),
        },
        AtomOp::ClipboardGet,
        AtomOp::ScanDevice,
        AtomOp::ScanApps {
            query: Some("browser".to_string()),
        },
        AtomOp::OsOpen {
            target: OpenTarget::Url("https://example.com".to_string()),
        },
        AtomOp::Sleep { ms: 30 },
    ];

    let endpoints = vec![
        DeviceEndpoint::LocalDesktop,
        DeviceEndpoint::AndroidScrcpy {
            video_addr: "127.0.0.1:27183".to_string(),
            control_addr: "127.0.0.1:27184".to_string(),
            adb_target: "emulator-5554".to_string(),
        },
        DeviceEndpoint::IosWda {
            wda_base_url: "http://127.0.0.1:8100".to_string(),
            mjpeg_stream_url: "http://127.0.0.1:9100".to_string(),
            udid: Some("00008110-DEMO".to_string()),
        },
    ];

    let profile = DeviceProfile {
        os: TargetOs::Macos,
        display: DisplayInfo {
            id: Some("display_0".to_string()),
            is_primary: true,
            origin: [0, 0],
            logical_size: [1512, 982],
            physical_size: [3024, 1964],
            scale_factor: 2.0,
            rotation: Rotation::Deg0,
        },
        default_browser: Some(AppInfo {
            id: "com.apple.Safari".to_string(),
            name: "Safari".to_string(),
            category: Some("browser".to_string()),
        }),
        foreground: Some(ForegroundInfo {
            app_id: "com.apple.finder".to_string(),
            title: "Desktop".to_string(),
        }),
        installed_apps: vec![],
    };

    let sse_events = vec![
        SseEvent::SessionReady {
            session_id: "sess_01".to_string(),
            device_profile: profile,
            deploy_mode: DeployMode::Local,
        },
        SseEvent::FrameDelta {
            frame_seq: 1,
            ts_ms: 1000,
            is_keyframe: true,
            changed_ratio: 1.0,
            dirty_rects: vec![RectNorm::new(0.0, 0.0, 1.0, 1.0).unwrap()],
        },
        SseEvent::ActionPlanned {
            step: 1,
            atoms: vec![AtomOp::Sleep { ms: 10 }],
            raw_macro: Some("click(0.5, 0.5)".to_string()),
        },
        SseEvent::ActionExecuted {
            step: 1,
            receipts: vec![AtomReceipt {
                index: 0,
                op: "sleep".to_string(),
                ok: true,
                elapsed_ms: 10,
                error_code: None,
                error_message: None,
                clipboard_text: None,
            }],
            elapsed_ms: 10,
            foreground_app: Some("com.apple.Safari".to_string()),
        },
        SseEvent::UsageUpdate {
            prompt_tokens: 1000,
            prompt_cache_hit_tokens: 800,
            completion_tokens: 40,
            ttft_ms: 120,
        },
        SseEvent::TaskCompleted {
            reason: "done".to_string(),
            summary: Some("ok".to_string()),
            total_steps: 1,
            total_elapsed_ms: 150,
        },
        SseEvent::TaskFailed {
            reason: "disconnect".to_string(),
            error_code: Some(AtomErrorCode::DeviceDisconnected),
            total_steps: 1,
            total_elapsed_ms: 150,
        },
        SseEvent::TaskCancelled {
            reason: "emergency_stop".to_string(),
            total_steps: 1,
            total_elapsed_ms: 25,
        },
        SseEvent::TaskStagnated {
            reason: "no UI delta".to_string(),
            total_steps: 3,
            total_elapsed_ms: 900,
        },
    ];

    json!({
        "protocol_version": PROTOCOL_VERSION,
        "atom_primitive_count": AtomOp::PRIMITIVE_COUNT,
        "atom_op_names": AtomOp::ALL_OP_NAMES,
        "atom_ops": all_13_ops,
        "device_endpoints": endpoints,
        "sse_events": sse_events,
    })
}

#[test]
fn atom_op_count_is_strictly_13_orthogonal_primitives() {
    assert_eq!(AtomOp::PRIMITIVE_COUNT, 13);
    let unique: BTreeSet<&str> = AtomOp::ALL_OP_NAMES.iter().copied().collect();
    assert_eq!(unique.len(), 13);
}

#[test]
fn protocol_v11_golden_snapshot_lock() {
    let golden_path = repo_root().join("contracts/protocol-v1.1.golden.json");
    let golden_raw = std::fs::read_to_string(&golden_path)
        .expect("missing contracts/protocol-v1.1.golden.json K2 golden snapshot");
    let expected: Value =
        serde_json::from_str(&golden_raw).expect("invalid JSON in protocol-v1.1.golden.json");
    let actual = canonical_protocol_snapshot();
    assert_eq!(
        actual, expected,
        "K2 protocol contract drifted from contracts/protocol-v1.1.golden.json; \
         never silently mutate K2 without an independent lower-layer PR."
    );
}

#[test]
fn workspace_lints_and_clippy_integrity_lock() {
    let root = repo_root();
    let cargo_raw = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let cargo_toml: toml::Value = toml::from_str(&cargo_raw).unwrap();

    let rust_lints = cargo_toml["workspace"]["lints"]["rust"].as_table().unwrap();
    assert_eq!(rust_lints["unsafe_code"].as_str(), Some("forbid"));

    let cargo_lints = cargo_toml["workspace"]["lints"]["cargo"]
        .as_table()
        .unwrap();
    assert_eq!(cargo_lints["unused_dependencies"].as_str(), Some("deny"));
    assert_eq!(
        cargo_lints["unused_workspace_dependencies"].as_str(),
        Some("deny")
    );
    assert_eq!(
        cargo_lints["unused_workspace_package_fields"].as_str(),
        Some("deny")
    );

    let clippy_lints = cargo_toml["workspace"]["lints"]["clippy"]
        .as_table()
        .unwrap();
    for required_deny in [
        "unwrap_used",
        "expect_used",
        "panic",
        "await_holding_lock",
        "unimplemented",
        "undocumented_unsafe_blocks",
    ] {
        assert_eq!(
            clippy_lints
                .get(required_deny)
                .and_then(toml::Value::as_str),
            Some("deny"),
            "workspace clippy lint '{required_deny}' must stay 'deny'"
        );
    }

    let clippy_raw = std::fs::read_to_string(root.join("clippy.toml")).unwrap();
    let clippy_toml: toml::Value = toml::from_str(&clippy_raw).unwrap();
    assert_eq!(clippy_toml["allow-unwrap-in-tests"].as_bool(), Some(true));
}

#[test]
fn rust_toolchain_and_ci_workflows_stay_in_sync() {
    let root = repo_root();
    let tc_raw = std::fs::read_to_string(root.join("rust-toolchain.toml")).unwrap();
    let tc_toml: toml::Value = toml::from_str(&tc_raw).unwrap();
    let pinned_channel = tc_toml["toolchain"]["channel"].as_str().unwrap();
    let expected_pin = format!("dtolnay/rust-toolchain@{pinned_channel}");

    let ci_yml = std::fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap();
    assert!(
        ci_yml.contains(&expected_pin),
        "ci.yml must pin {expected_pin}"
    );
    assert!(
        !ci_yml.contains("dtolnay/rust-toolchain@stable"),
        "ci.yml must never use floating @stable"
    );
    assert!(
        ci_yml.contains("macos-latest") && ci_yml.contains("windows-latest"),
        "ci.yml must preserve macOS + Windows cross-platform smoke matrix"
    );

    let audit_yml =
        std::fs::read_to_string(root.join(".github/workflows/scheduled-audit.yml")).unwrap();
    assert!(
        audit_yml.contains(&expected_pin),
        "scheduled-audit.yml must pin {expected_pin}"
    );
    assert!(
        audit_yml.contains("cargo-mutants"),
        "scheduled-audit.yml must wire cargo-mutants mutation testing"
    );
    assert!(
        audit_yml.contains("check advisories"),
        "scheduled-audit.yml must wire cargo-deny advisories patrol"
    );
}

fn strip_shell_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn script_executes_test_target(script: &str, target: &str) -> bool {
    for raw_line in script.lines() {
        let line = strip_shell_comment(raw_line).trim();
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 4 {
            continue;
        }
        let is_cargo_test = tokens.windows(2).any(|w| w[0] == "cargo" && w[1] == "test");
        if !is_cargo_test {
            continue;
        }
        let matches_target = tokens
            .windows(2)
            .any(|w| w[0] == "--test" && w[1] == target);
        if matches_target {
            return true;
        }
    }
    false
}

#[test]
fn defense4_ci_and_verify_script_cover_all_harness_test_targets() {
    let root = repo_root();
    let manifest_raw =
        std::fs::read_to_string(root.join("crates/omni-cua-harness-tests/Cargo.toml")).unwrap();
    let manifest: toml::Value = toml::from_str(&manifest_raw).unwrap();
    let tests = manifest["test"]
        .as_array()
        .expect("expected [[test]] entries in omni-cua-harness-tests/Cargo.toml");
    assert!(!tests.is_empty());

    let ci_yml = std::fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap();
    let verify_all = std::fs::read_to_string(root.join("scripts/verify-all.sh")).unwrap();

    for entry in tests {
        let name = entry["name"].as_str().unwrap();
        assert!(
            script_executes_test_target(&ci_yml, name),
            "Defense #4 violation: test target '{name}' is missing from .github/workflows/ci.yml"
        );
        assert!(
            script_executes_test_target(&verify_all, name),
            "Defense #4 violation: test target '{name}' is missing from scripts/verify-all.sh"
        );
    }

    // Negative self-check: comments & prefix collisions must never satisfy the lock.
    assert!(!script_executes_test_target(
        "# cargo test -p omni-cua-harness-tests --test invariants",
        "invariants"
    ));
    assert!(!script_executes_test_target(
        "cargo clippy -p omni-cua-harness-tests --test invariants",
        "invariants"
    ));
    assert!(!script_executes_test_target(
        "cargo test -p omni-cua-harness-tests --test invariants_extra",
        "invariants"
    ));
}

#[test]
fn e2e_test_plan_ids_e2e_01_through_e2e_22_exist() {
    let root = repo_root();
    let plan = std::fs::read_to_string(root.join("docs/02-e2e-test-plan.md")).unwrap();
    let mut heading_ids: Vec<u32> = Vec::new();
    for line in plan.lines() {
        if let Some(rest) = line.strip_prefix("#### E2E-") {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let num: u32 = digits.parse().unwrap_or_else(|_| {
                panic!("invalid E2E heading in docs/02-e2e-test-plan.md: {line}")
            });
            heading_ids.push(num);
        }
    }
    let count = u32::try_from(heading_ids.len()).unwrap();
    assert!(
        count >= 22,
        "K2 E2E test plan must define at least 22 acceptance cases, found {count}"
    );
    let expected: Vec<u32> = (1..=count).collect();
    assert_eq!(
        heading_ids, expected,
        "K2 E2E headings in docs/02-e2e-test-plan.md must be contiguous 01..={count:02} without gaps or duplicates"
    );
    for i in 1..=count {
        let id = format!("E2E-{i:02}");
        assert!(
            plan.contains(&id),
            "K2 E2E test plan missing required acceptance case '{id}'"
        );
    }

    // Cross-document E2E index consistency lock: prevent silent drift across index docs.
    let end_id = format!("E2E-{count:02}");
    let range_tilde = format!("`E2E-01`~`{end_id}`");
    let count_label = format!("{count} 条");
    assert!(
        plan.contains(&format!("E2E-01 ~ {end_id}")),
        "docs/02-e2e-test-plan.md section header must match E2E-01 ~ {end_id}"
    );
    let agents = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(
        agents.contains(&count_label) && agents.contains(&range_tilde),
        "AGENTS.md E2E count/range must stay in sync with docs/02-e2e-test-plan.md ({count_label}, {range_tilde})"
    );
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    assert!(
        readme.contains(&count_label),
        "README.md E2E count must stay in sync with docs/02-e2e-test-plan.md ({count_label})"
    );
    let harness = std::fs::read_to_string(root.join("docs/03-engineering-harness.md")).unwrap();
    assert!(
        harness.contains(&range_tilde),
        "docs/03-engineering-harness.md E2E range must stay in sync ({range_tilde})"
    );
    let backlog = std::fs::read_to_string(root.join("docs/BACKLOG.md")).unwrap();
    assert!(
        backlog.contains(&range_tilde),
        "docs/BACKLOG.md E2E range must stay in sync ({range_tilde})"
    );
}

#[test]
fn scheduled_audit_mutants_files_all_exist() {
    let root = repo_root();
    let audit =
        std::fs::read_to_string(root.join(".github/workflows/scheduled-audit.yml")).unwrap();
    let mut checked = 0usize;
    for line in audit.lines() {
        let trimmed = line.trim().trim_end_matches('\\').trim();
        if let Some(rel) = trimmed.strip_prefix("--file ") {
            let path = root.join(rel.trim());
            assert!(
                path.is_file(),
                "scheduled-audit.yml cargo-mutants target does not exist: {rel}"
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 15,
        "scheduled-audit.yml must list core invariant & Wave 5-7 state-machine modules (found {checked})"
    );
}

#[test]
fn device_profile_matches_docs_01_section_4_1_numeric_rotation_schema() {
    // Exact JSON schema from docs/01-architecture-design.md §4.1 (`"rotation": 0 | 90 | 180 | 270`).
    let doc_json = r#"{
        "os": "macos",
        "display": {
            "origin": [0, 0],
            "logical_size": [1512, 982],
            "physical_size": [3024, 1964],
            "scale_factor": 2.0,
            "rotation": 0
        },
        "default_browser": { "id": "com.apple.Safari", "name": "Safari" },
        "foreground": { "app_id": "com.apple.finder", "title": "Desktop" },
        "installed_apps": [
            { "id": "com.apple.Safari", "name": "Safari", "category": "browser" }
        ]
    }"#;
    let parsed: DeviceProfile =
        serde_json::from_str(doc_json).expect("docs/01 §4.1 JSON must parse");
    assert_eq!(parsed.display.rotation, Rotation::Deg0);

    for (deg, expected) in [
        (0u16, Rotation::Deg0),
        (90, Rotation::Deg90),
        (180, Rotation::Deg180),
        (270, Rotation::Deg270),
    ] {
        let encoded = serde_json::to_value(expected).unwrap();
        assert_eq!(encoded, json!(deg));
        let decoded: Rotation = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, expected);
    }
    assert!(serde_json::from_str::<Rotation>("45").is_err());
    assert!(serde_json::from_str::<Rotation>("\"deg0\"").is_err());
}

#[test]
fn display_info_identity_fields_and_legacy_v11_backward_compat() {
    // Legacy v1.1 JSON without `id` or `is_primary` must still deserialize cleanly.
    let legacy: DisplayInfo = serde_json::from_str(
        r#"{"origin":[0,0],"logical_size":[1512,982],"physical_size":[3024,1964],"scale_factor":2.0,"rotation":0}"#,
    )
    .expect("legacy DisplayInfo JSON without id/is_primary must parse");
    assert_eq!(legacy.id, None);
    assert!(!legacy.is_primary);
    let legacy_val = serde_json::to_value(&legacy).unwrap();
    assert!(legacy_val.get("id").is_none());
    assert_eq!(legacy_val.get("is_primary"), Some(&json!(false)));

    // Primary and negative-origin secondary displays with explicit id/is_primary round-trip losslessly.
    let secondary = DisplayInfo {
        id: Some("2".to_string()),
        is_primary: false,
        origin: [-223, -1080],
        logical_size: [1920, 1080],
        physical_size: [3840, 2160],
        scale_factor: 2.0,
        rotation: Rotation::Deg0,
    };
    let encoded = serde_json::to_string(&secondary).unwrap();
    let decoded: DisplayInfo = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, secondary);
}

#[test]
fn rect_norm_rejects_out_of_bounds_on_deserialization() {
    assert!(
        serde_json::from_str::<RectNorm>(r#"{"x":0.1,"y":0.2,"width":0.3,"height":0.4}"#).is_ok()
    );
    assert!(
        serde_json::from_str::<RectNorm>(r#"{"x":-0.1,"y":0.0,"width":0.5,"height":0.5}"#).is_err()
    );
    assert!(
        serde_json::from_str::<RectNorm>(r#"{"x":0.8,"y":0.0,"width":0.5,"height":0.5}"#).is_err()
    );
    assert!(
        serde_json::from_str::<RectNorm>(r#"{"x":0.0,"y":0.0,"width":-0.1,"height":0.5}"#).is_err()
    );
}
