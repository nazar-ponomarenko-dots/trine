use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{self, BoxStream, StreamExt};
use reqwest::header::HeaderMap;
use serde_json::{Map, Value, json};

use crate::core::types::{
    ContentBlock, Message, ProviderError, ProviderErrorKind, Role, StopReason, ToolCall, Usage,
    WatchdogKind, is_context_overflow_text,
};
use crate::providers::sse::{SseDecoder, SseEvent};
use crate::providers::{
    ChunkOutcome, LlmProvider, ProviderCapabilities, ProviderRequest, ProviderStream,
    ReasoningDialect, StreamEvent, StreamWatchdog, next_chunk,
};

pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone)]
pub struct GeminiConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub max_context_tokens: usize,
    pub idle_timeout: Duration,
    pub connect_timeout: Duration,
    pub include_thoughts: bool,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u32>,
}

impl Default for GeminiConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: None,
            max_context_tokens: 1_000_000,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            include_thoughts: false,
            rpm_limit: None,
            tpm_limit: None,
        }
    }
}

pub struct GeminiProvider {
    id: String,
    config: GeminiConfig,
    client: reqwest::Client,
    capabilities: ProviderCapabilities,
}

impl GeminiProvider {
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        Self::with_config(GeminiConfig {
            base_url: base_url.into(),
            api_key,
            ..GeminiConfig::default()
        })
    }

    pub fn with_config(config: GeminiConfig) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .build()
            .expect("failed to build reqwest client");
        let capabilities = ProviderCapabilities {
            max_context_tokens: config.max_context_tokens,
            rpm_limit: config.rpm_limit,
            tpm_limit: config.tpm_limit,
            is_local: false,
            supports_native_tools: true,
            supports_prompt_cache: true,
            supports_native_compaction: false,
            reasoning_dialect: ReasoningDialect::GeminiThoughtSig,
            supports_stream_options: false,
        };
        Self {
            id: "gemini".to_string(),
            config,
            client,
            capabilities,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn config(&self) -> &GeminiConfig {
        &self.config
    }

    fn endpoint(&self, model: &str) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        let model = model.strip_prefix("models/").unwrap_or(model);
        format!("{base}/models/{model}:streamGenerateContent?alt=sse")
    }

    fn build_body(&self, req: &ProviderRequest) -> Value {
        let mut body = Map::new();
        let system = system_text(req);
        if !system.trim().is_empty() {
            body.insert(
                "systemInstruction".to_string(),
                json!({"role": "user", "parts": [{"text": system}]}),
            );
        }
        body.insert(
            "contents".to_string(),
            Value::Array(render_contents(&req.messages)),
        );

        let mut generation = Map::new();
        if let Some(temperature) = req.temperature {
            generation.insert("temperature".to_string(), json!(temperature));
        }
        if let Some(max_tokens) = req.max_tokens {
            generation.insert("maxOutputTokens".to_string(), json!(max_tokens));
        }
        if self.config.include_thoughts {
            generation.insert(
                "thinkingConfig".to_string(),
                json!({"includeThoughts": true, "thinkingLevel": "medium"}),
            );
        }
        if !generation.is_empty() {
            body.insert("generationConfig".to_string(), Value::Object(generation));
        }

        if !req.tools.is_empty() {
            let declarations: Vec<Value> = req
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "parametersJsonSchema": tool.parameters,
                    })
                })
                .collect();
            body.insert(
                "tools".to_string(),
                json!([{"functionDeclarations": declarations}]),
            );
        }
        Value::Object(body)
    }
}

