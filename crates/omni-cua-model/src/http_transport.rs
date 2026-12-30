use crate::diagnostics::Exchange;
use crate::tool_stream::{Choice, Decision};
use crate::{
    ActionFormat, ContextConfig, DEFAULT_REQUEST_TIMEOUT_SECS, MAX_REQUEST_TIMEOUT_SECS,
    ModelEvent, ModelTransport, ModelTransportError, ModelTurnRequest, validate_model_config,
};
use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::{ModelConfig, ModelProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS);
const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(MAX_REQUEST_TIMEOUT_SECS);

/// Preserve the bundled WebPKI trust anchors (including their name constraints)
/// for both model requests and remote device sessions across reqwest upgrades.
pub fn webpki_client_builder() -> Result<reqwest::ClientBuilder, rustls::Error> {
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| rustls::crypto::aws_lc_rs::default_provider().into());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(reqwest::Client::builder().tls_backend_preconfigured(tls))
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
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

#[derive(Deserialize)]
struct ChatCompletionChunk {
    id: Option<String>,
    error: Option<Value>,
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
struct WireUsage {
    #[serde(default, deserialize_with = "present_tokens")]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default, deserialize_with = "present_tokens")]
    completion_tokens: Option<u64>,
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

// Preserve rejection of explicit null, while distinguishing omission from zero.
fn present_tokens<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

impl WireUsage {
    fn into_event(self, ttft_ms: u64) -> ModelEvent {
        let cache_hits = self
            .prompt_cache_hit_tokens
            .or_else(|| self.prompt_tokens_details.and_then(|d| d.cached_tokens));
        let reasoning_tokens = self
            .completion_tokens_details
            .and_then(|d| d.reasoning_tokens);
        crate::diagnostics::Capture::usage(
            self.prompt_tokens,
            self.completion_tokens,
            cache_hits,
            reasoning_tokens,
        );
        ModelEvent::Usage {
            prompt_tokens: self.prompt_tokens.unwrap_or(0),
            prompt_cache_hit_tokens: cache_hits.unwrap_or(0),
            completion_tokens: self.completion_tokens.unwrap_or(0),
            reasoning_tokens,
            ttft_ms,
        }
    }
}

const RESERVED_EXTRA_BODY_KEYS: [&str; 9] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "n",
    "functions",
];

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
    format: ActionFormat,
    assistant: bool,
    user_extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    effective_extra_body: Option<serde_json::Map<String, serde_json::Value>>,
}

