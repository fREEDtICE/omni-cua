use omni_cua_action::ActiveState;
use omni_cua_action::macos::keymap::{
    CG_FLAG_ALTERNATE, CG_FLAG_COMMAND, CG_FLAG_CONTROL, CG_FLAG_SHIFT, compute_key_event_flags,
    keycode_to_macos,
};
use omni_cua_protocol::{AtomOp, KeyCode};
use std::collections::BTreeSet;

fn post_key_event(held: &mut BTreeSet<KeyCode>, key: KeyCode, is_down: bool) -> (u16, u64) {
    let mapping = keycode_to_macos(&key).expect("test key must map on macOS");
    let flags = compute_key_event_flags(held.iter(), &key, mapping, is_down);
    if is_down {
        held.insert(key);
    } else {
        held.remove(&key);
    }
    (mapping.keycode, flags)
}

#[test]
fn macos_implicit_shift_is_only_merged_into_key_down_and_not_key_up() {
    for (ch, needs_shift) in [('+', true), ('A', true), ('=', false)] {
        let key = KeyCode::Char(ch);
        let mapping = keycode_to_macos(&key).unwrap();
        assert_eq!(
            mapping.needs_shift, needs_shift,
            "mapping unchanged for {ch:?}"
        );

        let mut held = BTreeSet::new();
        let (down_code, down_flags) = post_key_event(&mut held, key.clone(), true);
        let (up_code, up_flags) = post_key_event(&mut held, key.clone(), false);
        let expected_down = if needs_shift { CG_FLAG_SHIFT } else { 0 };
        assert_eq!(down_code, mapping.keycode);
        assert_eq!(up_code, mapping.keycode);
        assert_eq!(
            down_flags, expected_down,
            "implicit shift on down for {ch:?}"
        );
        assert_eq!(up_flags, 0, "implicit shift must clear on up for {ch:?}");
        assert!(held.is_empty());

        let mut active = ActiveState::new();
        active.record_executed(&AtomOp::KeyDown { key: key.clone() });
        let release_ops = active.drain_release_ops();
        assert_eq!(release_ops, vec![AtomOp::KeyUp { key: key.clone() }]);
        let mut held_after_cleanup = BTreeSet::from([key.clone()]);
        let (_, cleanup_up_flags) = post_key_event(&mut held_after_cleanup, key, false);
        assert_eq!(
            cleanup_up_flags, 0,
            "compensating key up must clear implicit shift for {ch:?}"
        );
    }
}

#[test]
fn macos_explicit_modifiers_survive_character_key_up_and_clear_on_own_key_up() {
    let modifiers = [
        (KeyCode::Primary, CG_FLAG_COMMAND),
        (KeyCode::Ctrl, CG_FLAG_CONTROL),
        (KeyCode::Alt, CG_FLAG_ALTERNATE),
        (KeyCode::Shift, CG_FLAG_SHIFT),
    ];

    for (modifier, flag) in &modifiers {
        let modifier = modifier.clone();
        let flag = *flag;
        let mut held = BTreeSet::new();
        let (_, modifier_down) = post_key_event(&mut held, modifier.clone(), true);
        assert_eq!(modifier_down, flag, "modifier down sets its own flag");

        let (_, plus_down) = post_key_event(&mut held, KeyCode::Char('+'), true);
        assert_eq!(plus_down, flag | CG_FLAG_SHIFT);
        let (_, plus_up) = post_key_event(&mut held, KeyCode::Char('+'), false);
        assert_eq!(
            plus_up, flag,
            "explicit {modifier:?} must remain held after implicit-shift char up"
        );

        let _ = post_key_event(&mut held, KeyCode::Char('A'), true);
        let (_, upper_a_up) = post_key_event(&mut held, KeyCode::Char('A'), false);
        assert_eq!(upper_a_up, flag);

        let (_, modifier_up) = post_key_event(&mut held, modifier, false);
        assert_eq!(modifier_up, 0, "releasing modifier clears its own flag");
        assert!(held.is_empty());
    }

    let mut held = BTreeSet::new();
    for (modifier, _) in &modifiers {
        post_key_event(&mut held, modifier.clone(), true);
    }
    let (_, command_up) = post_key_event(&mut held, KeyCode::Primary, false);
    assert_eq!(
        command_up,
        CG_FLAG_CONTROL | CG_FLAG_ALTERNATE | CG_FLAG_SHIFT,
        "releasing Command preserves other held modifiers"
    );
    let (_, shift_up) = post_key_event(&mut held, KeyCode::Shift, false);
    assert_eq!(
        shift_up,
        CG_FLAG_CONTROL | CG_FLAG_ALTERNATE,
        "releasing Shift preserves Ctrl and Alt"
    );
}