#[async_trait::async_trait]
impl LlmProvider for GeminiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    async fn stream(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        let body = self.build_body(&req);
        let mut builder = self
            .client
            .post(self.endpoint(&req.model))
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&body);
        if let Some(key) = self.config.api_key.as_deref() {
            builder = builder.header("x-goog-api-key", key);
        }
        let resp = builder.send().await.map_err(|e| {
            ProviderError::new(
                ProviderErrorKind::TransportBroken,
                format!("request to gemini failed: {e}"),
            )
        })?;

        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            return Err(classify_http(status.as_u16(), &headers, &text));
        }

        let state = GeminiStream {
            bytes: resp.bytes_stream().boxed(),
            decoder: SseDecoder::new(),
            pending: VecDeque::new(),
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            pending_signature: None,
            calls: Vec::new(),
            next_call_id: 0,
            usage: None,
            finish_reason: None,
            finished: false,
            finalized: false,
            watchdog: StreamWatchdog::new(self.config.idle_timeout),
        };
        let events = stream::unfold(Some(state), |state| async move {
            let mut st = state?;
            loop {
                if let Some(event) = st.pending.pop_front() {
                    let terminal =
                        matches!(event, StreamEvent::Done { .. } | StreamEvent::Error(_));
                    return Some((event, if terminal { None } else { Some(st) }));
                }
                if st.finished {
                    return None;
                }
                match next_chunk(&mut st.bytes, &mut st.watchdog).await {
                    ChunkOutcome::Data(bytes) => {
                        st.decoder.feed(&bytes);
                        st.drain();
                    }
                    ChunkOutcome::Eof => st.finalize(),
                    ChunkOutcome::Timeout => st.fail(
                        ProviderError::new(
                            ProviderErrorKind::TransportBroken,
                            format!(
                                "gemini SSE idle timeout: no chunk for {:?}",
                                st.watchdog.idle_timeout()
                            ),
                        )
                        .with_watchdog(WatchdogKind::Idle),
                    ),
                    ChunkOutcome::NoProgress => st.fail(
                        ProviderError::new(
                            ProviderErrorKind::TransportBroken,
                            format!(
                                "gemini SSE no-progress watchdog: stream alive but no model progress for {:?}",
                                st.watchdog.progress_timeout()
                            ),
                        )
                        .with_watchdog(WatchdogKind::NoProgress),
                    ),
                    ChunkOutcome::Error(message) => st.fail(ProviderError::new(
                        ProviderErrorKind::TransportBroken,
                        format!("gemini SSE transport error: {message}"),
                    )),
                }
            }
        });
        Ok(Box::pin(events))
    }
}

struct GeminiStream {
    bytes: BoxStream<'static, Result<Bytes, reqwest::Error>>,
    decoder: SseDecoder,
    pending: VecDeque<StreamEvent>,
    text: String,
    thinking: String,
    thinking_signature: Option<String>,
    pending_signature: Option<String>,
    calls: Vec<ToolCall>,
    next_call_id: usize,
    usage: Option<Usage>,
    finish_reason: Option<String>,
    finished: bool,
    finalized: bool,
    watchdog: StreamWatchdog,
}

impl GeminiStream {
    #[cfg(test)]
    fn test_state() -> Self {
        Self {
            bytes: stream::empty().boxed(),
            decoder: SseDecoder::new(),
            pending: VecDeque::new(),
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            pending_signature: None,
            calls: Vec::new(),
            next_call_id: 0,
            usage: None,
            finish_reason: None,
            finished: false,
            finalized: false,
            watchdog: StreamWatchdog::new(Duration::from_secs(1)),
        }
    }

    fn drain(&mut self) {
        while !self.finished {
            let Some(event) = self.decoder.next_event() else {
                break;
            };
            self.handle_sse_event(event);
        }
    }

    fn handle_sse_event(&mut self, event: SseEvent) {
        if event.is_done() {
            self.finalize();
            return;
        }
        if event.data.trim().is_empty() {
            return;
        }
        let Ok(payload) = serde_json::from_str::<Value>(&event.data) else {
            return;
        };
        self.handle_payload(&payload);
    }

