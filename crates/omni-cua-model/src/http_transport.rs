use crate::action_parser::ActionStreamParser;
use crate::diagnostics::Exchange;
use crate::{
    ContextConfig, DEFAULT_REQUEST_TIMEOUT_SECS, MAX_REQUEST_TIMEOUT_SECS, ModelEvent,
    ModelTransport, ModelTransportError, ModelTurnRequest, validate_model_config,
};
use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::{ModelConfig, ModelProvider};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS);
const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(MAX_REQUEST_TIMEOUT_SECS);

#[derive(Debug, Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    extra_body: Option<&'a serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Debug, Serialize)]
struct WireMessage<'a> {
    role: &'a str,
    content: WireContent<'a>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WireContent<'a> {
    Text(&'a str),
    Parts(Vec<WireContentPart<'a>>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireContentPart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: WireImageUrl },
}

#[derive(Debug, Serialize)]
struct WireImageUrl {
    url: String,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChunk {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
struct ChunkChoice {
    #[serde(default)]
    delta: Option<ChunkDelta>,
    #[serde(default)]
    message: Option<ChunkDelta>,
}

#[derive(Debug, Deserialize)]
struct ChunkDelta {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

enum SseLineOutcome {
    Continue,
    Done,
    ReceiverClosed,
}

impl WireUsage {
    fn into_event(self, ttft_ms: u64) -> ModelEvent {
        let cache_hits = self
            .prompt_cache_hit_tokens
            .or_else(|| self.prompt_tokens_details.and_then(|d| d.cached_tokens))
            .unwrap_or(0);
        let reasoning_tokens = self
            .completion_tokens_details
            .and_then(|d| d.reasoning_tokens);
        ModelEvent::Usage {
            prompt_tokens: self.prompt_tokens,
            prompt_cache_hit_tokens: cache_hits,
            completion_tokens: self.completion_tokens,
            reasoning_tokens,
            ttft_ms,
        }
    }
}

const RESERVED_EXTRA_BODY_KEYS: [&str; 4] = ["model", "messages", "stream", "stream_options"];

/// Controls provider-native reasoning/thinking behavior (`DeepSeek` / `Qwen` / BYOM).
///
/// Defaults to [`ThinkingMode::Disabled`] for low-latency GUI loops: automatically maps to
/// `{"thinking":{"type":"disabled"}}` on `Deepseek` and `{"enable_thinking":false}` on `Qwen`,
/// while leaving `OpenaiCompatible` (BYOM) untouched to avoid rejecting unknown vendor fields.
/// User-provided keys in `extra_body` always take precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingMode {
    #[default]
    Disabled,
    Enabled,
    ProviderDefault,
}

/// Unified pure-Rust (`rustls`) streaming OpenAI-Compatible model transport
/// supporting `DeepSeek`, `Qwen`, and arbitrary BYOM endpoints (`docs/01` §7).
#[derive(Debug, Clone)]
pub struct OpenAiCompatibleTransport {
    config: ModelConfig,
    client: reqwest::Client,
    endpoint_url: String,
    request_timeout: Duration,
    context: ContextConfig,
    thinking: ThinkingMode,
    user_extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    effective_extra_body: Option<serde_json::Map<String, serde_json::Value>>,
}

impl OpenAiCompatibleTransport {
    pub fn new(config: ModelConfig) -> Result<Self, ModelTransportError> {
        validate_model_config(&config)?;
        let client = reqwest::Client::builder().build().map_err(|err| {
            ModelTransportError::InvalidConfig(format!("failed creating HTTP client: {err}"))
        })?;
        let trimmed = config.base_url.trim_end_matches('/');
        let endpoint_url = if trimmed.ends_with("/chat/completions") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/chat/completions")
        };
        let mut transport = Self {
            config,
            client,
            endpoint_url,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            context: ContextConfig::default(),
            thinking: ThinkingMode::Disabled,
            user_extra_body: None,
            effective_extra_body: None,
        };
        transport.rebuild_effective_extra_body();
        Ok(transport)
    }

    /// Overrides the per-request HTTP/SSE timeout (defaults to 60 seconds).
    /// Rejects zero or excessively large durations (> 24 hours).
    pub fn with_request_timeout(mut self, timeout: Duration) -> Result<Self, ModelTransportError> {
        if timeout.is_zero() {
            return Err(ModelTransportError::InvalidConfig(
                "request_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if timeout > MAX_REQUEST_TIMEOUT {
            return Err(ModelTransportError::InvalidConfig(format!(
                "request_timeout_secs must not exceed {MAX_REQUEST_TIMEOUT_SECS} seconds"
            )));
        }
        self.request_timeout = timeout;
        Ok(self)
    }

    /// Configures system-wide context window and screenshot retention bounds.
    pub fn with_context_config(
        mut self,
        context: ContextConfig,
    ) -> Result<Self, ModelTransportError> {
        context.validate()?;
        self.context = context;
        Ok(self)
    }

    /// Configures provider-native thinking behavior (`disabled` by default for `Deepseek`/`Qwen`;
    /// call `.with_thinking(ThinkingMode::Enabled)` to explicitly enable reasoning).
    pub fn with_thinking(mut self, mode: ThinkingMode) -> Self {
        self.thinking = mode;
        self.rebuild_effective_extra_body();
        self
    }

    /// Attaches provider-specific top-level request fields (e.g. `{"thinking":{"type":"enabled"}}`
    /// or `{"reasoning_effort":"low"}` per `docs/01` §7.2), rejecting reserved transport keys.
    /// Explicit keys in `extra` always override `ThinkingMode` defaults.
    pub fn with_extra_body(
        mut self,
        extra: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Self, ModelTransportError> {
        for key in RESERVED_EXTRA_BODY_KEYS {
            if extra.contains_key(key) {
                return Err(ModelTransportError::InvalidConfig(format!(
                    "extra_body must not override reserved field '{key}'"
                )));
            }
        }
        self.user_extra_body = if extra.is_empty() { None } else { Some(extra) };
        self.rebuild_effective_extra_body();
        Ok(self)
    }

    fn rebuild_effective_extra_body(&mut self) {
        let mut merged = self.user_extra_body.clone().unwrap_or_default();
        match (self.config.provider, self.thinking) {
            (ModelProvider::Deepseek, ThinkingMode::Disabled) => {
                merged
                    .entry("thinking".to_string())
                    .or_insert_with(|| serde_json::json!({ "type": "disabled" }));
            }
            (ModelProvider::Deepseek, ThinkingMode::Enabled) => {
                merged
                    .entry("thinking".to_string())
                    .or_insert_with(|| serde_json::json!({ "type": "enabled" }));
            }
            (ModelProvider::Qwen, ThinkingMode::Disabled) => {
                merged
                    .entry("enable_thinking".to_string())
                    .or_insert(serde_json::Value::Bool(false));
            }
            (ModelProvider::Qwen, ThinkingMode::Enabled) => {
                merged
                    .entry("enable_thinking".to_string())
                    .or_insert(serde_json::Value::Bool(true));
            }
            (ModelProvider::OpenaiCompatible, _) | (_, ThinkingMode::ProviderDefault) => {}
        }
        self.effective_extra_body = if merged.is_empty() {
            None
        } else {
            Some(merged)
        };
    }

    fn resolve_api_key(&self) -> Result<Option<String>, ModelTransportError> {
        let Some(env_name) = self
            .config
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let value = std::env::var(env_name).map_err(|_| {
            ModelTransportError::InvalidConfig(format!(
                "missing required API key environment variable '{env_name}'"
            ))
        })?;
        if value.trim().is_empty() {
            return Err(ModelTransportError::InvalidConfig(format!(
                "API key environment variable '{env_name}' is empty"
            )));
        }
        Ok(Some(value))
    }

    fn scrub_secret(text: &str, api_key: Option<&str>) -> String {
        match api_key {
            Some(secret) => crate::redact_secrets(text, &[secret]),
            None => crate::redact_secrets(text, &[]),
        }
    }

    fn build_request_body<'a>(
        &'a self,
        request: &'a ModelTurnRequest,
    ) -> ChatCompletionRequest<'a> {
        let mut messages = Vec::with_capacity(request.messages.len() + 1);
        messages.push(WireMessage {
            role: "system",
            content: WireContent::Text(request.static_prefix_json.as_str()),
        });
        for msg in &request.messages {
            let content = match &msg.image {
                None => WireContent::Text(msg.content.as_str()),
                Some(img) => {
                    let encoded =
                        base64::engine::general_purpose::STANDARD.encode(img.bytes.as_ref());
                    let data_url = format!("data:{};base64,{encoded}", img.mime_type);
                    WireContent::Parts(vec![
                        WireContentPart::Text {
                            text: msg.content.as_str(),
                        },
                        WireContentPart::ImageUrl {
                            image_url: WireImageUrl { url: data_url },
                        },
                    ])
                }
            };
            messages.push(WireMessage {
                role: msg.role.as_str(),
                content,
            });
        }
        ChatCompletionRequest {
            model: self.config.model.as_str(),
            messages,
            stream: self.config.stream,
            stream_options: self.config.stream.then_some(StreamOptions {
                include_usage: true,
            }),
            extra_body: self.effective_extra_body.as_ref(),
        }
    }

    async fn read_entity(
        mut response: reqwest::Response,
        api_key: Option<&str>,
        trace: &mut Option<Exchange<'_>>,
    ) -> Result<String, ModelTransportError> {
        let mut data = Vec::new();
        while let Some(bytes) = response.chunk().await.map_err(|err| {
            let clean = Self::scrub_secret(&err.to_string(), api_key);
            ModelTransportError::StreamAborted(format!("failed reading model response: {clean}"))
        })? {
            if let Some(t) = trace {
                t.chunk(&bytes);
            }
            data.extend_from_slice(&bytes);
        }
        Ok(String::from_utf8_lossy(&data).into_owned())
    }

    async fn send_request(
        &self,
        body: Vec<u8>,
        api_key: Option<&str>,
        trace: &mut Option<Exchange<'_>>,
    ) -> Result<reqwest::Response, ModelTransportError> {
        let mut builder = self
            .client
            .post(&self.endpoint_url)
            .timeout(self.request_timeout)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        if let Some(secret) = api_key {
            builder = builder.bearer_auth(secret);
        }
        let resp = builder.send().await.map_err(|err| {
            let clean = Self::scrub_secret(&err.to_string(), api_key);
            ModelTransportError::StreamAborted(format!("model HTTP request failed: {clean}"))
        })?;
        if let Some(t) = trace {
            t.status = Some(resp.status().as_u16());
        }
        if !resp.status().is_success() {
            let status = resp.status();
            Self::read_entity(resp, api_key, trace).await?;
            if let Some(t) = trace {
                t.outcome = "http_error";
            }
            // Untrusted error bodies may encode secrets across unrelated fields.
            // Only the status can cross the public SSE boundary.
            return Err(ModelTransportError::StreamAborted(format!(
                "upstream model returned HTTP {status}: [REDACTED]"
            )));
        }
        Ok(resp)
    }

    async fn consume_sse_response(
        &self,
        resp: reqwest::Response,
        request: &ModelTurnRequest,
        started_at: Instant,
        api_key: Option<&str>,
        tx: &mpsc::Sender<ModelEvent>,
        trace: &mut Option<Exchange<'_>>,
    ) -> Result<(), ModelTransportError> {
        let mut parser = ActionStreamParser::new(
            self.config.coord_space,
            request.resized_width,
            request.resized_height,
        );
        let mut byte_stream = resp.bytes_stream();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut ttft_ms: Option<u64> = None;
        let mut saw_sse_done = false;

        while let Some(chunk_res) = byte_stream.next().await {
            if let Some(reason) = omni_fail_point_return!(
                "model::transport::stream_mid_abort",
                "simulated mid-stream model disconnect"
            ) {
                return Err(ModelTransportError::StreamAborted(Self::scrub_secret(
                    &reason, api_key,
                )));
            }
            let chunk = chunk_res.map_err(|err| {
                let clean = Self::scrub_secret(&err.to_string(), api_key);
                ModelTransportError::StreamAborted(format!("model stream read failed: {clean}"))
            })?;
            if let Some(t) = trace {
                t.chunk(&chunk);
            }
            line_buf.extend_from_slice(&chunk);

            while let Some(pos) = line_buf.iter().position(|b| *b == b'\n') {
                let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
                let line = String::from_utf8(raw_line).map_err(|err| {
                    ModelTransportError::StreamAborted(format!(
                        "invalid UTF-8 in SSE stream: {err}"
                    ))
                })?;
                match process_sse_line(&line, &mut parser, started_at, &mut ttft_ms, tx).await? {
                    SseLineOutcome::Continue => {}
                    SseLineOutcome::Done => {
                        saw_sse_done = true;
                        break;
                    }
                    SseLineOutcome::ReceiverClosed => return Ok(()),
                }
            }
            if saw_sse_done {
                break;
            }
        }

        if !saw_sse_done && !line_buf.is_empty() {
            let tail = String::from_utf8(line_buf).map_err(|err| {
                ModelTransportError::StreamAborted(format!("invalid UTF-8 at SSE tail: {err}"))
            })?;
            match process_sse_line(&tail, &mut parser, started_at, &mut ttft_ms, tx).await? {
                SseLineOutcome::Continue => {}
                SseLineOutcome::Done => saw_sse_done = true,
                SseLineOutcome::ReceiverClosed => return Ok(()),
            }
        }

        if !saw_sse_done && !parser.saw_done() {
            return Err(ModelTransportError::StreamAborted(
                "model SSE stream closed before [DONE]".to_string(),
            ));
        }

        for ev in parser.finish()? {
            if tx.send(ev).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn consume_json_response(
        &self,
        resp: reqwest::Response,
        request: &ModelTurnRequest,
        started_at: Instant,
        api_key: Option<&str>,
        tx: &mpsc::Sender<ModelEvent>,
        trace: &mut Option<Exchange<'_>>,
    ) -> Result<(), ModelTransportError> {
        let body = Self::read_entity(resp, api_key, trace).await?;
        let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let parsed: ChatCompletionChunk = serde_json::from_str(&body).map_err(|err| {
            ModelTransportError::StreamAborted(format!("malformed model JSON response: {err}"))
        })?;

        let mut parser = ActionStreamParser::new(
            self.config.coord_space,
            request.resized_width,
            request.resized_height,
        );
        for choice in parsed.choices {
            if let Some(content) = choice.message.and_then(|m| m.content) {
                for ev in parser.push_delta(&content)? {
                    if tx.send(ev).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
        for ev in parser.finish()? {
            if tx.send(ev).await.is_err() {
                return Ok(());
            }
        }
        if let Some(usage) = parsed.usage {
            let _ = tx.send(usage.into_event(elapsed_ms)).await;
        }
        Ok(())
    }
}

async fn process_sse_line(
    raw_line: &str,
    parser: &mut ActionStreamParser,
    started_at: Instant,
    ttft_ms: &mut Option<u64>,
    tx: &mpsc::Sender<ModelEvent>,
) -> Result<SseLineOutcome, ModelTransportError> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Ok(SseLineOutcome::Continue);
    }
    let Some(data) = trimmed.strip_prefix("data:") else {
        return Ok(SseLineOutcome::Continue);
    };
    let payload = data.trim();
    if payload == "[DONE]" {
        return Ok(SseLineOutcome::Done);
    }

    let chunk: ChatCompletionChunk = serde_json::from_str(payload).map_err(|err| {
        ModelTransportError::StreamAborted(format!("malformed SSE data JSON from model: {err}"))
    })?;

    if ttft_ms.is_none() {
        *ttft_ms = Some(u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX));
    }
    let recorded_ttft = ttft_ms.unwrap_or(0);

    for choice in chunk.choices {
        if let Some(content) = choice.delta.and_then(|d| d.content) {
            for ev in parser.push_delta(&content)? {
                if tx.send(ev).await.is_err() {
                    return Ok(SseLineOutcome::ReceiverClosed);
                }
            }
        }
    }
    if let Some(usage) = chunk.usage
        && tx.send(usage.into_event(recorded_ttft)).await.is_err()
    {
        return Ok(SseLineOutcome::ReceiverClosed);
    }
    Ok(SseLineOutcome::Continue)
}

#[async_trait]
impl ModelTransport for OpenAiCompatibleTransport {
    fn config(&self) -> &ModelConfig {
        &self.config
    }

    fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    fn context_config(&self) -> ContextConfig {
        self.context
    }

    async fn next_turn(&self) -> Result<Vec<ModelEvent>, ModelTransportError> {
        let (tx, mut rx) = mpsc::channel(32);
        let default_req = ModelTurnRequest {
            static_prefix_json: "{}".to_string(),
            messages: Vec::new(),
            resized_width: self.config.image_max_long_edge,
            resized_height: self.config.image_max_long_edge,
        };
        let (stream_res, events) = tokio::join!(self.stream_turn(&default_req, tx), async move {
            let mut collected = Vec::new();
            while let Some(ev) = rx.recv().await {
                collected.push(ev);
            }
            collected
        });
        stream_res?;
        Ok(events)
    }

    async fn stream_turn(
        &self,
        request: &ModelTurnRequest,
        tx: mpsc::Sender<ModelEvent>,
    ) -> Result<(), ModelTransportError> {
        let api_key = self.resolve_api_key()?;
        let started_at = Instant::now();
        let body = serde_json::to_vec(&self.build_request_body(request)).map_err(|_| {
            ModelTransportError::InvalidConfig("model request serialization failed".into())
        })?;
        let mut trace = Exchange::begin(&body, api_key.as_deref(), self.config.stream);
        let resp = self
            .send_request(body, api_key.as_deref(), &mut trace)
            .await?;

        let result = if self.config.stream {
            self.consume_sse_response(
                resp,
                request,
                started_at,
                api_key.as_deref(),
                &tx,
                &mut trace,
            )
            .await
        } else {
            self.consume_json_response(
                resp,
                request,
                started_at,
                api_key.as_deref(),
                &tx,
                &mut trace,
            )
            .await
        };
        if let Some(t) = &mut trace
            && result.is_ok()
            && !tx.is_closed()
        {
            t.outcome = "complete";
        }
        result
    }
}
