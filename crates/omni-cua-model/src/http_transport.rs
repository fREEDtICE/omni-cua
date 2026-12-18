use crate::action_parser::ActionStreamParser;
use crate::{
    ModelEvent, ModelTransport, ModelTransportError, ModelTurnRequest, validate_model_config,
};
use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use omni_cua_failpoints::omni_fail_point_return;
use omni_cua_protocol::ModelConfig;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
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
        ModelEvent::Usage {
            prompt_tokens: self.prompt_tokens,
            prompt_cache_hit_tokens: cache_hits,
            completion_tokens: self.completion_tokens,
            ttft_ms,
        }
    }
}

/// Unified pure-Rust (`rustls`) streaming OpenAI-Compatible model transport
/// supporting `DeepSeek`, `Qwen`, and arbitrary BYOM endpoints (`docs/01` §7).
#[derive(Debug, Clone)]
pub struct OpenAiCompatibleTransport {
    config: ModelConfig,
    client: reqwest::Client,
    endpoint_url: String,
}

impl OpenAiCompatibleTransport {
    pub fn new(config: ModelConfig) -> Result<Self, ModelTransportError> {
        validate_model_config(&config)?;
        let client = reqwest::Client::builder()
            .timeout(DEFAULT_REQUEST_TIMEOUT)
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
        Ok(Self {
            config,
            client,
            endpoint_url,
        })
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
        let mut out = text.to_string();
        if let Some(secret) = api_key {
            for candidate in [secret, secret.trim()] {
                if !candidate.is_empty() {
                    out = out.replace(candidate, "[REDACTED]");
                }
            }
        }
        scrub_common_tokens(&out)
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
        }
    }

    async fn send_request(
        &self,
        request: &ModelTurnRequest,
        api_key: Option<&str>,
    ) -> Result<reqwest::Response, ModelTransportError> {
        let body = self.build_request_body(request);
        let mut builder = self.client.post(&self.endpoint_url).json(&body);
        if let Some(secret) = api_key {
            builder = builder.bearer_auth(secret);
        }
        let resp = builder.send().await.map_err(|err| {
            let clean = Self::scrub_secret(&err.to_string(), api_key);
            ModelTransportError::StreamAborted(format!("model HTTP request failed: {clean}"))
        })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let raw_body = resp.text().await.unwrap_or_default();
            // Redact on the full error body BEFORE truncating so secrets straddling offset 256
            // can never leak partial fragments into SSE `TaskFailed.reason`.
            let scrubbed = Self::scrub_secret(&raw_body, api_key);
            let snippet = scrubbed.chars().take(256).collect::<String>();
            return Err(ModelTransportError::StreamAborted(format!(
                "upstream model returned HTTP {status}: {snippet}"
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
    ) -> Result<(), ModelTransportError> {
        let body = resp.text().await.map_err(|err| {
            let clean = Self::scrub_secret(&err.to_string(), api_key);
            ModelTransportError::StreamAborted(format!("failed reading model response: {clean}"))
        })?;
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

fn is_left_boundary(bytes: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    let prev = bytes[pos - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn scrub_common_tokens(input: &str) -> String {
    let mut out = scrub_bearer_tokens(input);
    for prefix in ["sk-proj-", "sk-ant-", "sk-", "ghp_", "github_pat_"] {
        out = scrub_prefixed_tokens(&out, prefix);
    }
    out
}

fn scrub_bearer_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while let Some(rel_pos) = lower[cursor..].find("bearer") {
        let pos = cursor + rel_pos;
        let after_word = pos + "bearer".len();
        if !is_left_boundary(bytes, pos) {
            result.push_str(&text[cursor..after_word]);
            cursor = after_word;
            continue;
        }
        let ws_len = bytes[after_word..]
            .iter()
            .take_while(|b| **b == b' ' || **b == b'\t')
            .count();
        if ws_len == 0 {
            result.push_str(&text[cursor..after_word]);
            cursor = after_word;
            continue;
        }
        let tok_start = after_word + ws_len;
        let tok_len = bytes[tok_start..]
            .iter()
            .take_while(|b| is_token_char(**b))
            .count();
        if tok_len >= 8 {
            result.push_str(&text[cursor..tok_start]);
            result.push_str("[REDACTED]");
            cursor = tok_start + tok_len;
        } else {
            result.push_str(&text[cursor..tok_start]);
            cursor = tok_start;
        }
    }
    result.push_str(&text[cursor..]);
    result
}

fn scrub_prefixed_tokens(text: &str, prefix: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while let Some(rel_pos) = text[cursor..].find(prefix) {
        let pos = cursor + rel_pos;
        let after_prefix = pos + prefix.len();
        if !is_left_boundary(bytes, pos) {
            result.push_str(&text[cursor..after_prefix]);
            cursor = after_prefix;
            continue;
        }
        let tok_len = bytes[after_prefix..]
            .iter()
            .take_while(|b| is_token_char(**b))
            .count();
        if tok_len >= 8 {
            result.push_str(&text[cursor..pos]);
            result.push_str("[REDACTED]");
            cursor = after_prefix + tok_len;
        } else {
            result.push_str(&text[cursor..after_prefix]);
            cursor = after_prefix;
        }
    }
    result.push_str(&text[cursor..]);
    result
}

#[async_trait]
impl ModelTransport for OpenAiCompatibleTransport {
    fn config(&self) -> &ModelConfig {
        &self.config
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
        let resp = self.send_request(request, api_key.as_deref()).await?;

        if self.config.stream {
            self.consume_sse_response(resp, request, started_at, api_key.as_deref(), &tx)
                .await
        } else {
            self.consume_json_response(resp, request, started_at, api_key.as_deref(), &tx)
                .await
        }
    }
}