    fn handle_payload(&mut self, payload: &Value) {
        if let Some(error) = payload.get("error").filter(|value| !value.is_null()) {
            self.watchdog.progress();
            self.pending
                .push_back(StreamEvent::Error(classify_error_value(error)));
            self.finished = true;
            self.finalized = true;
            return;
        }

        if let Some(metadata) = payload.get("usageMetadata").filter(|v| !v.is_null()) {
            let usage = parse_usage(metadata);
            self.usage = Some(usage.clone());
            self.pending.push_back(StreamEvent::Usage(usage));
            self.watchdog.progress();
        }

        let Some(candidate) = payload
            .get("candidates")
            .and_then(|c| c.get(0))
            .filter(|v| !v.is_null())
        else {
            return;
        };

        if let Some(parts) = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                self.handle_part(part);
            }
        }

        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
            self.watchdog.progress();
        }
    }

    fn handle_part(&mut self, part: &Value) {
        let signature = part
            .get("thoughtSignature")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let thought = part
            .get("thought")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if let Some(call) = part.get("functionCall").filter(|v| !v.is_null()) {
            self.watchdog.progress();
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let index = self.next_call_id;
            self.next_call_id += 1;
            let concrete_id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{index}"));
            let arguments = call.get("args").cloned().unwrap_or_else(|| json!({}));
            let raw_arguments = serde_json::to_string(&arguments)
                .ok()
                .filter(|s| !s.is_empty());
            let call_signature = signature.or_else(|| self.pending_signature.take());
            self.pending.push_back(StreamEvent::ToolCallDelta {
                index: index as u32,
                id: Some(concrete_id.clone()),
                name: Some(name.clone()),
                arguments_delta: raw_arguments.clone().unwrap_or_default(),
            });
            self.calls.push(ToolCall {
                id: concrete_id,
                name,
                arguments,
                raw_arguments,
                thought_signature: call_signature,
            });
            return;
        }

        let Some(text) = part.get("text").and_then(Value::as_str) else {
            if let Some(signature) = signature
                && self.pending_signature.is_none()
            {
                self.pending_signature = Some(signature);
            }
            return;
        };

        if thought {
            self.thinking.push_str(text);
            if let Some(signature) = signature {
                self.thinking_signature = Some(signature);
            }
            if !text.is_empty() {
                self.watchdog.progress();
                self.pending
                    .push_back(StreamEvent::ThinkingDelta(text.to_string()));
            }
        } else {
            self.text.push_str(text);
            if !text.is_empty() {
                self.watchdog.progress();
                self.pending
                    .push_back(StreamEvent::TextDelta(text.to_string()));
            }
            if let Some(signature) = signature
                && self.pending_signature.is_none()
            {
                self.pending_signature = Some(signature);
            }
        }
    }

    fn finalize(&mut self) {
        if self.finalized {
            self.finished = true;
            return;
        }
        self.finalized = true;
        self.finished = true;

        let mut content = Vec::new();
        if !self.thinking.is_empty() || self.thinking_signature.is_some() {
            content.push(ContentBlock::Thinking {
                text: std::mem::take(&mut self.thinking),
                signature: self.thinking_signature.take(),
            });
        }
        if !self.text.is_empty() {
            content.push(ContentBlock::Text {
                text: std::mem::take(&mut self.text),
            });
        }
        for call in &self.calls {
            content.push(ContentBlock::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                raw_arguments: call.raw_arguments.clone(),
                thought_signature: call.thought_signature.clone(),
            });
        }

        let calls = std::mem::take(&mut self.calls);
        // MAX_TOKENS wins over partial tool calls: the completion gate
        // salvages complete leading calls and drops the truncated tail.
        let stop_reason = match self.finish_reason.as_deref() {
            Some("MAX_TOKENS") | Some("max_tokens") => StopReason::MaxTokens,
            _ if !calls.is_empty() => StopReason::ToolCalls,
            _ => StopReason::EndTurn,
        };
        let message = Message {
            role: Role::Assistant,
            content,
            tool_calls: if calls.is_empty() { None } else { Some(calls) },
        };
        self.pending.push_back(StreamEvent::Done {
            stop_reason,
            message,
        });
    }

    fn fail(&mut self, error: ProviderError) {
        self.finalized = true;
        self.finished = true;
        self.pending.push_back(StreamEvent::Error(error));
    }
}

