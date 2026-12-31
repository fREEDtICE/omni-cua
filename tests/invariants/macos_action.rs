use omni_cua_action::ActionExecError;
use omni_cua_action::macos::keymap::{
    CG_FLAG_ALTERNATE, CG_FLAG_COMMAND, CG_FLAG_CONTROL, CG_FLAG_SHIFT, compute_modifier_flags,
    keycode_to_macos, modifier_flag_for_key,
};
use omni_cua_action::macos::parse::{
    ClickStateTracker, MACOS_CGEVENT_MAX_UTF16_UNITS, chunk_utf16_for_cgevent,
    filter_and_sort_apps, parse_app_info_plist, parse_lsappinfo_front, parse_lsappinfo_front_asn,
    post_complete_key_pair, post_text_input_scalars, rotation_from_degrees, scan_app_bundles,
    validate_bundle_id, validate_open_url,
};
use omni_cua_protocol::{AppInfo, AtomErrorCode, ForegroundInfo, KeyCode, PointerButton, Rotation};
use proptest::prelude::*;
use std::time::{Duration, Instant};

mod key_event_flags;

#[test]
fn macos_plist_parser_extracts_metadata_and_detects_browsers() {
    let arc_plist = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>company.thebrowser.Browser</string>
    <key>CFBundleDisplayName</key>
    <string>Arc</string>
</dict>
</plist>"#;
    assert_eq!(
        parse_app_info_plist(arc_plist),
        Some(AppInfo {
            id: "company.thebrowser.Browser".to_string(),
            name: "Arc".to_string(),
            category: Some("browser".to_string()),
        })
    );

    // Custom browser detected via http+https CFBundleURLTypes without hardcoding bundle ID.
    let custom_browser_plist = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>org.example.OrionBrowser</string>
    <key>CFBundleName</key>
    <string>Orion</string>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLSchemes</key>
            <array><string>http</string><string>https</string></array>
        </dict>
    </array>
</dict>
</plist>"#;
    assert_eq!(
        parse_app_info_plist(custom_browser_plist),
        Some(AppInfo {
            id: "org.example.OrionBrowser".to_string(),
            name: "Orion".to_string(),
            category: Some("browser".to_string()),
        })
    );

    // Utility app with LSApplicationCategoryType & fallback name from bundle ID.
    let calc_plist = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.apple.calculator</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
</dict>
</plist>"#;
    assert_eq!(
        parse_app_info_plist(calc_plist),
        Some(AppInfo {
            id: "com.apple.calculator".to_string(),
            name: "calculator".to_string(),
            category: Some("utilities".to_string()),
        })
    );

    assert_eq!(parse_app_info_plist(b"not a valid plist"), None);
    assert_eq!(
        parse_app_info_plist(b"<plist version=\"1.0\"><dict></dict></plist>"),
        None
    );
}

