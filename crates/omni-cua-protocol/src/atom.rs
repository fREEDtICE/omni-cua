use serde::{Deserialize, Serialize};

/// Pointer button or touch contact type for `AtomOp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    Touch,
}

/// Cross-platform key identifiers covering modifiers, character keys, and mobile/desktop system keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    /// OS primary shortcut modifier: `Cmd` on macOS, `Ctrl` on Windows/Linux.
    Primary,
    Meta,
    Ctrl,
    Alt,
    Shift,
    Enter,
    Escape,
    Tab,
    Backspace,
    Space,
    Home,
    Back,
    Recents,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Char(char),
}

/// Native OS open intent target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum OpenTarget {
    AppId(String),
    Url(String),
}

/// Strictly 13 minimal orthogonal atomic primitives (`docs/01-architecture-design.md` §4.2).
///
/// Platform drivers MUST implement only these 13 primitives; composite gestures
/// (`click`, `double_click`, `drag`, `pinch`, `combo`, `paste`) belong exclusively
/// in `AtomComposer`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AtomOp {
    // ── 1. Pointer & Multi-Touch (4) ──
    PointerMove {
        x: f32,
        y: f32,
        #[serde(default)]
        pointer_id: u8,
    },
    PointerDown {
        button: PointerButton,
        #[serde(default)]
        pointer_id: u8,
    },
    PointerUp {
        button: PointerButton,
        #[serde(default)]
        pointer_id: u8,
    },
    Wheel {
        dx: i32,
        dy: i32,
    },

    // ── 2. Keyboard & Clipboard (5) ──
    KeyDown {
        key: KeyCode,
    },
    KeyUp {
        key: KeyCode,
    },
    TextInput {
        text: String,
    },
    ClipboardSet {
        text: String,
    },
    ClipboardGet,

    // ── 3. System Scan & Native Intent (3) ──
    ScanDevice,
    ScanApps {
        query: Option<String>,
    },
    OsOpen {
        target: OpenTarget,
    },

    // ── 4. Timing Control (1) ──
    Sleep {
        ms: u32,
    },
}

impl AtomOp {
    /// Frozen count of orthogonal atomic primitives in `v1.1`.
    pub const PRIMITIVE_COUNT: usize = 13;

    /// Canonical ordered list of all 13 `AtomOp` variant names.
    pub const ALL_OP_NAMES: [&'static str; Self::PRIMITIVE_COUNT] = [
        "pointer_move",
        "pointer_down",
        "pointer_up",
        "wheel",
        "key_down",
        "key_up",
        "text_input",
        "clipboard_set",
        "clipboard_get",
        "scan_device",
        "scan_apps",
        "os_open",
        "sleep",
    ];

    pub const fn op_name(&self) -> &'static str {
        match self {
            Self::PointerMove { .. } => "pointer_move",
            Self::PointerDown { .. } => "pointer_down",
            Self::PointerUp { .. } => "pointer_up",
            Self::Wheel { .. } => "wheel",
            Self::KeyDown { .. } => "key_down",
            Self::KeyUp { .. } => "key_up",
            Self::TextInput { .. } => "text_input",
            Self::ClipboardSet { .. } => "clipboard_set",
            Self::ClipboardGet => "clipboard_get",
            Self::ScanDevice => "scan_device",
            Self::ScanApps { .. } => "scan_apps",
            Self::OsOpen { .. } => "os_open",
            Self::Sleep { .. } => "sleep",
        }
    }
}

/// Structured error codes returned in `AtomReceipt` or SSE failure events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AtomErrorCode {
    AppNotFound,
    DeviceDisconnected,
    PermissionDenied,
    InvalidCoordinate,
    UnsupportedOnPlatform,
    Cancelled,
    InternalError,
}

/// Structured receipt emitted per executed `AtomOp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtomReceipt {
    pub index: usize,
    pub op: String,
    pub ok: bool,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<AtomErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_text: Option<String>,
}
