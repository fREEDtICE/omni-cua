//! Pluggable vision-model transport layer (`DeepSeek` / `Qwen` / `BYOM`) for `omni-cua`.
//!
//! Zero dependencies on `omni-cua-capture`, `omni-cua-action`, or OS GUI FFI crates.

mod action_parser;
mod command_stream;
mod tool_stream;
pub use tool_stream::ToolCall;
pub mod diagnostics;
pub mod http_transport;
pub mod managed;
pub mod redact;

use async_trait::async_trait;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::{AtomOp, CoordError, CoordSpace, ModelConfig, NormalizedCoord};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc;

pub use http_transport::{OpenAiCompatibleTransport, ThinkingMode};
pub use redact::redact_secrets;

/// Default per-request HTTP/SSE model timeout in seconds when omitted from config.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 60;
/// Upper bound for per-request HTTP/SSE timeout (24 hours) to prevent timer arithmetic overflow.
pub const MAX_REQUEST_TIMEOUT_SECS: u64 = 86_400;
/// Default high-watermark ratio of `context_window` triggering epoch compaction.
pub const DEFAULT_COMPACTION_TRIGGER_RATIO: f32 = 0.80;
/// Default target low-watermark ratio of `context_window` after deterministic epoch compaction.
pub const DEFAULT_COMPACTION_TARGET_RATIO: f32 = 0.40;
/// Default number of recent frame screenshots kept after a compaction pass.
pub const DEFAULT_KEEP_RECENT_IMAGES: usize = 2;

/// Strategy governing automatic context compaction when `context_window` is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    /// Two-watermark epoch compaction: Level 1 batch image offload + Level 2 deterministic
    /// structured ledger folding (0ms latency, zero extra model calls, preserves L2 KV Cache).
    #[default]
    Deterministic,
    /// Disable automatic token/epoch compaction (only `max_context_images` cap applies if set).
    Off,
}

/// System-wide context budget & compaction configuration shared across all model providers
/// (`DeepSeek` / `Qwen` / `OpenaiCompatible`, including local Ollama/vLLM/SGLang).
///
/// Optional bounds default to `None` so strict Append-Only L2 Prefix KV Cache behavior
/// is preserved unless explicitly configured.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ContextConfig {
    /// Optional model context window size in tokens (must be `> 0` when set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Optional cap on how many frame screenshots remain attached in the prompt
    /// (must be `> 0` when set; exceeding triggers batch offload down to `effective_keep_images()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_images: Option<usize>,
    /// Automatic compaction strategy when `context_window` is configured (default: `deterministic`).
    #[serde(default)]
    pub compaction_mode: CompactionMode,
    /// Optional high-watermark fraction of `context_window` triggering epoch compaction
    /// (must be finite and in `(0.0, 1.0]`, default `0.80`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_trigger_ratio: Option<f32>,
    /// Optional number of recent frame screenshots preserved after a compaction pass
    /// (must be `> 0` and `<= max_context_images` when both set; default `2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_recent_images: Option<usize>,
}

impl ContextConfig {
    /// Validates optional context & compaction fields, rejecting zero or contradictory bounds.
    pub fn validate(&self) -> Result<(), ModelTransportError> {
        if self.context_window == Some(0) {
            return Err(ModelTransportError::InvalidConfig(
                "context_window must be greater than 0".to_string(),
            ));
        }
        if self.max_context_images == Some(0) {
            return Err(ModelTransportError::InvalidConfig(
                "max_context_images must be greater than 0".to_string(),
            ));
        }
        if self.keep_recent_images == Some(0) {
            return Err(ModelTransportError::InvalidConfig(
                "keep_recent_images must be greater than 0".to_string(),
            ));
        }
        if let (Some(keep), Some(max)) = (self.keep_recent_images, self.max_context_images)
            && keep > max
        {
            return Err(ModelTransportError::InvalidConfig(
                "keep_recent_images must not exceed max_context_images".to_string(),
            ));
        }
        if let Some(ratio) = self.compaction_trigger_ratio
            && (!ratio.is_finite() || ratio <= 0.0 || ratio > 1.0)
        {
            return Err(ModelTransportError::InvalidConfig(
                "compaction_trigger_ratio must be finite and in (0.0, 1.0]".to_string(),
            ));
        }
        Ok(())
    }

    /// Returns the effective high-watermark ratio (`0.80` by default).
    pub fn effective_trigger_ratio(&self) -> f32 {
        self.compaction_trigger_ratio
            .unwrap_or(DEFAULT_COMPACTION_TRIGGER_RATIO)
    }

    /// Returns the effective screenshot retention target after compaction (`>= 1`).
    pub fn effective_keep_images(&self) -> usize {
        let base = self
            .keep_recent_images
            .unwrap_or(DEFAULT_KEEP_RECENT_IMAGES);
        match self.max_context_images {
            Some(max) => base.min(max).max(1),
            None => base.max(1),
        }
    }
}

/// Zero-copy encoded image attached to a multimodal `ModelMessage` (`docs/01` §7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelImage {
    pub mime_type: String,
    pub bytes: Arc<[u8]>,
}

/// Append-only conversation message passed to `ModelTransport::stream_turn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelMessage {
    pub role: String,
    pub content: String,
    pub image: Option<ModelImage>,
}

/// Request payload for a single model turn, keeping the L2 static prefix strictly immutable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTurnRequest {
    pub static_prefix_json: String,
    pub messages: Vec<ModelMessage>,
    pub resized_width: u32,
    pub resized_height: u32,
}