#[test]
fn macos_lsappinfo_and_app_filter_and_validators_handle_edge_cases() {
    let raw = r#"
"CFBundleIdentifier"="com.apple.Safari"
"LSDisplayName"="Safari \"Tech\" Preview"
"#;
    assert_eq!(
        parse_lsappinfo_front(raw),
        Some(ForegroundInfo {
            app_id: "com.apple.Safari".to_string(),
            title: "Safari \"Tech\" Preview".to_string(),
        })
    );

    let fallback_raw = "\"CFBundleIdentifier\"=\"com.apple.finder\"\n\"LSDisplayName\"=[ NULL ]\n";
    assert_eq!(
        parse_lsappinfo_front(fallback_raw),
        Some(ForegroundInfo {
            app_id: "com.apple.finder".to_string(),
            title: "finder".to_string(),
        })
    );
    assert_eq!(
        parse_lsappinfo_front("\"LSDisplayName\"=\"NoBundle\""),
        None
    );

    let apps = vec![
        AppInfo {
            id: "com.apple.Safari".to_string(),
            name: "Safari".to_string(),
            category: Some("browser".to_string()),
        },
        AppInfo {
            id: "com.apple.Safari".to_string(),
            name: "Safari Duplicate".to_string(),
            category: Some("browser".to_string()),
        },
        AppInfo {
            id: "com.apple.calculator".to_string(),
            name: "Calculator".to_string(),
            category: Some("utilities".to_string()),
        },
    ];
    let sorted = filter_and_sort_apps(apps.clone(), None);
    assert_eq!(sorted.len(), 2);
    assert_eq!(sorted[0].name, "Calculator");
    assert_eq!(sorted[1].name, "Safari");

    let browsers = filter_and_sort_apps(apps, Some("BROWSER"));
    assert_eq!(browsers.len(), 1);
    assert_eq!(browsers[0].id, "com.apple.Safari");

    assert_eq!(
        validate_open_url("  https://example.com/path?a=1  ").unwrap(),
        "https://example.com/path?a=1"
    );
    assert!(validate_open_url("http://127.0.0.1:8080/form").is_ok());
    assert!(matches!(
        validate_open_url("file:///etc/passwd"),
        Err(ActionExecError::Driver {
            code: AtomErrorCode::UnsupportedOnPlatform,
            ..
        })
    ));
    assert!(validate_open_url("https://example.com/\n--evil").is_err());
    assert!(validate_open_url("   ").is_err());

    assert_eq!(
        validate_bundle_id("com.apple.Safari").unwrap(),
        "com.apple.Safari"
    );
    assert!(matches!(
        validate_bundle_id("-a"),
        Err(ActionExecError::Driver {
            code: AtomErrorCode::AppNotFound,
            ..
        })
    ));
    assert!(validate_bundle_id("  ").is_err());

    assert_eq!(
        parse_lsappinfo_front_asn("ASN:0x0-0x3003:\n").as_deref(),
        Some("ASN:0x0-0x3003:")
    );
    assert_eq!(parse_lsappinfo_front_asn("[ NULL ]\n"), None);
    assert_eq!(parse_lsappinfo_front_asn("   \n"), None);
    assert_eq!(parse_lsappinfo_front_asn("-badflag"), None);
}

#[test]
fn macos_click_state_tracker_supports_double_and_triple_click_and_resets() {
    let mut tracker = ClickStateTracker::default();
    let t0 = Instant::now();

    assert_eq!(
        tracker.next_click_state(PointerButton::Left, (100.0, 200.0), true, t0),
        1
    );
    assert_eq!(
        tracker.next_click_state(
            PointerButton::Left,
            (100.0, 200.0),
            false,
            t0 + Duration::from_millis(30)
        ),
        1
    );
    assert_eq!(
        tracker.next_click_state(
            PointerButton::Left,
            (101.0, 201.0),
            true,
            t0 + Duration::from_millis(80)
        ),
        2
    );
    assert_eq!(
        tracker.next_click_state(
            PointerButton::Left,
            (101.0, 201.0),
            false,
            t0 + Duration::from_millis(110)
        ),
        2
    );
    assert_eq!(
        tracker.next_click_state(
            PointerButton::Left,
            (101.0, 201.0),
            true,
            t0 + Duration::from_millis(180)
        ),
        3
    );
    assert_eq!(
        tracker.next_click_state(
            PointerButton::Right,
            (101.0, 201.0),
            true,
            t0 + Duration::from_millis(220)
        ),
        1
    );
    assert_eq!(
        tracker.next_click_state(
            PointerButton::Right,
            (120.0, 201.0),
            true,
            t0 + Duration::from_millis(260)
        ),
        1
    );
    assert_eq!(
        tracker.next_click_state(
            PointerButton::Right,
            (120.0, 201.0),
            true,
            t0 + Duration::from_millis(900)
        ),
        1
    );
}

