mod capture_pipeline;
mod macos_action;
mod mcp_server;
mod model_config;
mod multi_display;
mod perf_observability;
mod remote_dual_mode;
mod session_brain;
mod session_memory;
mod session_memory_edge;
mod steer_control;
mod steer_edge;
mod thinking_policy;

use omni_cua_action::{ActiveState, AtomComposer, CoordMapper, VirtualDesktopBounds};
use omni_cua_capture::{TileDiffConfig, TileDiffGate};
use omni_cua_model::{model_coord_to_normalized, validate_model_config};
use omni_cua_protocol::{
    AppInfo, AtomOp, CoordSpace, DeviceProfile, DisplayInfo, ForegroundInfo, KeyCode, ModelConfig,
    ModelProvider, NormalizedCoord, OpenTarget, PointerButton, Rotation, SseEvent, TargetOs,
};
use omni_cua_runtime::{
    AppendOnlySession, PrefixError, SseStreamTerminus, StagnationGuard, redact_secrets,
};
use proptest::prelude::*;

fn arb_norm() -> impl Strategy<Value = NormalizedCoord> {
    (0u16..=1000).prop_map(|n| NormalizedCoord::new(f32::from(n) / 1000.0).unwrap())
}

fn arb_rotation() -> impl Strategy<Value = Rotation> {
    prop_oneof![
        Just(Rotation::Deg0),
        Just(Rotation::Deg90),
        Just(Rotation::Deg180),
        Just(Rotation::Deg270),
    ]
}

fn arb_pointer_button() -> impl Strategy<Value = PointerButton> {
    prop_oneof![
        Just(PointerButton::Left),
        Just(PointerButton::Right),
        Just(PointerButton::Middle),
        Just(PointerButton::Touch),
    ]
}

fn arb_key() -> impl Strategy<Value = KeyCode> {
    prop_oneof![
        Just(KeyCode::Primary),
        Just(KeyCode::Shift),
        Just(KeyCode::Alt),
        Just(KeyCode::Ctrl),
        Just(KeyCode::Meta),
        Just(KeyCode::Enter),
        Just(KeyCode::Escape),
        Just(KeyCode::Char('a')),
        Just(KeyCode::Char('c')),
        Just(KeyCode::Char('v')),
    ]
}

fn arb_hold_op() -> impl Strategy<Value = AtomOp> {
    prop_oneof![
        arb_key().prop_map(|key| AtomOp::KeyDown { key }),
        arb_key().prop_map(|key| AtomOp::KeyUp { key }),
        (arb_pointer_button(), 0u8..3)
            .prop_map(|(button, pointer_id)| AtomOp::PointerDown { button, pointer_id }),
        (arb_pointer_button(), 0u8..3)
            .prop_map(|(button, pointer_id)| AtomOp::PointerUp { button, pointer_id }),
        Just(AtomOp::Sleep { ms: 5 }),
    ]
}

