use omni_cua_model::{
    ModelTransportError, OpenAiCompatibleTransport, ThinkingMode, validate_model_config,
};
use omni_cua_protocol::{CoordSpace, ModelConfig, ModelProvider};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireCoordSpace {
    #[serde(alias = "normalized_1000", alias = "normalized1000")]
    Normalized1000,
    #[serde(alias = "normalized_1", alias = "normalized1")]
    Normalized1,
    PixelResized,
}

impl From<WireCoordSpace> for CoordSpace {
    fn from(value: WireCoordSpace) -> Self {
        match value {
            WireCoordSpace::Normalized1000 => Self::Normalized1000,
            WireCoordSpace::Normalized1 => Self::Normalized1,
            WireCoordSpace::PixelResized => Self::PixelResized,
        }
    }
}

/// Wire-compatible model config accepting both K1 `docs/01` §7.1 (`normalized_1000` / `normalized_1`)
/// and K2 `serde(rename_all = "snake_case")` (`normalized1000` / `normalized1`) spellings.
#[derive(Debug, Deserialize)]
pub(crate) struct WireModelConfig {
    provider: ModelProvider,
    model: String,
    base_url: String,
    #[serde(default)]
    api_key_env: Option<String>,
    coord_space: WireCoordSpace,
    image_max_long_edge: u32,
    stream: bool,
    #[serde(default)]
    thinking: ThinkingMode,
    #[serde(default)]
    extra_body: Option<serde_json::Map<String, serde_json::Value>>,
}

impl WireModelConfig {
    pub(crate) fn into_transport(self) -> Result<OpenAiCompatibleTransport, ModelTransportError> {
        let thinking = self.thinking;
        let extra_body = self.extra_body;
        let cfg = ModelConfig {
            provider: self.provider,
            model: self.model,
            base_url: self.base_url,
            api_key_env: self.api_key_env,
            coord_space: self.coord_space.into(),
            image_max_long_edge: self.image_max_long_edge,
            stream: self.stream,
        };
        let transport = OpenAiCompatibleTransport::new(cfg)?.with_thinking(thinking);
        match extra_body {
            Some(extra) => transport.with_extra_body(extra),
            None => Ok(transport),
        }
    }
}

impl From<WireModelConfig> for ModelConfig {
    fn from(w: WireModelConfig) -> Self {
        Self {
            provider: w.provider,
            model: w.model,
            base_url: w.base_url,
            api_key_env: w.api_key_env,
            coord_space: w.coord_space.into(),
            image_max_long_edge: w.image_max_long_edge,
            stream: w.stream,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModelConfigDocument {
    model: WireModelConfig,
}

/// Parses a `[model]` TOML configuration (`docs/01-architecture-design.md` §7.1)
/// and enforces credential & endpoint safety via `validate_model_config`.
pub fn parse_model_config_toml(raw: &str) -> Result<ModelConfig, ModelTransportError> {
    let doc: ModelConfigDocument = toml::from_str(raw).map_err(|err| {
        ModelTransportError::InvalidConfig(format!("failed parsing model TOML: {err}"))
    })?;
    let cfg: ModelConfig = doc.model.into();
    validate_model_config(&cfg)?;
    Ok(cfg)
}