#[test]
fn macos_scan_app_bundles_discovers_nested_utilities_and_symlinked_cryptex_apps() {
    let base = std::env::temp_dir().join(format!("omni_cua_app_scan_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let apps_dir = base.join("Applications");
    let util_plist_dir = apps_dir.join("Utilities/Terminal.app/Contents");
    let cryptex_plist_dir = base.join("Cryptex/Safari.app/Contents");
    std::fs::create_dir_all(&util_plist_dir).unwrap();
    std::fs::create_dir_all(&cryptex_plist_dir).unwrap();

    std::fs::write(
        util_plist_dir.join("Info.plist"),
        b"<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.apple.Terminal</string><key>CFBundleName</key><string>Terminal</string></dict></plist>",
    )
    .unwrap();
    std::fs::write(
        cryptex_plist_dir.join("Info.plist"),
        b"<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>com.apple.Safari</string><key>CFBundleDisplayName</key><string>Safari</string></dict></plist>",
    )
    .unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.join("Cryptex/Safari.app"), apps_dir.join("Safari.app"))
            .unwrap();
        std::os::unix::fs::symlink(&apps_dir, apps_dir.join("LoopDir")).unwrap();
    }

    let found = filter_and_sort_apps(scan_app_bundles(&[apps_dir]), None);
    let _ = std::fs::remove_dir_all(&base);

    assert!(found.iter().any(|a| a.id == "com.apple.Terminal"));
    #[cfg(unix)]
    assert!(
        found
            .iter()
            .any(|a| a.id == "com.apple.Safari" && a.category.as_deref() == Some("browser")),
        "symlinked .app bundles like macOS 13+ Cryptex Safari must be discovered, got: {found:?}"
    );
}

#[test]
fn macos_keymap_and_modifier_flags_and_rotation_are_exact() {
    assert_eq!(keycode_to_macos(&KeyCode::Primary).unwrap().keycode, 0x37);
    assert_eq!(keycode_to_macos(&KeyCode::Meta).unwrap().keycode, 0x37);
    assert_eq!(keycode_to_macos(&KeyCode::Shift).unwrap().keycode, 0x38);
    assert_eq!(keycode_to_macos(&KeyCode::Alt).unwrap().keycode, 0x3A);
    assert_eq!(keycode_to_macos(&KeyCode::Ctrl).unwrap().keycode, 0x3B);
    assert_eq!(keycode_to_macos(&KeyCode::Enter).unwrap().keycode, 0x24);
    assert_eq!(keycode_to_macos(&KeyCode::Escape).unwrap().keycode, 0x35);
    assert_eq!(keycode_to_macos(&KeyCode::Tab).unwrap().keycode, 0x30);
    assert_eq!(keycode_to_macos(&KeyCode::Backspace).unwrap().keycode, 0x33);
    assert_eq!(keycode_to_macos(&KeyCode::Space).unwrap().keycode, 0x31);
    assert_eq!(keycode_to_macos(&KeyCode::Home).unwrap().keycode, 0x73);
    assert_eq!(keycode_to_macos(&KeyCode::ArrowUp).unwrap().keycode, 0x7E);
    assert_eq!(keycode_to_macos(&KeyCode::ArrowDown).unwrap().keycode, 0x7D);
    assert_eq!(keycode_to_macos(&KeyCode::ArrowLeft).unwrap().keycode, 0x7B);
    assert_eq!(
        keycode_to_macos(&KeyCode::ArrowRight).unwrap().keycode,
        0x7C
    );

    let lower_v = keycode_to_macos(&KeyCode::Char('v')).unwrap();
    assert_eq!(lower_v.keycode, 0x09);
    assert!(!lower_v.needs_shift);
    let upper_t = keycode_to_macos(&KeyCode::Char('T')).unwrap();
    assert_eq!(upper_t.keycode, 0x11);
    assert!(upper_t.needs_shift);

    // Every ASCII printable character in standard US ANSI layout maps cleanly.
    for ch in 'a'..='z' {
        assert!(!keycode_to_macos(&KeyCode::Char(ch)).unwrap().needs_shift);
    }
    for ch in 'A'..='Z' {
        assert!(keycode_to_macos(&KeyCode::Char(ch)).unwrap().needs_shift);
    }
    for ch in '0'..='9' {
        assert!(!keycode_to_macos(&KeyCode::Char(ch)).unwrap().needs_shift);
    }

    // Mobile keys and non-ASCII Unicode chars honestly report UnsupportedOnPlatform.
    for unsupported in [KeyCode::Back, KeyCode::Recents, KeyCode::Char('中')] {
        assert!(matches!(
            keycode_to_macos(&unsupported),
            Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                ..
            })
        ));
    }

    assert_eq!(modifier_flag_for_key(&KeyCode::Primary), CG_FLAG_COMMAND);
    assert_eq!(modifier_flag_for_key(&KeyCode::Shift), CG_FLAG_SHIFT);
    assert_eq!(modifier_flag_for_key(&KeyCode::Ctrl), CG_FLAG_CONTROL);
    assert_eq!(modifier_flag_for_key(&KeyCode::Alt), CG_FLAG_ALTERNATE);
    assert_eq!(modifier_flag_for_key(&KeyCode::Char('v')), 0);

    let cmd_shift_flags = compute_modifier_flags(
        &[KeyCode::Primary, KeyCode::Shift, KeyCode::Char('t')],
        false,
    );
    assert_eq!(cmd_shift_flags, CG_FLAG_COMMAND | CG_FLAG_SHIFT);

    assert_eq!(rotation_from_degrees(0.0), Rotation::Deg0);
    assert_eq!(rotation_from_degrees(90.0), Rotation::Deg90);
    assert_eq!(rotation_from_degrees(180.0), Rotation::Deg180);
    assert_eq!(rotation_from_degrees(270.0), Rotation::Deg270);
    assert_eq!(rotation_from_degrees(-90.0), Rotation::Deg270);
    assert_eq!(rotation_from_degrees(f64::NAN), Rotation::Deg0);
    assert_eq!(rotation_from_degrees(f64::INFINITY), Rotation::Deg0);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn macos_utf16_chunking_respects_20_unit_limit_and_preserves_surrogate_pairs(
        text in "([a-zA-Z0-9 你好测试🎉🚀🧪]{0,120})"
    ) {
        let chunks = chunk_utf16_for_cgevent(&text);
        if text.is_empty() {
            prop_assert!(chunks.is_empty());
        } else {
            let mut reconstructed = String::new();
            for chunk in &chunks {
                prop_assert!(!chunk.is_empty());
                prop_assert!(chunk.len() <= MACOS_CGEVENT_MAX_UTF16_UNITS);
                let decoded = String::from_utf16(chunk)
                    .expect("chunk must never split a UTF-16 surrogate pair");
                reconstructed.push_str(&decoded);
            }
            prop_assert_eq!(reconstructed, text);
        }
    }
}

