use omni_cua_protocol::{AtomOp, CoordSpace, DeviceProfile};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

/// Errors raised if a static prefix violates L2 Prefix KV Cache immutability rules.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PrefixError {
    #[error("system prompt must not be empty")]
    EmptySystemPrompt,
    #[error("static prefix must not contain dynamic timestamp/volatile markers: {0}")]
    VolatileMarkerDetected(String),
    #[error("failed serializing canonical prefix: {0}")]
    Serialization(String),
}

/// Compile-time sealed immutable static prefix protecting L2 Prefix KV Cache hits
/// (`docs/01-architecture-design.md` §3.2).
///
/// External crates cannot construct or mutate fields of `SealedPrefix`:
///
/// ```compile_fail
/// use omni_cua_runtime::SealedPrefix;
///
/// let _forged = SealedPrefix {
///     canonical_bytes: b"forged".to_vec(),
///     sha256_hex: "00".to_string(),
///     _sealed: (),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedPrefix {
    canonical_bytes: Vec<u8>,
    sha256_hex: String,
    _sealed: (),
}

impl SealedPrefix {
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical_bytes
    }

    pub fn sha256_hex(&self) -> &str {
        &self.sha256_hex
    }
}

/// Append-only history entry added strictly at the tail of an `AppendOnlySession`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub seq: u64,
    pub role: String,
    pub content: String,
}

/// Strictly Append-Only multimodal session enforcing L2 Prefix KV Cache byte-for-byte
/// prefix stability across all turns.
#[derive(Debug, Clone)]
pub struct AppendOnlySession {
    prefix: SealedPrefix,
    entries: Vec<SessionEntry>,
    next_seq: u64,
}

