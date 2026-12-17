use serde::{Deserialize, Serialize};

/// Supported built-in model provider slots plus BYOM (`docs/01-architecture-design.md` §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProvider {
    Deepseek,
    Qwen,
    OpenaiCompatible,
}

/// Coordinate output convention expected from / emitted by a vision model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    Normalized1000,
    Normalized1,
    PixelResized,
}

/// Pluggable model configuration (cloud and local transparent).
///
/// Security invariant: only carries `api_key_env` (environment variable name),
/// NEVER stores raw secret values in config structs or serialized snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    pub provider: ModelProvider,
    pub model: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub coord_space: CoordSpace,
    pub image_max_long_edge: u32,
    pub stream: bool,
}