#[test]
fn macos_text_input_posts_each_unicode_scalar_as_its_own_event_payload() {
    let cases: &[(&str, &[&str])] = &[
        ("", &[]),
        ("12+34", &["1", "2", "+", "3", "4"]),
        (
            "AZaz09 !@#~",
            &["A", "Z", "a", "z", "0", "9", " ", "!", "@", "#", "~"],
        ),
        ("你好ab🎉", &["你", "好", "a", "b", "🎉"]),
        ("e\u{301}👍🏽", &["e", "\u{301}", "👍", "🏽"]),
    ];
    for (text, expected) in cases {
        let chunks = chunk_utf16_for_cgevent(text);
        let actual: Vec<String> = chunks
            .iter()
            .map(|chunk| {
                assert!(!chunk.is_empty());
                assert!(chunk.len() <= MACOS_CGEVENT_MAX_UTF16_UNITS);
                String::from_utf16(chunk).expect("chunk must never split a surrogate pair")
            })
            .collect();
        let actual_refs: Vec<&str> = actual.iter().map(String::as_str).collect();
        assert_eq!(
            actual_refs, *expected,
            "each Unicode scalar must be its own event payload for {text:?}"
        );
        assert_eq!(actual.concat(), *text);
    }

    let long: String = "12+34你好🎉".repeat(40);
    let chunks = chunk_utf16_for_cgevent(&long);
    assert_eq!(chunks.len(), long.chars().count());
    let mut reconstructed = String::new();
    for chunk in &chunks {
        assert!(!chunk.is_empty());
        assert!(chunk.len() <= MACOS_CGEVENT_MAX_UTF16_UNITS);
        let decoded = String::from_utf16(chunk).expect("chunk must never split a surrogate pair");
        assert_eq!(decoded.chars().count(), 1);
        reconstructed.push_str(&decoded);
    }
    assert_eq!(reconstructed, long);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn macos_utf16_event_payloads_contain_exactly_one_scalar_each(
        scalars in prop::collection::vec(any::<char>(), 0..96)
    ) {
        let text: String = scalars.into_iter().collect();
        let chunks = chunk_utf16_for_cgevent(&text);
        prop_assert_eq!(chunks.len(), text.chars().count());
        let mut reconstructed = String::new();
        for chunk in &chunks {
            prop_assert!(!chunk.is_empty());
            prop_assert!(chunk.len() <= MACOS_CGEVENT_MAX_UTF16_UNITS);
            let decoded = String::from_utf16(chunk)
                .expect("chunk must never split a UTF-16 surrogate pair");
            prop_assert_eq!(decoded.chars().count(), 1);
            reconstructed.push_str(&decoded);
        }
        prop_assert_eq!(reconstructed, text);
    }
}