/// Builds the immutable static system prompt describing all 13 canonical `AtomOp` schemas and the
/// session's fixed coordinate space for L2 Prefix KV Cache stability (`docs/01` §3.2 & §4.2).
pub(crate) fn default_system_prompt(coord_space: CoordSpace) -> String {
    let (coord_rule, ex_x, ex_y) = match coord_space {
        CoordSpace::Normalized1000 => (
            "pointer_move x and y MUST be numbers in [0, 1000] (0=left/top, 1000=right/bottom).",
            "500",
            "300",
        ),
        CoordSpace::Normalized1 => (
            "pointer_move x and y MUST be numbers in [0.0, 1.0] (0.0=left/top, 1.0=right/bottom).",
            "0.5",
            "0.3",
        ),
        CoordSpace::PixelResized => (
            "pointer_move x and y MUST be pixels in the current resized image width and height, not original.",
            "500",
            "300",
        ),
    };
    format!(
        "You are omni-cua, a cross-platform atomic Computer Use engine.\n\
         Output ONLY newline-delimited JSON (no markdown):\n\
         - Action batch: {{\"atoms\":[...],\"raw_macro\":\"short_name\"}}\n\
         - Single atom: {{\"op\":\"...\",...}}\n\
         - Task complete: {{\"done\":true,\"summary\":\"...\"}}\n\
         Coordinates: latest full active-display image (top-left; x by width, y by height); aim clicks at target center unless the user specifies another position; drag uses required start/end, pinch distinct contacts, pointer_move keeps ordered path points, never snapped to a control center; not window-local, device logical/physical pixels, or older images. {coord_rule}\n\
         13 canonical AtomOp JSON schemas:\n\
         1. {{\"op\":\"pointer_move\",\"x\":{ex_x},\"y\":{ex_y},\"pointer_id\":0}}\n\
         2. {{\"op\":\"pointer_down\",\"button\":\"left\",\"pointer_id\":0}} (button: left|right|middle|touch)\n\
         3. {{\"op\":\"pointer_up\",\"button\":\"left\",\"pointer_id\":0}}\n\
         4. {{\"op\":\"wheel\",\"dx\":0,\"dy\":-120}}\n\
         5. {{\"op\":\"key_down\",\"key\":<KeyCode>}}\n\
         6. {{\"op\":\"key_up\",\"key\":<KeyCode>}}\n\
            KeyCode values: \"primary\" (Cmd macOS, Ctrl Win/Linux), \"meta\", \"ctrl\", \"alt\", \"shift\", \
            \"enter\", \"escape\", \"tab\", \"backspace\", \"space\", \"home\", \"back\", \"recents\", \
            \"arrow_up\", \"arrow_down\", \"arrow_left\", \"arrow_right\", or printable char {{\"char\":\"a\"}}.\n\
         7. {{\"op\":\"text_input\",\"text\":\"Hello\"}}\n\
         8. {{\"op\":\"clipboard_set\",\"text\":\"...\"}}\n\
         9. {{\"op\":\"clipboard_get\"}}\n\
         10. {{\"op\":\"scan_device\"}}\n\
         11. {{\"op\":\"scan_apps\",\"query\":null}}\n\
         12. {{\"op\":\"os_open\",\"target\":{{\"kind\":\"app_id\",\"value\":\"com.example.App\"}}}} or {{\"kind\":\"url\",\"value\":\"https://...\"}}\n\
         13. {{\"op\":\"sleep\",\"ms\":150}}\n\
         Idioms (no click/drag ops):\n\
         - Click: {{\"atoms\":[{{\"op\":\"pointer_move\",\"x\":{ex_x},\"y\":{ex_y}}},{{\"op\":\"pointer_down\",\"button\":\"left\"}},{{\"op\":\"pointer_up\",\"button\":\"left\"}}],\"raw_macro\":\"click\"}}\n\
         - Shortcut (Cmd/Ctrl+N): {{\"atoms\":[{{\"op\":\"key_down\",\"key\":\"primary\"}},{{\"op\":\"key_down\",\"key\":{{\"char\":\"n\"}}}},{{\"op\":\"key_up\",\"key\":{{\"char\":\"n\"}}}},{{\"op\":\"key_up\",\"key\":\"primary\"}}],\"raw_macro\":\"hotkey_n\"}}\n\
         - Type & send: {{\"atoms\":[{{\"op\":\"text_input\",\"text\":\"Hello\"}},{{\"op\":\"key_down\",\"key\":\"enter\"}},{{\"op\":\"key_up\",\"key\":\"enter\"}}],\"raw_macro\":\"type_enter\"}}\n\
         App launch: check initial_device_profile.installed_apps or {{\"op\":\"scan_apps\",\"query\":\"...\"}} (scan_apps_result has app ids), then os_open(app_id). Never guess or invent app names.\n\
         Check latest screenshot for a blocking dialog/overlay; ignore unrelated popups. If it is the user's target, follow it; else use a reversible dismissal when safe, emit only that batch and end the response after dismissal. Verify the next screenshot shows it gone before acting behind it. Never grant permissions, accept terms, pay or discard without explicit authorization.\n\
         If an action fails/deviates, check screenshot/focus/receipts/partial success to avoid duplicate side effects; after APP_NOT_FOUND never retry it, use a verified alternative.\n\
         Judge the result after each batch, including reused images. If latest screenshot shows goal met, emit {{\"done\":true,\"summary\":\"...\"}} and do not repeat input. If unmet, relocate on the latest image, change strategy, never replay a possibly effective action. For small dense keys, if goal allows, confirmed focus and keyboard support: prefer verifiable direct text/named keys over speculative repeated clicks; respect explicit click/drag requests. If blocked with no safe alternative emit {{\"stagnated\":\"reason\"}}. Use a different control or shortcut; nearby coordinates on the same target are not a new strategy. Avoid repeated scrolling/waiting without progress; wait briefly only if loading is visible.\n\
         Safety: runtime auto-waits per batch; no trailing sleep ops (only a brief <=150ms sleep in a multi-op batch before typing into newly focused input). Review action_receipts/latest screenshot to avoid repeating completed actions. Release every key_down/pointer_down in the same batch."
    )
}

const FORBIDDEN_VOLATILE_MARKERS: [&str; 4] = [
    "current_time=",
    "timestamp_ms=",
    "now_utc=",
    "live_window_title=",
];