impl OpenAiCompatibleTransport {
    pub fn new(config: ModelConfig) -> Result<Self, ModelTransportError> {
        validate_model_config(&config)?;
        let client = webpki_client_builder()
            .map_err(|err| {
                ModelTransportError::InvalidConfig(format!("failed configuring TLS: {err}"))
            })?
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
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
            format: ActionFormat::Json,
            assistant: false,
            user_extra_body: None,
            effective_extra_body: None,
        };
        transport.rebuild_effective_extra_body();
        Ok(transport)
    }

    pub fn with_native_tools(mut self, enabled: bool) -> Self {
        self.format = if enabled {
            ActionFormat::Native
        } else {
            ActionFormat::Json
        };
        self
    }

    /// Compact, newline-committed text commands in the delivered screenshot's pixels.
    pub fn with_playbook(mut self) -> Result<Self, ModelTransportError> {
        if self.native_tools()
            || !self.config.stream
            || self.config.coord_space != omni_cua_protocol::CoordSpace::PixelResized
        {
            return Err(ModelTransportError::InvalidConfig(
                "playbook requires stream=true, native_tools=false and coord_space=pixel_resized"
                    .into(),
            ));
        }
        self.format = ActionFormat::Playbook;
        Ok(self)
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

    /// Role protocols only receive assistant text. No action parsing, fallback
    /// to provider tools or reuse of an incomplete completion.
    pub async fn stream_assistant(
        &self,
        request: &ModelTurnRequest,
        tx: mpsc::Sender<ModelEvent>,
    ) -> Result<(), ModelTransportError> {
        let mut text = self.clone();
        text.assistant = true;
        text.format = ActionFormat::Json;
        text.stream_turn(request, tx).await
    }

    fn parser(&self, request: &ModelTurnRequest) -> Decision {
        if self.assistant {
            Decision::Assistant(Default::default())
        } else {
            Decision::new(&self.config, request, self.format)
        }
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
    ) -> Result<ChatCompletionRequest<'a>, ModelTransportError> {
        let bad =
            || ModelTransportError::InvalidConfig("invalid session prefix or tool history".into());
        let mut messages = Vec::with_capacity(request.messages.len() + 2);
        let mut prefix =
            serde_json::from_str::<Value>(&request.static_prefix_json).unwrap_or_default();
        let mut tools = None;
        if let Some(profile) = prefix
            .as_object_mut()
            .and_then(|obj| obj.remove("initial_device_profile"))
        {
            let coords = if self.native_tools() {
                let schemas = prefix.get_mut("tools").ok_or_else(bad)?.take();
                if !schemas.as_array().is_some_and(|t| !t.is_empty()) {
                    return Err(bad());
                }
                tools = Some(schemas);
                prefix["coordinates"].clone()
            } else {
                json!(self.config.coord_space)
            };
            let system = if self.format == ActionFormat::Json {
                prefix.to_string()
            } else {
                prefix["system_prompt"]
                    .as_str()
                    .ok_or_else(bad)?
                    .to_string()
            };
            messages.push(json!({"role":"system","content":system}));
            let device = json!({"type":"device_context","coordinates":coords,"initial_device_profile":profile});
            messages.push(json!({"role":"user","content":device.to_string()}));
        } else if self.format != ActionFormat::Json {
            return Err(bad());
        } else {
            messages.push(json!({"role":"system","content":request.static_prefix_json}));
        }
        for msg in &request.messages {
            if msg.role == "tool_group" && self.native_tools() {
                let group: Vec<Value> = serde_json::from_str(&msg.content).map_err(|_| bad())?;
                messages.extend(group);
                continue;
            }
            let text = if self.format != ActionFormat::Json {
                msg.content.strip_prefix("goal: ").unwrap_or(&msg.content)
            } else {
                &msg.content
            };
            let content = if let Some(img) = &msg.image {
                let encoded = base64::engine::general_purpose::STANDARD.encode(img.bytes.as_ref());
                let url = format!("data:{};base64,{encoded}", img.mime_type);
                json!([{"type":"text","text":text},{"type":"image_url","image_url":{"url":url}}])
            } else {
                json!(text)
            };
            messages.push(json!({"role":msg.role,"content":content}));
        }
        Ok(ChatCompletionRequest {
            model: self.config.model.as_str(),
            messages,
            tools,
            tool_choice: self.native_tools().then_some("required"),
            stream: self.config.stream,
            stream_options: self.config.stream.then_some(StreamOptions {
                include_usage: true,
            }),
            extra_body: self.effective_extra_body.as_ref(),
        })
    }

    async fn read_entity(
        mut response: reqwest::Response,
        api_key: Option<&str>,
        trace: &mut Option<Exchange>,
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
        String::from_utf8(data).map_err(|_| {
            ModelTransportError::StreamAborted("invalid UTF-8 in model response".into())
        })
    }

    async fn send_request(
        &self,
        body: Vec<u8>,
        api_key: Option<&str>,
        trace: &mut Option<Exchange>,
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
            if let Some(t) = trace {
                t.outcome = if err.is_timeout() {
                    "timeout"
                } else {
                    "transport_error"
                };
            }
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
        trace: &mut Option<Exchange>,
    ) -> Result<(), ModelTransportError> {
        let mut parser = self.parser(request);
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
                if self.assistant
                    && let Some(t) = trace
                {
                    t.outcome = if err.is_timeout() {
                        "timeout"
                    } else {
                        "stream_error"
                    };
                }
                let clean = Self::scrub_secret(&err.to_string(), api_key);
                ModelTransportError::StreamAborted(format!("model stream read failed: {clean}"))
            })?;
            if let Some(t) = trace {
                t.chunk(&chunk);
            }
            line_buf.extend_from_slice(&chunk);

            while let Some(pos) = line_buf.iter().position(|b| *b == b'\n') {
                if (self.assistant || self.format == ActionFormat::Playbook) && pos > 1_048_576 {
                    return Err(ModelTransportError::StreamAborted(
                        "oversized SSE record".into(),
                    ));
                }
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
            if (self.assistant || self.format == ActionFormat::Playbook)
                && line_buf.len() > 1_048_576
            {
                return Err(ModelTransportError::StreamAborted(
                    "oversized SSE record".into(),
                ));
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
        trace: &mut Option<Exchange>,
    ) -> Result<(), ModelTransportError> {
        let body = Self::read_entity(resp, api_key, trace).await?;
        let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let parsed: ChatCompletionChunk = serde_json::from_str(&body).map_err(|err| {
            ModelTransportError::StreamAborted(format!("malformed model JSON response: {err}"))
        })?;
        let mut parser = self.parser(request);
        deliver(&mut parser, parsed, elapsed_ms, false, tx).await?;
        Ok(())
    }
}