fn system_text(req: &ProviderRequest) -> String {
    let mut parts = Vec::new();
    if !req.system_prompt.trim().is_empty() {
        parts.push(req.system_prompt.clone());
    }
    for message in &req.messages {
        if message.role == Role::System {
            parts.extend(message.content.iter().filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            }));
        }
    }
    parts.join("\n\n")
}

fn render_contents(messages: &[Message]) -> Vec<Value> {
    let mut out = Vec::new();
    for message in messages {
        match message.role {
            Role::System => {}
            Role::User => {
                let text = blocks_text(&message.content, |block| {
                    matches!(block, ContentBlock::Text { .. })
                });
                out.push(json!({"role": "user", "parts": [{"text": text}]}));
            }
            Role::Assistant => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Thinking { text, signature } => {
                            let mut part = json!({"text": text, "thought": true});
                            if let Some(signature) = signature {
                                part["thoughtSignature"] = json!(signature);
                            }
                            parts.push(part);
                        }
                        ContentBlock::Text { text } => {
                            parts.push(json!({"text": text}));
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            thought_signature,
                            ..
                        } => {
                            let mut function_call = Map::new();
                            function_call.insert("name".to_string(), json!(name));
                            function_call.insert(
                                "args".to_string(),
                                if arguments.is_object() {
                                    arguments.clone()
                                } else {
                                    json!({})
                                },
                            );
                            if !id.is_empty() && !id.starts_with("call_") {
                                function_call.insert("id".to_string(), json!(id));
                            }
                            let mut part = json!({"functionCall": function_call});
                            if let Some(signature) = thought_signature {
                                part["thoughtSignature"] = json!(signature);
                            }
                            parts.push(part);
                        }
                        ContentBlock::ToolResult { .. } => {}
                    }
                }
                if !parts.is_empty() {
                    out.push(json!({"role": "model", "parts": parts}));
                }
            }
            Role::Tool => {
                let parts: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolResult {
                            tool_call_id,
                            name,
                            content,
                            ..
                        } => {
                            let mut response = Map::new();
                            response.insert("name".to_string(), json!(name));
                            response.insert(
                                "response".to_string(),
                                match serde_json::from_str::<Value>(content) {
                                    Ok(Value::Object(object)) => Value::Object(object),
                                    _ => json!({"output": content}),
                                },
                            );
                            if !tool_call_id.is_empty() && !tool_call_id.starts_with("call_") {
                                response.insert("id".to_string(), json!(tool_call_id));
                            }
                            Some(json!({"functionResponse": response}))
                        }
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    out.push(json!({"role": "user", "parts": parts}));
                }
            }
        }
    }
    out
}

fn blocks_text(blocks: &[ContentBlock], keep: impl Fn(&ContentBlock) -> bool) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } if keep(block) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_usage(metadata: &Value) -> Usage {
    let get = |key: &str| metadata.get(key).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input_tokens: get("promptTokenCount"),
        cached_input_tokens: get("cachedContentTokenCount"),
        cache_write_tokens: 0,
        output_tokens: get("candidatesTokenCount"),
        thinking_tokens: get("thoughtsTokenCount"),
    }
}

pub fn classify_http(status: u16, headers: &HeaderMap, body: &str) -> ProviderError {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    classify_with_headers(status, headers, &value, body)
}

fn classify_error_value(error: &Value) -> ProviderError {
    let status = error.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
    let wrapper = json!({"error": error});
    classify_with_headers(status, &HeaderMap::new(), &wrapper, "")
}