fn sample_profile() -> DeviceProfile {
    DeviceProfile {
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
            title: "Volatile Live Window Title".to_string(),
        }),
        installed_apps: vec![AppInfo {
            id: "com.apple.Safari".to_string(),
            name: "Safari".to_string(),
            category: Some("browser".to_string()),
        }],
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn active_state_drain_always_yields_zero_stuck_keys_and_pointers(
        ops in prop::collection::vec(arb_hold_op(), 0..64)
    ) {
        let mut state = ActiveState::new();
        for op in &ops {
            state.record_executed(op);
        }
        let expected_releases = state.held_key_count() + state.held_pointer_count();
        let release_ops = state.drain_release_ops();

        prop_assert_eq!(release_ops.len(), expected_releases);
        prop_assert!(state.is_clean());
        for rel in &release_ops {
            let is_release = matches!(rel, AtomOp::KeyUp { .. } | AtomOp::PointerUp { .. });
            prop_assert!(is_release, "unexpected non-release op: {rel:?}");
        }
    }

    #[test]
    fn coord_mapper_round_trips_multi_monitor_dpi_and_rotation_within_1px(
        origin_x in -3840i32..=3840,
        origin_y in -2160i32..=2160,
        logical_w in 320u32..=3840,
        logical_h in 240u32..=2160,
        scale_num in 10u8..=30,
        rotation in arb_rotation(),
        nx in arb_norm(),
        ny in arb_norm(),
    ) {
        let scale = f32::from(scale_num) / 10.0;
        let phys_w = ((logical_w as f32) * scale).round().max(1.0) as u32;
        let phys_h = ((logical_h as f32) * scale).round().max(1.0) as u32;
        let display = DisplayInfo {
            id: None,
            is_primary: origin_x == 0 && origin_y == 0,
            origin: [origin_x, origin_y],
            logical_size: [logical_w, logical_h],
            physical_size: [phys_w, phys_h],
            scale_factor: scale,
            rotation,
        };
        let mapper = CoordMapper::new(display).unwrap();

        let (lx, ly) = mapper.to_logical_point(nx, ny);
        let (rx, ry) = mapper.from_logical_point(lx, ly).unwrap();
        prop_assert!((rx.get() - nx.get()).abs() < 0.002);
        prop_assert!((ry.get() - ny.get()).abs() < 0.002);

        let (px, py) = mapper.to_physical_pixel(nx, ny);
        prop_assert!(px < phys_w);
        prop_assert!(py < phys_h);

        let vdesk = VirtualDesktopBounds {
            x: origin_x.saturating_sub(1920),
            y: origin_y.saturating_sub(1080),
            width: phys_w.saturating_add(3840),
            height: phys_h.saturating_add(2160),
        };
        let (vx, vy) = mapper.to_windows_virtual_desk(nx, ny, vdesk).unwrap();
        let expected_px = f64::from(origin_x) + f64::from(nx.get()) * f64::from(phys_w);
        let expected_py = f64::from(origin_y) + f64::from(ny.get()) * f64::from(phys_h);
        let expected_vx = (((expected_px - f64::from(vdesk.x)) / f64::from(vdesk.width))
            .clamp(0.0, 1.0)
            * 65535.0)
            .round() as i32;
        let expected_vy = (((expected_py - f64::from(vdesk.y)) / f64::from(vdesk.height))
            .clamp(0.0, 1.0)
            * 65535.0)
            .round() as i32;
        prop_assert!((i32::from(vx) - expected_vx).abs() <= 1);
        prop_assert!((i32::from(vy) - expected_vy).abs() <= 1);

        let (raw_x, raw_y) = CoordMapper::upright_to_raw_panel(nx, ny, rotation);
        let (up_x, up_y) = CoordMapper::raw_panel_to_upright(raw_x, raw_y, rotation);
        prop_assert!((up_x - f64::from(nx.get())).abs() < 1e-5);
        prop_assert!((up_y - f64::from(ny.get())).abs() < 1e-5);
    }

    #[test]
    fn atom_composer_macros_always_balance_down_and_up_and_stay_normalized(
        x0 in arb_norm(),
        y0 in arb_norm(),
        x1 in arb_norm(),
        y1 in arb_norm(),
        duration_ms in 10u32..=500,
        keys in prop::collection::vec(arb_key(), 1..5),
    ) {
        let batches = vec![
            AtomComposer::click(x0, y0),
            AtomComposer::double_click(x0, y0),
            AtomComposer::right_click(x0, y0),
            AtomComposer::long_press(x0, y0, duration_ms),
            AtomComposer::drag((x0, y0), (x1, y1), duration_ms, PointerButton::Left),
            AtomComposer::pinch((x0, y0), (x1, y1), (x1, y0), (x0, y1), duration_ms),
            AtomComposer::key_combo(&keys),
            AtomComposer::paste_text("你好 omni-cua 测试 123"),
        ];

        for (idx, button, ms) in [
            (0, PointerButton::Left, 30),
            (2, PointerButton::Right, 30),
            (3, PointerButton::Touch, duration_ms),
        ] {
            let expected = [
                AtomOp::PointerMove { x: x0.get(), y: y0.get(), pointer_id: 0 },
                AtomOp::PointerDown { button, pointer_id: 0 },
                AtomOp::Sleep { ms },
                AtomOp::PointerUp { button, pointer_id: 0 },
            ];
            prop_assert_eq!(batches[idx].as_slice(), expected.as_slice());
        }

        for batch in batches {
            let mut state = ActiveState::new();
            for op in &batch {
                if let AtomOp::PointerMove { x, y, .. } = op {
                    prop_assert!((0.0..=1.0).contains(x));
                    prop_assert!((0.0..=1.0).contains(y));
                }
                state.record_executed(op);
            }
            prop_assert!(state.is_clean(), "composite macro left held state: {state:?}");
        }
    }

    #[test]
    fn l2_append_only_session_keeps_prefix_hash_immutable_across_arbitrary_turns(
        turns in prop::collection::vec(("[a-z]{3,8}", ".{0,64}"), 1..24)
    ) {
        let mut session = AppendOnlySession::new(
            "You are omni-cua. Output only valid 13-primitive AtomOp batches.",
            &sample_profile(),
        ).unwrap();
        let initial_hash = session.prefix().sha256_hex().to_string();

        for (idx, (role, content)) in turns.into_iter().enumerate() {
            let seq = session.append_turn(role, content);
            prop_assert_eq!(seq, (idx as u64) + 1);
            prop_assert_eq!(session.prefix().sha256_hex(), initial_hash.as_str());
            prop_assert!(session.verify_prefix_immutable());
        }
    }
}