#[tokio::test]
async fn macos_text_input_posting_uses_single_scalar_payloads_and_propagates_errors() {
    let mut payloads: Vec<Vec<u16>> = Vec::new();
    post_text_input_scalars("12+34e\u{301}👍🏽", |utf16| {
        payloads.push(utf16.to_vec());
        Ok(())
    })
    .await
    .expect("posting scalar payloads must succeed");
    let decoded: Vec<String> = payloads
        .iter()
        .map(|payload| {
            assert!(!payload.is_empty());
            assert!(payload.len() <= MACOS_CGEVENT_MAX_UTF16_UNITS);
            String::from_utf16(payload).expect("payload must never split a surrogate pair")
        })
        .collect();
    assert_eq!(
        decoded,
        ["1", "2", "+", "3", "4", "e", "\u{301}", "👍", "🏽"]
    );

    payloads.clear();
    post_text_input_scalars("", |utf16| {
        payloads.push(utf16.to_vec());
        Ok(())
    })
    .await
    .expect("empty text must succeed without posting");
    assert!(payloads.is_empty());

    let mut seen = 0usize;
    let err = post_text_input_scalars("abc", |_| {
        seen += 1;
        if seen == 2 {
            Err(ActionExecError::Driver {
                code: AtomErrorCode::InternalError,
                message: "injected post failure".to_string(),
            })
        } else {
            Ok(())
        }
    })
    .await
    .expect_err("local post failure must return immediately");
    assert_eq!(seen, 2);
    assert!(matches!(
        err,
        ActionExecError::Driver {
            code: AtomErrorCode::InternalError,
            ..
        }
    ));
}

#[tokio::test]
async fn macos_text_input_posting_yields_between_complete_scalar_pairs_for_cancellation() {
    let text = "a".repeat(256);
    let notify = tokio::sync::Notify::new();
    let mut posted = 0usize;
    let mut payloads: Vec<Vec<u16>> = Vec::new();
    let cancelled = {
        let post_scalar = |utf16: &[u16]| {
            posted += 1;
            payloads.push(utf16.to_vec());
            if posted == 1 {
                notify.notify_waiters();
            }
            Ok(())
        };
        let stop = async {
            notify.notified().await;
        };
        tokio::select! {
            biased;
            () = stop => true,
            res = post_text_input_scalars(&text, post_scalar) => {
                res.expect("posting must succeed");
                false
            }
        }
    };
    assert!(
        cancelled,
        "outer select! must cancel after a complete scalar event pair"
    );
    assert_eq!(posted, 1);
    assert_eq!(payloads.len(), 1);
    assert!(posted < text.chars().count());
}

async fn observe_fake_text_input_pairs(
    text: &str,
    fail_on_creation: Option<usize>,
) -> (Result<(), ActionExecError>, Vec<String>, Vec<String>) {
    let creations = std::cell::Cell::new(0usize);
    let timeline = std::cell::RefCell::new(Vec::<String>::new());
    let posted = std::cell::RefCell::new(Vec::<String>::new());
    let result = post_text_input_scalars(text, |payload| {
        let decoded = String::from_utf16(payload).expect("single scalar payload");
        let ch = decoded.chars().next().expect("non-empty scalar");
        let build = |is_down: bool| -> Result<(char, bool), ActionExecError> {
            let n = creations.get() + 1;
            creations.set(n);
            let label = format!("{ch}-{}", if is_down { "down" } else { "up" });
            timeline.borrow_mut().push(format!("build:{label}"));
            if fail_on_creation == Some(n) {
                return Err(ActionExecError::Driver {
                    code: AtomErrorCode::InternalError,
                    message: format!("injected create failure #{n}"),
                });
            }
            timeline.borrow_mut().push(format!("configure:{label}"));
            Ok((ch, is_down))
        };
        post_complete_key_pair(
            || build(true),
            || build(false),
            |event| {
                let (ch, is_down) = *event;
                let label = format!("{ch}-{}", if is_down { "down" } else { "up" });
                timeline.borrow_mut().push(format!("post:{label}"));
                posted.borrow_mut().push(label);
            },
        )
    })
    .await;
    (result, timeline.into_inner(), posted.into_inner())
}