fn classify_with_headers(
    status: u16,
    headers: &HeaderMap,
    value: &Value,
    raw_body: &str,
) -> ProviderError {
    let error = value.get("error").unwrap_or(value);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            raw_body
                .chars()
                .take(300)
                .collect::<String>()
                .trim()
                .to_string()
        });
    let status_name = error.get("status").and_then(Value::as_str).unwrap_or("");
    let header_delay = parse_retry_after(headers);

    if status == 429 || status_name == "RESOURCE_EXHAUSTED" {
        let (exhausted, retry_delay) = quota_verdict(error);
        let kind = if exhausted {
            ProviderErrorKind::QuotaExhausted
        } else {
            ProviderErrorKind::RateLimited
        };
        let mut failure = ProviderError::new(
            kind,
            format!(
                "HTTP {status} {status_name}: {message}{}",
                if exhausted {
                    " (quota exhausted; retryDelay ignored)"
                } else {
                    ""
                }
            ),
        );
        failure.retry_after = if exhausted {
            None
        } else {
            retry_delay.or(header_delay)
        };
        return failure;
    }

    let kind = match status {
        401 | 403 => ProviderErrorKind::AuthFailed,
        413 => ProviderErrorKind::ContextOverflow,
        400 | 404 => {
            if is_context_overflow_text(&message) {
                ProviderErrorKind::ContextOverflow
            } else {
                ProviderErrorKind::InvalidRequest
            }
        }
        500..=599 => ProviderErrorKind::Overloaded,
        _ if status_name == "UNAVAILABLE" => ProviderErrorKind::Overloaded,
        _ => ProviderErrorKind::TransportBroken,
    };
    let mut failure = ProviderError::new(kind, format!("HTTP {status} {status_name}: {message}"));
    failure.retry_after = header_delay;
    failure
}