/// Errors emitted by model config validation or streaming model transport.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelTransportError {
    #[error("invalid model config: {0}")]
    InvalidConfig(String),
    #[error("coordinate conversion failed: {0}")]
    InvalidCoord(#[from] CoordError),
    /// A clean end of the SSE stream left one uncommitted Playbook record.
    #[error("missing final newline in playbook command")]
    MissingPlaybookNewline,
    #[error("model stream aborted mid-turn: {0}")]
    StreamAborted(String),
}

/// Selected once per session. No protocol auto-detection or fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionFormat {
    Json,
    Native,
    Playbook,
}

/// Normalized streaming events produced by any `ModelTransport` implementation.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    /// Uninterpreted assistant content for the role-specific v2 decoders.
    AssistantDelta(String),
    /// One complete LF-delimited record. The bound runtime validates its grammar.
    CommandLine(String),
    ToolCalls {
        calls: Vec<ToolCall>,
        content: String,
        reasoning: String,
    },
    ActionBatch {
        atoms: Vec<AtomOp>,
        raw_macro: Option<String>,
    },
    Usage {
        prompt_tokens: u64,
        prompt_cache_hit_tokens: u64,
        completion_tokens: u64,
        reasoning_tokens: Option<u64>,
        ttft_ms: u64,
    },
    Stagnated {
        reason: String,
    },
    Done {
        summary: Option<String>,
    },
}

/// Thin model adapter boundary hiding provider protocol & coordinate differences.
#[async_trait]
pub trait ModelTransport: Send + Sync {
    fn config(&self) -> &ModelConfig;
    fn native_tools(&self) -> bool {
        false
    }

    fn action_format(&self) -> ActionFormat {
        if self.native_tools() {
            ActionFormat::Native
        } else {
            ActionFormat::Json
        }
    }

    /// Returns the per-request HTTP/SSE timeout configured for this transport.
    fn request_timeout(&self) -> Duration {
        Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS)
    }

    /// Returns the system-wide context configuration attached to this transport.
    fn context_config(&self) -> ContextConfig {
        ContextConfig::default()
    }

    /// Streams one model turn into normalized events.
    async fn next_turn(&self) -> Result<Vec<ModelEvent>, ModelTransportError>;

    /// Streams normalized events incrementally into `tx` as the model emits them
    /// (`E2E-08`: execute-while-streaming).
    async fn stream_turn(
        &self,
        request: &ModelTurnRequest,
        tx: mpsc::Sender<ModelEvent>,
    ) -> Result<(), ModelTransportError> {
        let _ = request;
        for ev in self.next_turn().await? {
            if tx.send(ev).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

/// Validates a `ModelConfig` before use, ensuring `api_key_env` holds an env var name
/// rather than a leaked plaintext credential.
pub fn validate_model_config(cfg: &ModelConfig) -> Result<(), ModelTransportError> {
    if cfg.model.trim().is_empty() {
        return Err(ModelTransportError::InvalidConfig(
            "model name must not be empty".to_string(),
        ));
    }
    if !(cfg.base_url.starts_with("https://") || cfg.base_url.starts_with("http://")) {
        return Err(ModelTransportError::InvalidConfig(
            "base_url must start with http:// or https://".to_string(),
        ));
    }
    if cfg.image_max_long_edge == 0 {
        return Err(ModelTransportError::InvalidConfig(
            "image_max_long_edge must be greater than 0".to_string(),
        ));
    }
    if let Some(env_name) = &cfg.api_key_env {
        let trimmed = env_name.trim();
        if !trimmed.is_empty() {
            let starts_valid = trimmed
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_uppercase() || *b == b'_');
            let valid_env_ident = starts_valid
                && trimmed
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                && !trimmed.starts_with("SK_")
                && !trimmed.starts_with("AKIA")
                && !trimmed.starts_with("sk-");
            if !valid_env_ident {
                return Err(ModelTransportError::InvalidConfig(
                    "api_key_env must be an UPPER_SNAKE_CASE environment variable name, never a raw secret"
                        .to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Converts model-emitted coordinates in `CoordSpace` into canonical `[0.0, 1.0]` `NormalizedCoord`.
pub fn model_coord_to_normalized(
    raw_x: f32,
    raw_y: f32,
    space: CoordSpace,
    resized_width: u32,
    resized_height: u32,
) -> Result<(NormalizedCoord, NormalizedCoord), ModelTransportError> {
    if let Some(reason) = omni_fail_point_return!(
        "model::transport::malformed_action_chunk",
        "malformed chunk"
    ) {
        return Err(ModelTransportError::StreamAborted(reason));
    }
    if !raw_x.is_finite() || !raw_y.is_finite() {
        return Err(ModelTransportError::InvalidCoord(CoordError::OutOfRange {
            axis: "model_coord",
        }));
    }
    let (nx, ny) = match space {
        CoordSpace::Normalized1 => (raw_x, raw_y),
        CoordSpace::Normalized1000 => (raw_x / 1000.0, raw_y / 1000.0),
        CoordSpace::PixelResized => {
            if resized_width == 0 || resized_height == 0 {
                return Err(ModelTransportError::InvalidConfig(
                    "resized image dimensions must be non-zero for pixel_resized coord_space"
                        .to_string(),
                ));
            }
            (raw_x / resized_width as f32, raw_y / resized_height as f32)
        }
    };
    Ok((NormalizedCoord::new(nx)?, NormalizedCoord::new(ny)?))
}