async fn deliver(
    parser: &mut Decision,
    chunk: ChatCompletionChunk,
    ttft_ms: u64,
    stream: bool,
    tx: &mpsc::Sender<ModelEvent>,
) -> Result<bool, ModelTransportError> {
    let usage = chunk.usage.map(|u| u.into_event(ttft_ms));
    if matches!(parser, Decision::Assistant(_)) && usage.is_some() {
        // `tool_stream::Assistant::accept` yields at most one event per chunk;
        // hold it so validated usage reaches the receiver before the body.
        let (p, mut rx) = mpsc::channel(1);
        parser
            .consume(chunk.id, chunk.choices, stream, chunk.error.is_some(), &p)
            .await?;
        let tail = if stream { Vec::new() } else { parser.finish()? };
        for ev in usage.into_iter().chain(rx.try_recv().ok()).chain(tail) {
            if tx.send(ev).await.is_err() {
                return Ok(false);
            }
        }
        return Ok(!tx.is_closed());
    }
    parser
        .consume(chunk.id, chunk.choices, stream, chunk.error.is_some(), tx)
        .await?;
    let tail = if stream { Vec::new() } else { parser.finish()? };
    for ev in tail.into_iter().chain(usage) {
        if tx.send(ev).await.is_err() {
            return Ok(false);
        }
    }
    Ok(!tx.is_closed())
}

async fn process_sse_line(
    raw_line: &str,
    parser: &mut Decision,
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

    Ok(if deliver(parser, chunk, recorded_ttft, true, tx).await? {
        SseLineOutcome::Continue
    } else {
        SseLineOutcome::ReceiverClosed
    })
}

#[async_trait]
impl ModelTransport for OpenAiCompatibleTransport {
    fn native_tools(&self) -> bool {
        self.format == ActionFormat::Native
    }
    fn action_format(&self) -> ActionFormat {
        self.format
    }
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
        let body = serde_json::to_vec(&self.build_request_body(request)?).map_err(|_| {
            ModelTransportError::InvalidConfig("model request serialization failed".into())
        })?;
        let mut trace = Exchange::begin(
            &body,
            api_key.as_deref(),
            self.config.stream,
            self.assistant,
        );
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

#[cfg(test)]
mod usage_tests {
    use super::*;
    #[test]
    fn missing_counts_are_unknown_to_trace_but_public_defaults_stay_zero() {
        let usage: WireUsage = serde_json::from_str(r#"{"prompt_tokens":7}"#).unwrap();
        assert_eq!(usage.prompt_tokens, Some(7));
        assert_eq!(usage.completion_tokens, None);
        assert!(matches!(
            usage.into_event(1),
            ModelEvent::Usage {
                prompt_tokens: 7,
                completion_tokens: 0,
                ..
            }
        ));
        assert!(serde_json::from_str::<WireUsage>(r#"{"prompt_tokens":null}"#).is_err());
    }
}