#[tokio::test]
async fn macos_text_input_builds_both_events_before_posting_whole_pairs() {
    let (result, timeline, posted) = observe_fake_text_input_pairs("ab", Some(4)).await;
    assert!(result.is_err());
    assert_eq!(
        posted,
        ["a-down", "a-up"],
        "failure creating b's up event must not post b's down event"
    );
    assert_eq!(
        timeline,
        [
            "build:a-down",
            "configure:a-down",
            "build:a-up",
            "configure:a-up",
            "post:a-down",
            "post:a-up",
            "build:b-down",
            "configure:b-down",
            "build:b-up",
        ]
    );

    let (result, timeline, posted) = observe_fake_text_input_pairs("a🎉b", Some(4)).await;
    assert!(result.is_err());
    assert_eq!(
        posted,
        ["a-down", "a-up"],
        "non-BMP scalar failure must not post a half or continue to later scalars"
    );
    assert_eq!(
        timeline,
        [
            "build:a-down",
            "configure:a-down",
            "build:a-up",
            "configure:a-up",
            "post:a-down",
            "post:a-up",
            "build:🎉-down",
            "configure:🎉-down",
            "build:🎉-up",
        ]
    );

    let (result, timeline, posted) = observe_fake_text_input_pairs("ab", None).await;
    result.expect("successful paired posting");
    assert_eq!(posted, ["a-down", "a-up", "b-down", "b-up"]);
    assert_eq!(
        timeline,
        [
            "build:a-down",
            "configure:a-down",
            "build:a-up",
            "configure:a-up",
            "post:a-down",
            "post:a-up",
            "build:b-down",
            "configure:b-down",
            "build:b-up",
            "configure:b-up",
            "post:b-down",
            "post:b-up",
        ]
    );

    let (result, timeline, posted) = observe_fake_text_input_pairs("ab", Some(1)).await;
    assert!(matches!(
        result,
        Err(ActionExecError::Driver {
            code: AtomErrorCode::InternalError,
            ..
        })
    ));
    assert!(posted.is_empty());
    assert_eq!(timeline, ["build:a-down"]);

    let (result, timeline, posted) = observe_fake_text_input_pairs("ab", Some(2)).await;
    assert!(result.is_err());
    assert!(posted.is_empty());
    assert_eq!(timeline, ["build:a-down", "configure:a-down", "build:a-up"]);

    let (result, timeline, posted) = observe_fake_text_input_pairs("ab", Some(3)).await;
    assert!(result.is_err());
    assert_eq!(posted, ["a-down", "a-up"]);
    assert_eq!(
        timeline,
        [
            "build:a-down",
            "configure:a-down",
            "build:a-up",
            "configure:a-up",
            "post:a-down",
            "post:a-up",
            "build:b-down",
        ]
    );
}

#[cfg(target_os = "macos")]
mod macos_host {
    use omni_cua_action::{ActionDriver, ActionExecError, MacosActionDriver};
    use omni_cua_protocol::{
        AtomErrorCode, AtomOp, DisplayInfo, KeyCode, OpenTarget, PointerButton, Rotation,
    };

    fn sample_secondary_display() -> DisplayInfo {
        DisplayInfo {
            id: Some("display_1".to_string()),
            is_primary: false,
            origin: [-1920, 0],
            logical_size: [1920, 1080],
            physical_size: [3840, 2160],
            scale_factor: 2.0,
            rotation: Rotation::Deg0,
        }
    }