#[test]
fn l1_tile_diff_suppresses_static_frames_extracts_local_dirty_rect_and_detects_ui_settled() {
    let mut gate = TileDiffGate::new(TileDiffConfig::default());
    let width = 64usize;
    let height = 40usize;
    let base = vec![32u8; width * height];

    // Frame 1: initial keyframe.
    let f1 = gate.evaluate(width, height, &base).unwrap();
    assert!(f1.should_emit);
    assert!(f1.is_keyframe);
    assert!(!f1.dirty_rects.is_empty());

    // Static frames: strictly zero invalid model requests.
    for _ in 0..5 {
        let static_out = gate.evaluate(width, height, &base).unwrap();
        assert!(!static_out.should_emit);
        assert_eq!(static_out.changed_ratio, 0.0);
        assert!(static_out.dirty_rects.is_empty());
    }

    // Localized bottom-right dialog (E2E-06): small changed_ratio, local dirty_rect.
    let mut dialog_frame = base.clone();
    for y in 28..40 {
        for x in 48..64 {
            dialog_frame[y * width + x] = 220;
        }
    }
    let f_dialog = gate.evaluate(width, height, &dialog_frame).unwrap();
    assert!(f_dialog.should_emit);
    assert!(!f_dialog.is_keyframe);
    assert!(f_dialog.changed_ratio > 0.02 && f_dialog.changed_ratio < 0.15);
    assert_eq!(f_dialog.dirty_rects.len(), 1);
    let r = f_dialog.dirty_rects[0];
    assert!(r.x >= 0.70 && r.y >= 0.65);

    // Two consecutive quiet frames after motion trigger ui_settled = true.
    let q1 = gate.evaluate(width, height, &dialog_frame).unwrap();
    assert!(!q1.should_emit);
    assert!(!q1.ui_settled);

    let q2 = gate.evaluate(width, height, &dialog_frame).unwrap();
    assert!(!q2.should_emit);
    assert!(q2.ui_settled);
}

#[test]
fn l2_prefix_rejects_volatile_markers_and_strips_live_foreground_title() {
    let err = AppendOnlySession::new(
        "Static prompt with current_time=2026-12-17",
        &sample_profile(),
    )
    .unwrap_err();
    assert!(matches!(err, PrefixError::VolatileMarkerDetected(_)));

    let session = AppendOnlySession::new("Stable system prompt", &sample_profile()).unwrap();
    let prefix_str = String::from_utf8_lossy(session.prefix().canonical_bytes());
    assert!(
        !prefix_str.contains("Volatile Live Window Title"),
        "volatile live foreground window title must never pollute the static KV Cache prefix"
    );
}

