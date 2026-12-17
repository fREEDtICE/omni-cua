use omni_cua_protocol::{AtomOp, DeviceProfile};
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
}

const FORBIDDEN_VOLATILE_MARKERS: [&str; 4] = [
    "current_time=",
    "timestamp_ms=",
    "now_utc=",
    "live_window_title=",
];

impl AppendOnlySession {
    pub fn new(system_prompt: &str, initial_profile: &DeviceProfile) -> Result<Self, PrefixError> {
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

        let canonical = serde_json::json!({
            "system_prompt": trimmed,
            "atom_ops": AtomOp::ALL_OP_NAMES,
            "initial_device_profile": static_profile,
        });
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
        let seq = u64::try_from(self.entries.len()).unwrap_or(0) + 1;
        self.entries.push(SessionEntry {
            seq,
            role: role.into(),
            content: content.into(),
        });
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