    #[tokio::test]
    async fn macos_driver_rejects_invalid_and_unsupported_ops_and_reports_app_not_found() {
        let _trusted = MacosActionDriver::is_accessibility_trusted();
        let driver = MacosActionDriver::new(sample_secondary_display()).unwrap();

        assert!(matches!(
            driver
                .execute_atom(&AtomOp::PointerMove {
                    x: 0.5,
                    y: 0.5,
                    pointer_id: 1,
                })
                .await,
            Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                ..
            })
        ));
        assert!(matches!(
            driver
                .execute_atom(&AtomOp::PointerMove {
                    x: 1.5,
                    y: 0.5,
                    pointer_id: 0,
                })
                .await,
            Err(ActionExecError::Driver {
                code: AtomErrorCode::InvalidCoordinate,
                ..
            })
        ));
        assert!(matches!(
            driver
                .execute_atom(&AtomOp::PointerDown {
                    button: PointerButton::Touch,
                    pointer_id: 0,
                })
                .await,
            Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                ..
            })
        ));
        assert!(matches!(
            driver
                .execute_atom(&AtomOp::KeyDown { key: KeyCode::Back })
                .await,
            Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                ..
            })
        ));
        assert!(matches!(
            driver
                .execute_atom(&AtomOp::OsOpen {
                    target: OpenTarget::Url("file:///etc/passwd".to_string()),
                })
                .await,
            Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                ..
            })
        ));
        // E2E-11 native macOS contract: non-existent bundle ID returns structured APP_NOT_FOUND.
        assert!(matches!(
            driver
                .execute_atom(&AtomOp::OsOpen {
                    target: OpenTarget::AppId("com.omni.cua.FakeNonExistentApp999".to_string()),
                })
                .await,
            Err(ActionExecError::Driver {
                code: AtomErrorCode::AppNotFound,
                ..
            })
        ));
        // Empty text and short sleep succeed cleanly without posting synthetic OS input.
        assert_eq!(
            driver
                .execute_atom(&AtomOp::TextInput {
                    text: String::new(),
                })
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            driver.execute_atom(&AtomOp::Sleep { ms: 1 }).await.unwrap(),
            None
        );
    }
}

#[cfg(all(target_os = "macos", feature = "live-device"))]
mod macos_live_device {
    use omni_cua_action::{ActionDriver, MacosActionDriver, MacosSystemScanner, SystemScanner};
    use omni_cua_protocol::{AtomOp, ScanRequest, TargetOs};

    #[tokio::test]
    async fn live_macos_system_scanner_discovers_displays_default_browser_and_apps() {
        let scanner = MacosSystemScanner::new();
        let displays = scanner.list_displays().unwrap();
        assert!(!displays.is_empty());

        let result = scanner
            .scan(&ScanRequest {
                include_installed_apps: true,
                app_query: None,
            })
            .await
            .unwrap();
        assert_eq!(result.profile.os, TargetOs::Macos);
        assert!(result.profile.display.logical_size[0] > 0);
        assert!(result.profile.display.logical_size[1] > 0);
        assert!(result.profile.display.physical_size[0] >= result.profile.display.logical_size[0]);
        assert!(result.profile.display.scale_factor >= 1.0);
        assert!(
            !result.profile.installed_apps.is_empty(),
            "expected macOS scanner to discover installed .app bundles"
        );
        assert!(
            result.profile.default_browser.is_some(),
            "expected LaunchServices default https browser"
        );
        assert!(
            result
                .profile
                .installed_apps
                .iter()
                .any(|a| a.id == "com.apple.Safari"),
            "macOS scanner must discover symlinked /Applications/Safari.app (E2E-01)"
        );
        let fg = result
            .profile
            .foreground
            .as_ref()
            .expect("lsappinfo front + info must discover foreground app on live macOS host");
        assert!(!fg.app_id.is_empty() && !fg.title.is_empty());
    }

    #[tokio::test]
    async fn live_macos_clipboard_roundtrip_cjk_unicode() {
        let scanner = MacosSystemScanner::new();
        let display = scanner.list_displays().unwrap().into_iter().next().unwrap();
        let driver = MacosActionDriver::new(display).unwrap();

        let original = driver
            .execute_atom(&AtomOp::ClipboardGet)
            .await
            .ok()
            .flatten();
        let probe = "你好 omni-cua 测试 🎉 123";
        driver
            .execute_atom(&AtomOp::ClipboardSet {
                text: probe.to_string(),
            })
            .await
            .unwrap();
        let actual = driver.execute_atom(&AtomOp::ClipboardGet).await.unwrap();
        if let Some(prev) = original {
            let _ = driver
                .execute_atom(&AtomOp::ClipboardSet { text: prev })
                .await;
        }
        assert_eq!(actual.as_deref(), Some(probe));
    }
}