#[test]
fn stagnation_guard_emits_task_stagnated_and_never_task_completed() {
    let mut guard = StagnationGuard::new(3, 0.0025);
    assert!(guard.observe_step(0.0, 1, 100).is_none());
    assert_eq!(guard.consecutive_stagnant(), 1);
    assert!(guard.observe_step(0.001, 2, 200).is_none());
    assert_eq!(guard.consecutive_stagnant(), 2);
    let tripped = guard.observe_step(0.0, 3, 300).unwrap();
    assert!(matches!(
        tripped,
        SseEvent::TaskStagnated { total_steps: 3, .. }
    ));
    assert!(!matches!(tripped, SseEvent::TaskCompleted { .. }));
}

#[test]
fn sse_stream_terminus_enforces_single_terminal_and_synthesizes_on_silent_eof() {
    let mut term = SseStreamTerminus::new();
    assert!(!term.is_terminated());
    assert!(term.push(SseEvent::TaskCompleted {
        reason: "done".to_string(),
        summary: None,
        total_steps: 1,
        total_elapsed_ms: 10,
    }));
    assert!(term.is_terminated());
    assert!(!term.push(SseEvent::TaskFailed {
        reason: "late duplicate".to_string(),
        error_code: None,
        total_steps: 1,
        total_elapsed_ms: 12,
    }));
    let events = term.finish(1, 12);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], SseEvent::TaskCompleted { .. }));

    // Silent EOF without any terminal event MUST synthesize TaskFailed.
    let eof_events = SseStreamTerminus::new().finish(2, 50);
    assert_eq!(eof_events.len(), 1);
    assert!(matches!(eof_events[0], SseEvent::TaskFailed { .. }));
}

