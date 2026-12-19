//! Pluggable vision-model transport layer (`DeepSeek` / `Qwen` / `BYOM`) for `omni-cua`.
//!
//! Zero dependencies on `omni-cua-capture`, `omni-cua-action`, or OS GUI FFI crates.

mod action_parser;
pub mod http_transport;
pub mod redact;

use async_trait::async_trait;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::{AtomOp, CoordError, CoordSpace, ModelConfig, NormalizedCoord};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::mpsc;

pub use http_transport::{OpenAiCompatibleTransport, ThinkingMode};
pub use redact::redact_secrets;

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
    #[error("model stream aborted mid-turn: {0}")]
    StreamAborted(String),
}

/// Normalized streaming events produced by any `ModelTransport` implementation.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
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
    Done {
        summary: Option<String>,
    },
}

/// Thin model adapter boundary hiding provider protocol & coordinate differences.
#[async_trait]
pub trait ModelTransport: Send + Sync {
    fn config(&self) -> &ModelConfig;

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