fn quota_verdict(error: &Value) -> (bool, Option<Duration>) {
    let mut blocked = false;
    let mut per_day = false;
    let mut retry_delay = None;
    if let Some(details) = error.get("details").and_then(Value::as_array) {
        for detail in details {
            let kind = detail.get("@type").and_then(Value::as_str).unwrap_or("");
            if kind.ends_with("QuotaFailure") {
                let violations = detail
                    .get("violations")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for violation in violations {
                    let id = violation
                        .get("quotaId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let value = violation
                        .get("quotaValue")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if value == "0" {
                        blocked = true;
                    }
                    if id.contains("perday") {
                        per_day = true;
                    }
                }
            } else if kind.ends_with("RetryInfo") {
                retry_delay = detail
                    .get("retryDelay")
                    .and_then(Value::as_str)
                    .and_then(parse_google_duration);
            }
        }
    }
    if blocked || per_day {
        (true, None)
    } else {
        (false, retry_delay)
    }
}

pub fn parse_google_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut total = 0f64;
    let mut found = false;
    while index < bytes.len() {
        let start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            index += 1;
        }
        if start == index {
            return None;
        }
        let value: f64 = text[start..index].parse().ok()?;
        if index + 1 < bytes.len() && bytes[index] == b'm' && bytes[index + 1] == b's' {
            total += value / 1000.0;
            index += 2;
        } else if index < bytes.len() && bytes[index] == b'h' {
            total += value * 3600.0;
            index += 1;
        } else if index < bytes.len() && bytes[index] == b'm' {
            total += value * 60.0;
            index += 1;
        } else if index < bytes.len() && bytes[index] == b's' {
            total += value;
            index += 1;
        } else {
            return None;
        }
        found = true;
    }
    found.then(|| Duration::from_secs_f64(total))
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    value.parse::<f64>().ok().map(Duration::from_secs_f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers() -> HeaderMap {
        HeaderMap::new()
    }

    fn error_body(quota_id: &str, quota_value: &str, delay: &str) -> String {
        json!({
            "error": {
                "code": 429,
                "message": "You exceeded your current quota...",
                "status": "RESOURCE_EXHAUSTED",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{
                            "quotaMetric": "generativelanguage.googleapis.com/generate_requests_per_model",
                            "quotaId": quota_id,
                            "quotaValue": quota_value
                        }]
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": delay
                    }
                ]
            }
        })
        .to_string()
    }

    #[test]
    fn per_day_quota_is_exhausted_and_ignores_retry_delay() {
        let body = error_body(
            "GenerateRequestsPerDayPerProjectPerModel-FreeTier",
            "20",
            "34s",
        );
        let error = classify_http(429, &headers(), &body);
        assert_eq!(error.kind, ProviderErrorKind::QuotaExhausted);
        assert_eq!(error.retry_after, None, "34s RetryInfo must be ignored");
    }

    #[test]
    fn per_minute_quota_is_rate_limited_with_delay() {
        let body = error_body(
            "GenerateRequestsPerMinutePerProjectPerModel-FreeTier",
            "15",
            "16s",
        );
        let error = classify_http(429, &headers(), &body);
        assert_eq!(error.kind, ProviderErrorKind::RateLimited);
        assert_eq!(error.retry_after, Some(Duration::from_secs(16)));
    }

    #[test]
    fn zero_quota_value_is_exhausted() {
        let body = error_body("SomeQuota", "0", "2s");
        let error = classify_http(429, &headers(), &body);
        assert_eq!(error.kind, ProviderErrorKind::QuotaExhausted);
        assert_eq!(error.retry_after, None);
    }

    #[test]
    fn parses_google_durations() {
        assert_eq!(parse_google_duration("34s"), Some(Duration::from_secs(34)));
        assert_eq!(
            parse_google_duration("2.5s"),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(
            parse_google_duration("150ms"),
            Some(Duration::from_millis(150))
        );
        assert_eq!(
            parse_google_duration("1m30s"),
            Some(Duration::from_secs(90))
        );
        assert_eq!(parse_google_duration("soon"), None);
    }

    #[test]
    fn thought_signature_roundtrips_on_the_same_part() {
        let signature_thought = "sig-thought-1";
        let signature_call = "sig-call-2";
        let payload = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        {"thought": true, "text": "plan...", "thoughtSignature": signature_thought},
                        {"functionCall": {"name": "read", "args": {"path": "a.txt"}},
                         "thoughtSignature": signature_call}
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 100,
                "candidatesTokenCount": 20,
                "thoughtsTokenCount": 7,
                "cachedContentTokenCount": 50,
                "totalTokenCount": 177
            }
        });

        let mut state = GeminiStream::test_state();
        state.handle_payload(&payload);
        state.finalize();
        let done = state
            .pending
            .iter()
            .find_map(|event| match event {
                StreamEvent::Done { message, .. } => Some(message.clone()),
                _ => None,
            })
            .expect("done message");
        let calls = done.tool_calls.clone().expect("tool call");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].thought_signature.as_deref(), Some(signature_call));
        assert_eq!(calls[0].arguments, json!({"path": "a.txt"}));
        match &done.content[0] {
            ContentBlock::Thinking { text, signature } => {
                assert_eq!(text, "plan...");
                assert_eq!(signature.as_deref(), Some(signature_thought));
            }
            other => panic!("expected thinking block, got {other:?}"),
        }
        assert_eq!(state.usage.as_ref().unwrap().cached_input_tokens, 50);
        assert_eq!(state.usage.as_ref().unwrap().thinking_tokens, 7);

        let body = GeminiProvider::new("http://unused", None).build_body(&ProviderRequest::new(
            "gemini-3",
            "sys",
            vec![done.clone()],
        ));
        let parts = body["contents"][0]["parts"].as_array().expect("parts");
        assert_eq!(parts[0]["thought"], json!(true));
        assert_eq!(parts[0]["thoughtSignature"], json!(signature_thought));
        assert_eq!(parts[1]["functionCall"]["name"], json!("read"));
        assert_eq!(parts[1]["thoughtSignature"], json!(signature_call));
    }

    #[test]
    fn function_response_is_always_an_object() {
        let message = Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "call_1".to_string(),
                name: "read".to_string(),
                content: "plain text output".to_string(),
                is_error: false,
            }],
            tool_calls: None,
        };
        let contents = render_contents(&[message]);
        let response = &contents[0]["parts"][0]["functionResponse"]["response"];
        assert!(response.is_object(), "response must be a JSON object");
    }
}
