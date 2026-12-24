use omni_cua_model::{
    CompactionMode, ContextConfig, ModelTransport, ModelTransportError, OpenAiCompatibleTransport,
    ThinkingMode,
};
use omni_cua_protocol::{CoordSpace, ModelConfig, ModelProvider};
use serde::Deserialize;
use std::time::Duration;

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
    request_timeout_secs: Option<u64>,
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    max_context_images: Option<usize>,
    #[serde(default)]
    compaction_mode: CompactionMode,
    #[serde(default)]
    compaction_trigger_ratio: Option<f32>,
    #[serde(default)]
    keep_recent_images: Option<usize>,
    #[serde(default)]
    thinking: ThinkingMode,
    #[serde(default)]
    native_tools: bool,
    #[serde(default)]
    playbook: bool,
    #[serde(default)]
    extra_body: Option<serde_json::Map<String, serde_json::Value>>,
}

impl WireModelConfig {
    pub(crate) fn into_transport(self) -> Result<OpenAiCompatibleTransport, ModelTransportError> {
        let request_timeout_secs = self.request_timeout_secs;
        let context = ContextConfig {
            context_window: self.context_window,
            max_context_images: self.max_context_images,
            compaction_mode: self.compaction_mode,
            compaction_trigger_ratio: self.compaction_trigger_ratio,
            keep_recent_images: self.keep_recent_images,
        };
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
        let mut transport = OpenAiCompatibleTransport::new(cfg)?
            .with_context_config(context)?
            .with_thinking(thinking)
            .with_native_tools(self.native_tools);
        if self.playbook {
            transport = transport.with_playbook()?;
        }
        if let Some(secs) = request_timeout_secs {
            transport = transport.with_request_timeout(Duration::from_secs(secs))?;
        }
        match extra_body {
            Some(extra) => transport.with_extra_body(extra),
            None => Ok(transport),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModelConfigDocument {
    model: WireModelConfig,
}

/// Parses a `[model]` TOML configuration (`docs/01-architecture-design.md` §7.1)
/// and enforces credential, endpoint, timeout, context, and `extra_body` safety
/// via the exact same transport validation path used by HTTP and MCP sessions.
pub fn parse_model_config_toml(raw: &str) -> Result<ModelConfig, ModelTransportError> {
    let doc: ModelConfigDocument = toml::from_str(raw).map_err(|err| {
        ModelTransportError::InvalidConfig(format!("failed parsing model TOML: {err}"))
    })?;
    let transport = doc.model.into_transport()?;
    Ok(transport.config().clone())
}