impl AppendOnlySession {
    pub fn new(system_prompt: &str, initial_profile: &DeviceProfile) -> Result<Self, PrefixError> {
        Self::build(system_prompt, initial_profile, false)
    }
    pub(crate) fn build(
        system_prompt: &str,
        initial_profile: &DeviceProfile,
        native: bool,
    ) -> Result<Self, PrefixError> {
        let trimmed = system_prompt.trim();
        if trimmed.is_empty() {
            return Err(PrefixError::EmptySystemPrompt);
        }
        let lower = trimmed.to_ascii_lowercase();
        for marker in FORBIDDEN_VOLATILE_MARKERS {
            if lower.contains(marker) {
                return Err(PrefixError::VolatileMarkerDetected(marker.to_string()));
            }
        }

        // Freeze initial profile WITHOUT volatile live foreground window title in the static prefix.
        let mut static_profile = initial_profile.clone();
        static_profile.foreground = None;

        let mut canonical = serde_json::json!({
            "system_prompt": trimmed,
            "atom_ops": AtomOp::ALL_OP_NAMES,
            "initial_device_profile": static_profile,
        });
        if native {
            canonical["tools"] = serde_json::json!(crate::tool_schema::definitions());
            canonical["coordinates"] =
                serde_json::json!("normalized 0..1, relative to current image, origin top left");
        }
        let canonical_bytes = serde_json::to_vec(&canonical)
            .map_err(|e| PrefixError::Serialization(e.to_string()))?;
        let digest = Sha256::digest(&canonical_bytes);
        let sha256_hex = hex::encode(digest);

        Ok(Self {
            prefix: SealedPrefix {
                canonical_bytes,
                sha256_hex,
                _sealed: (),
            },
            entries: Vec::new(),
            next_seq: 1,
        })
    }

    pub fn prefix(&self) -> &SealedPrefix {
        &self.prefix
    }

    pub fn entries(&self) -> &[SessionEntry] {
        &self.entries
    }

    /// Appends a new turn strictly at the tail; never mutates `prefix` or prior entries.
    pub fn append_turn(&mut self, role: impl Into<String>, content: impl Into<String>) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.entries.push(SessionEntry {
            seq,
            role: role.into(),
            content: content.into(),
        });
        seq
    }

    /// Clears historical conversation turns while preserving the immutable `SealedPrefix`
    /// and strictly monotonic sequence numbering (`ContextMode::Fresh`).
    pub(crate) fn clear_entries(&mut self) {
        self.entries.clear();
    }

    /// Replaces historical turns during epoch compaction while preserving `SealedPrefix`
    /// and strictly monotonic sequence numbering.
    pub(crate) fn replace_entries(&mut self, new_entries: Vec<SessionEntry>) {
        if let Some(max_seq) = new_entries.iter().map(|e| e.seq).max() {
            self.next_seq = self.next_seq.max(max_seq.saturating_add(1));
        }
        self.entries = new_entries;
    }

    /// Allocates the next monotonic entry sequence number for a synthetic ledger entry.
    pub(crate) fn allocate_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }

    /// Renders full wire bytes `[prefix || entries]` and confirms prefix byte-for-byte integrity.
    pub fn render_wire_bytes(&self) -> Vec<u8> {
        let mut out = self.prefix.canonical_bytes.clone();
        for entry in &self.entries {
            out.push(b'\n');
            out.extend_from_slice(entry.role.as_bytes());
            out.push(b':');
            out.extend_from_slice(entry.content.as_bytes());
        }
        out
    }

    /// Recomputes SHA-256 over the wire prefix slice to assert L2 KV Cache prefix immutability.
    pub fn verify_prefix_immutable(&self) -> bool {
        let wire = self.render_wire_bytes();
        let prefix_len = self.prefix.canonical_bytes.len();
        if wire.len() < prefix_len {
            return false;
        }
        let actual_hex = hex::encode(Sha256::digest(&wire[..prefix_len]));
        actual_hex == self.prefix.sha256_hex
    }
}