#[test]
fn coord_mapper_windows_150_dpi_negative_monitor_and_ios_90_deg_exact() {
    // 1. Windows 150% DPI under PER_MONITOR_AWARE_V2: virtual desktop is physical 1920x1080.
    let win_display = DisplayInfo {
        id: Some("win_primary".to_string()),
        is_primary: true,
        origin: [0, 0],
        logical_size: [1280, 720],
        physical_size: [1920, 1080],
        scale_factor: 1.5,
        rotation: Rotation::Deg0,
    };
    let win_mapper = CoordMapper::new(win_display).unwrap();
    let vdesk = VirtualDesktopBounds {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let half = NormalizedCoord::new(0.5).unwrap();
    let (vx, vy) = win_mapper
        .to_windows_virtual_desk(half, half, vdesk)
        .unwrap();
    assert!(
        (i32::from(vx) - 32768).abs() <= 1 && (i32::from(vy) - 32768).abs() <= 1,
        "150% DPI center must map to ~(32768, 32768), got ({vx}, {vy})"
    );

    // 2. Negative secondary monitor on the left (-1920..0) alongside primary (0..1920).
    let left_mon = DisplayInfo {
        id: Some("win_left".to_string()),
        is_primary: false,
        origin: [-1920, 0],
        logical_size: [1280, 720],
        physical_size: [1920, 1080],
        scale_factor: 1.5,
        rotation: Rotation::Deg0,
    };
    let left_mapper = CoordMapper::new(left_mon).unwrap();
    let dual_vdesk = VirtualDesktopBounds {
        x: -1920,
        y: 0,
        width: 3840,
        height: 1080,
    };
    let (lvx, lvy) = left_mapper
        .to_windows_virtual_desk(half, half, dual_vdesk)
        .unwrap();
    assert!(
        (i32::from(lvx) - 16384).abs() <= 1 && (i32::from(lvy) - 32768).abs() <= 1,
        "left negative monitor center must map to ~(16384, 32768), got ({lvx}, {lvy})"
    );

    // 3. iOS WDA landscape 90°: OS already reports upright 852x393 logical & 2556x1179 physical.
    let ios_landscape = DisplayInfo {
        id: Some("ios_main".to_string()),
        is_primary: true,
        origin: [0, 0],
        logical_size: [852, 393],
        physical_size: [2556, 1179],
        scale_factor: 3.0,
        rotation: Rotation::Deg90,
    };
    let ios_mapper = CoordMapper::new(ios_landscape).unwrap();
    let nx = NormalizedCoord::new(0.1).unwrap();
    let ny = NormalizedCoord::new(0.2).unwrap();
    let (lx, ly) = ios_mapper.to_logical_point(nx, ny);
    assert!((lx - 85.2).abs() < 0.05 && (ly - 78.6).abs() < 0.05);
    let (px, py) = ios_mapper.to_physical_pixel(nx, ny);
    assert_eq!((px, py), (256, 236));
}

#[test]
fn l1_tile_diff_wakes_on_gradual_fade_in_dispersed_diff_and_geometry_change() {
    // 1. Gradual fade-in (+6 per frame < threshold 8) MUST NOT be swallowed!
    let mut gate = TileDiffGate::new(TileDiffConfig::default());
    let (w, h) = (64usize, 40usize);
    let mut frame = vec![32u8; w * h];
    assert!(gate.evaluate(w, h, &frame).unwrap().should_emit);

    let mut emitted_during_fade = 0usize;
    for step in 1..=36u8 {
        frame.fill(32u8.saturating_add(step.saturating_mul(6)));
        if gate.evaluate(w, h, &frame).unwrap().should_emit {
            emitted_during_fade += 1;
        }
    }
    assert!(
        emitted_during_fade >= 1,
        "gradual fade-in from 32 to 248 must emit frames instead of being silently swallowed"
    );

    // 2. Dispersed single-pixel changes below per-tile 5% threshold but above global 0.25% threshold:
    //    `should_emit == true` MUST yield non-empty `dirty_rects`.
    let mut dispersed_gate = TileDiffGate::new(TileDiffConfig::default());
    let base = vec![40u8; w * h];
    assert!(dispersed_gate.evaluate(w, h, &base).unwrap().should_emit);
    let mut dispersed = base.clone();
    for tile_idx in 0..16 {
        // 1 changed pixel in each of 16 tiles (1/16 = 6.25% if tile=16px, wait: use 1 pixel
        // with custom higher tile_dirty_fraction=0.20 so 1/16 < 0.20 while 16/2560 = 0.00625 >= 0.0025).
        let x = tile_idx * 4;
        dispersed[x] = 200;
    }
    let mut strict_tile_gate = TileDiffGate::new(TileDiffConfig {
        tile_dirty_fraction: 0.20,
        ..TileDiffConfig::default()
    });
    assert!(strict_tile_gate.evaluate(w, h, &base).unwrap().should_emit);
    let out = strict_tile_gate.evaluate(w, h, &dispersed).unwrap();
    assert!(out.should_emit);
    assert!(
        !out.dirty_rects.is_empty(),
        "emitted frame must never carry empty dirty_rects"
    );

    // 3. Geometry/rotation change sets `saw_motion = true` so subsequent quiet frames settle.
    let rotated = vec![90u8; h * w];
    let rot_out = dispersed_gate.evaluate(h, w, &rotated).unwrap();
    assert!(rot_out.should_emit && rot_out.is_keyframe);
    assert!(!dispersed_gate.evaluate(h, w, &rotated).unwrap().ui_settled);
    assert!(dispersed_gate.evaluate(h, w, &rotated).unwrap().ui_settled);

    // 4. Frame-to-frame motion below reference threshold MUST reset `quiet_streak`
    //    (prevents premature ui_settled after only 1 quiet frame).
    let mut streak_gate = TileDiffGate::new(TileDiffConfig::default());
    assert!(
        streak_gate
            .evaluate(w, h, &vec![100u8; w * h])
            .unwrap()
            .should_emit
    );
    assert!(
        streak_gate
            .evaluate(w, h, &vec![200u8; w * h])
            .unwrap()
            .should_emit
    );
    // Quiet vs ref (+7 < 8) and vs prev (+7 < 8) -> quiet_streak = 1
    let o2 = streak_gate.evaluate(w, h, &vec![207u8; w * h]).unwrap();
    assert!(!o2.should_emit && !o2.ui_settled);
    // Below ref (-7 < 8) BUT 100% frame-to-frame motion (-14 >= 8) -> MUST reset quiet_streak = 0!
    let o3 = streak_gate.evaluate(w, h, &vec![193u8; w * h]).unwrap();
    assert!(!o3.should_emit && !o3.ui_settled);
    // Only 1 quiet frame since motion -> MUST NOT settle yet!
    let o4 = streak_gate.evaluate(w, h, &vec![193u8; w * h]).unwrap();
    assert!(
        !o4.should_emit && !o4.ui_settled,
        "must require 2 consecutive quiet frames after motion"
    );
    // 2nd consecutive quiet frame -> settles now.
    let o5 = streak_gate.evaluate(w, h, &vec![193u8; w * h]).unwrap();
    assert!(!o5.should_emit && o5.ui_settled);
}

#[test]
fn atom_composer_clamps_extreme_duration_without_oom() {
    let p0 = (
        NormalizedCoord::new(0.1).unwrap(),
        NormalizedCoord::new(0.1).unwrap(),
    );
    let p1 = (
        NormalizedCoord::new(0.9).unwrap(),
        NormalizedCoord::new(0.9).unwrap(),
    );
    let drag_ops = AtomComposer::drag(p0, p1, u32::MAX, PointerButton::Left);
    assert!(drag_ops.len() <= 10_000);
    let pinch_ops = AtomComposer::pinch(p0, p1, p1, p0, u32::MAX);
    assert!(pinch_ops.len() <= 15_000);
}

#[test]
fn model_config_blocks_raw_secrets_and_converts_all_coord_spaces() {
    let synthetic_secret_like = format!("{}{}", "sk-proj-", "invalid_test_env_value");
    let bad = ModelConfig {
        provider: ModelProvider::Deepseek,
        model: "deepseek-flash".to_string(),
        base_url: "https://api.deepseek.com/v1".to_string(),
        api_key_env: Some(synthetic_secret_like),
        coord_space: CoordSpace::Normalized1000,
        image_max_long_edge: 1280,
        stream: true,
    };
    assert!(validate_model_config(&bad).is_err());

    let bad_akia = ModelConfig {
        api_key_env: Some(format!("{}{}", "AKIA", "0123456789ABCDEF")),
        ..bad.clone()
    };
    assert!(validate_model_config(&bad_akia).is_err());

    let bad_digit = ModelConfig {
        api_key_env: Some("1INVALID_ENV".to_string()),
        ..bad.clone()
    };
    assert!(validate_model_config(&bad_digit).is_err());

    let (nx, ny) =
        model_coord_to_normalized(500.0, 250.0, CoordSpace::Normalized1000, 1280, 720).unwrap();
    assert!((nx.get() - 0.5).abs() < 1e-5);
    assert!((ny.get() - 0.25).abs() < 1e-5);

    let (px, py) =
        model_coord_to_normalized(640.0, 360.0, CoordSpace::PixelResized, 1280, 720).unwrap();
    assert!((px.get() - 0.5).abs() < 1e-5);
    assert!((py.get() - 0.5).abs() < 1e-5);

    let synthetic_key = format!("{}{}", "sk-", "live1234567890");
    let input = format!(
        "err auth=Bearer abcdefgh12345678 lower=bearer   lower_secret_987654321 \
         upper=BEARER\tupper_secret_987654321 key={synthetic_key} custom=TOPSECRET_VAL \
         benign=task-manager_service,desk-dive-capture,mask-alpha_beta"
    );
    let redacted = redact_secrets(&input, &["TOPSECRET_VAL"]);
    assert!(!redacted.contains("abcdefgh12345678"));
    assert!(!redacted.contains("lower_secret_987654321"));
    assert!(!redacted.contains("upper_secret_987654321"));
    assert!(!redacted.contains(&synthetic_key));
    assert!(!redacted.contains("TOPSECRET_VAL"));
    assert!(redacted.contains("[REDACTED]"));
    assert!(
        redacted.contains("task-manager_service,desk-dive-capture,mask-alpha_beta"),
        "benign identifiers containing 'sk-' must never be corrupted: {redacted}"
    );

    // Overlapping exact secrets: longest-first prevents partial suffix/prefix leak.
    let overlap = redact_secrets(
        "token=SECRET_LONG_SUFFIX_VALUE",
        &["SECRET", "SECRET_LONG_SUFFIX_VALUE"],
    );
    assert_eq!(overlap, "token=[REDACTED]");

    let _ = OpenTarget::Url("https://example.com".to_string());
}
