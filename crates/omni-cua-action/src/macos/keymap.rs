use crate::active_state::ActionExecError;
use omni_cua_protocol::{AtomErrorCode, KeyCode};

/// macOS `CGEventFlags` bitmask constants (`CGEventTypes.h`).
pub const CG_FLAG_SHIFT: u64 = 0x0002_0000;
pub const CG_FLAG_CONTROL: u64 = 0x0004_0000;
pub const CG_FLAG_ALTERNATE: u64 = 0x0008_0000;
pub const CG_FLAG_COMMAND: u64 = 0x0010_0000;

/// Resolved macOS HIToolbox virtual keycode (`Events.h`) plus whether Shift is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacKeyMapping {
    pub keycode: u16,
    pub needs_shift: bool,
}

/// Maps a canonical [`KeyCode`] to its macOS ANSI virtual keycode.
pub fn keycode_to_macos(key: &KeyCode) -> Result<MacKeyMapping, ActionExecError> {
    let mapping = match key {
        KeyCode::Primary | KeyCode::Meta => MacKeyMapping {
            keycode: 0x37,
            needs_shift: false,
        },
        KeyCode::Ctrl => MacKeyMapping {
            keycode: 0x3B,
            needs_shift: false,
        },
        KeyCode::Alt => MacKeyMapping {
            keycode: 0x3A,
            needs_shift: false,
        },
        KeyCode::Shift => MacKeyMapping {
            keycode: 0x38,
            needs_shift: false,
        },
        KeyCode::Enter => MacKeyMapping {
            keycode: 0x24,
            needs_shift: false,
        },
        KeyCode::Escape => MacKeyMapping {
            keycode: 0x35,
            needs_shift: false,
        },
        KeyCode::Tab => MacKeyMapping {
            keycode: 0x30,
            needs_shift: false,
        },
        KeyCode::Backspace => MacKeyMapping {
            keycode: 0x33,
            needs_shift: false,
        },
        KeyCode::Space => MacKeyMapping {
            keycode: 0x31,
            needs_shift: false,
        },
        KeyCode::Home => MacKeyMapping {
            keycode: 0x73,
            needs_shift: false,
        },
        KeyCode::ArrowUp => MacKeyMapping {
            keycode: 0x7E,
            needs_shift: false,
        },
        KeyCode::ArrowDown => MacKeyMapping {
            keycode: 0x7D,
            needs_shift: false,
        },
        KeyCode::ArrowLeft => MacKeyMapping {
            keycode: 0x7B,
            needs_shift: false,
        },
        KeyCode::ArrowRight => MacKeyMapping {
            keycode: 0x7C,
            needs_shift: false,
        },
        KeyCode::Back | KeyCode::Recents => {
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: format!("mobile system key {key:?} is not supported on macOS"),
            });
        }
        KeyCode::Char(c) => char_to_macos(*c)?,
    };
    Ok(mapping)
}

/// Returns the `CGEventFlags` bit associated with a modifier [`KeyCode`], or `0` for non-modifiers.
pub fn modifier_flag_for_key(key: &KeyCode) -> u64 {
    match key {
        KeyCode::Primary | KeyCode::Meta => CG_FLAG_COMMAND,
        KeyCode::Shift => CG_FLAG_SHIFT,
        KeyCode::Ctrl => CG_FLAG_CONTROL,
        KeyCode::Alt => CG_FLAG_ALTERNATE,
        _ => 0,
    }
}

/// Computes the combined `CGEventFlags` mask from all currently held keys plus optional Shift.
pub fn compute_modifier_flags<'a>(
    held_keys: impl IntoIterator<Item = &'a KeyCode>,
    needs_shift: bool,
) -> u64 {
    let mut flags = if needs_shift { CG_FLAG_SHIFT } else { 0 };
    for key in held_keys {
        flags |= modifier_flag_for_key(key);
    }
    flags
}

