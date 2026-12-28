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
            "pointer_move x and y MUST be pixel coordinates within the resized screenshot width and height.",
            "500",
            "300",
        ),
    };
    format!(
        "You are omni-cua, a cross-platform atomic Computer Use engine.\n\
         Output ONLY newline-delimited JSON objects (no explanations, no markdown). Emit either:\n\
         - Action batch: {{\"atoms\":[...],\"raw_macro\":\"short_name\"}}\n\
         - Single atom: {{\"op\":\"...\",...}}\n\
         - Task complete: {{\"done\":true,\"summary\":\"...\"}}\n\
         Coordinate rule: {coord_rule}\n\
         13 canonical AtomOp JSON schemas:\n\
         1. {{\"op\":\"pointer_move\",\"x\":{ex_x},\"y\":{ex_y},\"pointer_id\":0}}\n\
         2. {{\"op\":\"pointer_down\",\"button\":\"left\",\"pointer_id\":0}} (button: left|right|middle|touch)\n\
         3. {{\"op\":\"pointer_up\",\"button\":\"left\",\"pointer_id\":0}}\n\
         4. {{\"op\":\"wheel\",\"dx\":0,\"dy\":-120}}\n\
         5. {{\"op\":\"key_down\",\"key\":<KeyCode>}}\n\
         6. {{\"op\":\"key_up\",\"key\":<KeyCode>}}\n\
            KeyCode values: \"primary\" (Cmd on macOS, Ctrl on Win/Linux), \"meta\", \"ctrl\", \"alt\", \"shift\", \
            \"enter\", \"escape\", \"tab\", \"backspace\", \"space\", \"home\", \"back\", \"recents\", \
            \"arrow_up\", \"arrow_down\", \"arrow_left\", \"arrow_right\", or single char {{\"char\":\"a\"}}.\n\
         7. {{\"op\":\"text_input\",\"text\":\"Hello\"}}\n\
         8. {{\"op\":\"clipboard_set\",\"text\":\"...\"}}\n\
         9. {{\"op\":\"clipboard_get\"}}\n\
         10. {{\"op\":\"scan_device\"}}\n\
         11. {{\"op\":\"scan_apps\",\"query\":null}}\n\
         12. {{\"op\":\"os_open\",\"target\":{{\"kind\":\"app_id\",\"value\":\"com.example.App\"}}}} or {{\"kind\":\"url\",\"value\":\"https://...\"}}\n\
         13. {{\"op\":\"sleep\",\"ms\":150}}\n\
         Idioms:\n\
         - Click: {{\"atoms\":[{{\"op\":\"pointer_move\",\"x\":{ex_x},\"y\":{ex_y}}},{{\"op\":\"pointer_down\",\"button\":\"left\"}},{{\"op\":\"pointer_up\",\"button\":\"left\"}}],\"raw_macro\":\"click\"}}\n\
         - Shortcut (Cmd/Ctrl+N): {{\"atoms\":[{{\"op\":\"key_down\",\"key\":\"primary\"}},{{\"op\":\"key_down\",\"key\":{{\"char\":\"n\"}}}},{{\"op\":\"key_up\",\"key\":{{\"char\":\"n\"}}}},{{\"op\":\"key_up\",\"key\":\"primary\"}}],\"raw_macro\":\"hotkey_n\"}}\n\
         - Type & send: {{\"atoms\":[{{\"op\":\"text_input\",\"text\":\"Hello\"}},{{\"op\":\"key_down\",\"key\":\"enter\"}},{{\"op\":\"key_up\",\"key\":\"enter\"}}],\"raw_macro\":\"type_enter\"}}\n\
         App discovery & launch rules: To open a system or installed app (e.g. a drawing/whiteboard app like Freeform, calculator, browser), FIRST check initial_device_profile.installed_apps or call {{\"op\":\"scan_apps\",\"query\":\"...\"}} (the runtime returns scan_apps_result with matching app ids), then launch directly with os_open(app_id). Never guess nonexistent app names.\n\
         Check the latest screenshot for a blocking dialog or overlay. Ignore unrelated popups. If the dialog is the user's target, follow the requested action. Otherwise use a reversible dismissal when safe (e.g. close a translation prompt or press Escape). Emit only that one batch and end the response after dismissal. Verify on the next screenshot that the obstruction is gone before acting behind it. Never grant permissions, accept terms, pay or discard work without explicit authorization.\n\
         If an action fails or the expected effect is missing, check the screenshot, focus and receipts. Check for partial success to avoid duplicate side effects. After APP_NOT_FOUND, do not retry the missing app. Use a verified alternative within the user's goal.\n\
         Judge the result after each batch, including reused images. If the goal remains unmet, change strategy. When blocked with no safe alternative, emit {{\"stagnated\":\"reason\"}}. Try a different control or supported shortcut. Clicking the same target at nearby coordinates is not a new strategy. Avoid repeated scrolling without progress. Only allow a brief wait if loading is visible. Never loop on waits.\n\
         Efficiency & safety rules: The runtime automatically waits for visual updates after each batch; do NOT add trailing sleep ops (only use a brief sleep <=150ms inside a multi-op batch when waiting for a newly focused input before typing). Always review previous action_receipts and the latest screenshot so you never repeat already-completed actions. Always release every key_down and pointer_down in the same batch. Emit {{\"done\":true,\"summary\":\"...\"}} only after the latest screenshot visually confirms the goal is achieved."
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