/// Computes `CGEventFlags` for one key transition using the mapped key and currently held keys.
/// Implicit Shift from `mapping.needs_shift` is merged only into the key-down event; key-up
/// events clear it while preserving modifiers that are still explicitly held.
pub fn compute_key_event_flags<'a>(
    held_keys: impl IntoIterator<Item = &'a KeyCode>,
    key: &KeyCode,
    mapping: MacKeyMapping,
    is_down: bool,
) -> u64 {
    let mut flags = compute_modifier_flags(
        held_keys.into_iter().filter(|k| is_down || *k != key),
        is_down && mapping.needs_shift,
    );
    if is_down {
        flags |= modifier_flag_for_key(key);
    }
    flags
}

fn char_to_macos(c: char) -> Result<MacKeyMapping, ActionExecError> {
    let (keycode, needs_shift) = match c {
        'a' | 'A' => (0x00, c.is_ascii_uppercase()),
        's' | 'S' => (0x01, c.is_ascii_uppercase()),
        'd' | 'D' => (0x02, c.is_ascii_uppercase()),
        'f' | 'F' => (0x03, c.is_ascii_uppercase()),
        'h' | 'H' => (0x04, c.is_ascii_uppercase()),
        'g' | 'G' => (0x05, c.is_ascii_uppercase()),
        'z' | 'Z' => (0x06, c.is_ascii_uppercase()),
        'x' | 'X' => (0x07, c.is_ascii_uppercase()),
        'c' | 'C' => (0x08, c.is_ascii_uppercase()),
        'v' | 'V' => (0x09, c.is_ascii_uppercase()),
        'b' | 'B' => (0x0B, c.is_ascii_uppercase()),
        'q' | 'Q' => (0x0C, c.is_ascii_uppercase()),
        'w' | 'W' => (0x0D, c.is_ascii_uppercase()),
        'e' | 'E' => (0x0E, c.is_ascii_uppercase()),
        'r' | 'R' => (0x0F, c.is_ascii_uppercase()),
        'y' | 'Y' => (0x10, c.is_ascii_uppercase()),
        't' | 'T' => (0x11, c.is_ascii_uppercase()),
        '1' | '!' => (0x12, c == '!'),
        '2' | '@' => (0x13, c == '@'),
        '3' | '#' => (0x14, c == '#'),
        '4' | '$' => (0x15, c == '$'),
        '6' | '^' => (0x16, c == '^'),
        '5' | '%' => (0x17, c == '%'),
        '=' | '+' => (0x18, c == '+'),
        '9' | '(' => (0x19, c == '('),
        '7' | '&' => (0x1A, c == '&'),
        '-' | '_' => (0x1B, c == '_'),
        '8' | '*' => (0x1C, c == '*'),
        '0' | ')' => (0x1D, c == ')'),
        ']' | '}' => (0x1E, c == '}'),
        'o' | 'O' => (0x1F, c.is_ascii_uppercase()),
        'u' | 'U' => (0x20, c.is_ascii_uppercase()),
        '[' | '{' => (0x21, c == '{'),
        'i' | 'I' => (0x22, c.is_ascii_uppercase()),
        'p' | 'P' => (0x23, c.is_ascii_uppercase()),
        'l' | 'L' => (0x25, c.is_ascii_uppercase()),
        'j' | 'J' => (0x26, c.is_ascii_uppercase()),
        '\'' | '"' => (0x27, c == '"'),
        'k' | 'K' => (0x28, c.is_ascii_uppercase()),
        ';' | ':' => (0x29, c == ':'),
        '\\' | '|' => (0x2A, c == '|'),
        ',' | '<' => (0x2B, c == '<'),
        '/' | '?' => (0x2C, c == '?'),
        'n' | 'N' => (0x2D, c.is_ascii_uppercase()),
        'm' | 'M' => (0x2E, c.is_ascii_uppercase()),
        '.' | '>' => (0x2F, c == '>'),
        '`' | '~' => (0x32, c == '~'),
        ' ' => (0x31, false),
        other => {
            return Err(ActionExecError::Driver {
                code: AtomErrorCode::UnsupportedOnPlatform,
                message: format!(
                    "character '{other}' has no macOS virtual keycode; use AtomOp::TextInput"
                ),
            });
        }
    };
    Ok(MacKeyMapping {
        keycode,
        needs_shift,
    })
}
