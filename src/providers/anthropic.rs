use std::collections::{BTreeMap, VecDeque};
#[cfg(not(feature = "lts"))]
use std::ffi::{CStr, CString, c_char, c_int, c_void};
#[cfg(not(feature = "lts"))]
use std::sync::Mutex;
#[cfg(not(feature = "lts"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream::{self, BoxStream, StreamExt};
use reqwest::header::HeaderMap;
use serde_json::{Map, Value, json};
#[cfg(not(feature = "lts"))]
use tokio::sync::mpsc;

use crate::core::types::{
    ContentBlock, Message, ProviderError, ProviderErrorKind, Role, StopReason, ToolCall, Usage,
    WatchdogKind, is_context_overflow_text,
};
use crate::providers::sse::{SseDecoder, SseEvent};
use crate::providers::{
    ChunkOutcome, LlmProvider, ProviderCapabilities, ProviderRequest, ProviderStream,
    ReasoningDialect, StreamEvent, StreamWatchdog, next_chunk,
};

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
pub const DEFAULT_API_VERSION: &str = "2023-06-01";
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
pub const DEFAULT_MAX_TOKENS: u32 = 8_192;

#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub api_version: String,
    pub beta: Option<String>,
    pub max_context_tokens: usize,
    pub idle_timeout: Duration,
    pub connect_timeout: Duration,
    pub max_tokens: u32,
    pub cache_control: bool,
    /// Advertise and send Anthropic native context-management compaction
    /// when a request opts in.
    pub native_compaction: bool,
    pub echo_thinking: bool,
    pub thinking_budget: u32,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u32>,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: None,
            api_version: DEFAULT_API_VERSION.to_string(),
            beta: None,
            max_context_tokens: 200_000,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_tokens: DEFAULT_MAX_TOKENS,
            cache_control: true,
            native_compaction: true,
            echo_thinking: false,
            thinking_budget: 0,
            rpm_limit: None,
            tpm_limit: None,
        }
    }
}

pub struct AnthropicProvider {
    id: String,
    config: AnthropicConfig,
    client: reqwest::Client,
    capabilities: ProviderCapabilities,
}

impl AnthropicProvider {
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        Self::with_config(AnthropicConfig {
            base_url: base_url.into(),
            api_key,
            ..AnthropicConfig::default()
        })
    }

    pub fn with_config(config: AnthropicConfig) -> Self {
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
            supports_native_compaction: config.native_compaction,
            reasoning_dialect: ReasoningDialect::AnthropicSigned,
            supports_stream_options: false,
        };
        Self {
            id: "anthropic".to_string(),
            config,
            client,
            capabilities,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    fn endpoint(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if base.ends_with("/messages") {
            base.to_string()
        } else {
            format!("{base}/messages")
        }
    }

    fn build_body(&self, req: &ProviderRequest) -> Value {
        let mut body = Map::new();
        body.insert("model".to_string(), json!(req.model));
        body.insert(
            "max_tokens".to_string(),
            json!(req.max_tokens.unwrap_or(self.config.max_tokens)),
        );
        body.insert("stream".to_string(), json!(true));

        let system = system_text(req);
        let cache_breakpoint = self.config.cache_control && req.prompt_cache;
        if !system.trim().is_empty() {
            let mut block = Map::new();
            block.insert("type".to_string(), json!("text"));
            block.insert("text".to_string(), json!(system));
            if cache_breakpoint {
                block.insert("cache_control".to_string(), json!({"type": "ephemeral"}));
            }
            body.insert("system".to_string(), json!([block]));
        }
        if self.config.native_compaction && req.native_compaction {
            body.insert(
                "context_management".to_string(),
                json!({"edits": [{"type": "compact_20260112"}]}),
            );
        }

        if self.config.thinking_budget > 0 {
            body.insert(
                "thinking".to_string(),
                json!({"type": "enabled", "budget_tokens": self.config.thinking_budget}),
            );
        }

        if !req.tools.is_empty() {
            let last = req.tools.len() - 1;
            let tools: Vec<Value> = req
                .tools
                .iter()
                .enumerate()
                .map(|(index, tool)| {
                    let mut value = json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    });
                    // One breakpoint on the last tool caches the whole
                    // immutable tool schema prefix for the epoch.
                    if cache_breakpoint && index == last {
                        value["cache_control"] = json!({"type": "ephemeral"});
                    }
                    value
                })
                .collect();
            body.insert("tools".to_string(), Value::Array(tools));
        }

        let mut messages: Vec<Value> = Vec::new();
        for message in &req.messages {
            render_message(message, self.config.echo_thinking, &mut messages);
        }
        body.insert("messages".to_string(), Value::Array(messages));
        Value::Object(body)
    }
}

#[async_trait::async_trait]
impl LlmProvider for AnthropicProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    async fn stream(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        #[cfg(feature = "lts")]
        {
            return self.stream_sse(req).await;
        }
        #[cfg(not(feature = "lts"))]
        {
            if std::env::var("TRINE_SSE_BACKEND").as_deref() == Ok("rust") {
                return self.stream_sse(req).await;
            }
            self.stream_colo(req).await
        }
    }
}

impl AnthropicProvider {
    async fn stream_sse(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        let body = self.build_body(&req);
        let mut builder = self
            .client
            .post(self.endpoint())
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("anthropic-version", &self.config.api_version)
            .json(&body);
        if let Some(key) = self.config.api_key.as_deref() {
            builder = builder.header("x-api-key", key);
        }
        let mut beta = self.config.beta.clone().unwrap_or_default();
        if self.config.native_compaction && req.native_compaction {
            const COMPACTION_BETA: &str = "context-management-2025-06-27";
            if !beta.contains(COMPACTION_BETA) {
                if !beta.is_empty() {
                    beta.push(',');
                }
                beta.push_str(COMPACTION_BETA);
            }
        }
        if !beta.is_empty() {
            builder = builder.header("anthropic-beta", beta);
        }
        let resp = builder.send().await.map_err(|e| {
            ProviderError::new(
                ProviderErrorKind::TransportBroken,
                format!("request to anthropic failed: {e}"),
            )
        })?;

        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            return Err(classify_http(status.as_u16(), &headers, &text));
        }

        let state = AnthropicStream {
            bytes: resp.bytes_stream().boxed(),
            decoder: SseDecoder::new(),
            pending: VecDeque::new(),
            blocks: BTreeMap::new(),
            usage: Usage::default(),
            stop_reason: None,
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
                                "anthropic SSE idle timeout: no chunk for {:?}",
                                st.watchdog.idle_timeout()
                            ),
                        )
                        .with_watchdog(WatchdogKind::Idle),
                    ),
                    ChunkOutcome::NoProgress => st.fail(
                        ProviderError::new(
                            ProviderErrorKind::TransportBroken,
                            format!(
                                "anthropic SSE no-progress watchdog: stream alive but no model progress for {:?}",
                                st.watchdog.progress_timeout()
                            ),
                        )
                        .with_watchdog(WatchdogKind::NoProgress),
                    ),
                    ChunkOutcome::Error(message) => st.fail(ProviderError::new(
                        ProviderErrorKind::TransportBroken,
                        format!("anthropic SSE transport error: {message}"),
                    )),
                }
            }
        });
        Ok(Box::pin(events))
    }
}

impl AnthropicProvider {
    #[cfg(not(feature = "lts"))]
    async fn stream_colo(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        // The shared C core owns the Anthropic SSE dialect (text, thinking,
        // signatures, tool_use, usage). This side feeds the parsed deltas back
        // into AnthropicStream, which keeps the final message assembly.
        let body = self.build_body(&req);
        let mut beta = self.config.beta.clone().unwrap_or_default();
        if self.config.native_compaction && req.native_compaction {
            const COMPACTION_BETA: &str = "context-management-2025-06-27";
            if !beta.contains(COMPACTION_BETA) {
                if !beta.is_empty() {
                    beta.push(',');
                }
                beta.push_str(COMPACTION_BETA);
            }
        }
        let idle = self.config.idle_timeout;
        let progress = StreamWatchdog::new(idle).progress_timeout();
        let base_url = self.config.base_url.clone();
        let api_key = self.config.api_key.clone();
        let body_json = body.to_string();

        let (sender, mut receiver) = mpsc::unbounded_channel::<StreamEvent>();
        let http_error = std::sync::Arc::new(AtomicBool::new(false));
        let bridge_flag = http_error.clone();
        tokio::task::spawn_blocking(move || {
            let c = |value: &str| CString::new(value.as_bytes()).unwrap_or_default();
            let base = c(&base_url);
            let api_key = api_key.as_deref().map(c);
            let body = c(&body_json);
            let beta = (!beta.is_empty()).then(|| c(&beta));
            let request = colo_core_sys::AnthropicRequest {
                base_url: base.as_ptr(),
                api_key: api_key
                    .as_ref()
                    .map(|value| value.as_ptr())
                    .unwrap_or(std::ptr::null()),
                body_json: body.as_ptr(),
                beta: beta
                    .as_ref()
                    .map(|value| value.as_ptr())
                    .unwrap_or(std::ptr::null()),
                idle_timeout_ms: idle.as_millis().min(u32::MAX as u128) as u32,
                progress_timeout_ms: progress.as_millis().min(u32::MAX as u128) as u32,
            };
            let bridge = AnthropicBridge {
                sender: sender.clone(),
                state: Mutex::new(AnthropicBridgeState {
                    stream: anthropic_bridge_state(idle),
                    next_index: 0,
                    text_index: None,
                    thinking_index: None,
                }),
                http_error: bridge_flag,
            };
            let callbacks = colo_core_sys::LlmCallbacks {
                on_text: Some(anthro_on_text),
                on_reasoning: Some(anthro_on_reasoning),
                on_tool_call: Some(anthro_on_tool_call),
                on_usage: Some(anthro_on_usage),
                on_signature: Some(anthro_on_signature),
                on_finish: Some(anthro_on_finish),
                on_error: Some(anthro_on_error),
                should_cancel: Some(anthro_should_cancel),
                userdata: (&bridge as *const AnthropicBridge).cast_mut().cast(),
            };
            let _ = colo_core_sys::llm_anthropic_stream(&request, &callbacks);
            let events: Vec<StreamEvent> = {
                let mut state = bridge
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.stream.finalize();
                state.stream.pending.drain(..).collect()
            };
            for event in events {
                let _ = sender.send(event);
            }
        });
        match receiver.recv().await {
            Some(StreamEvent::Error(error)) if http_error.load(Ordering::SeqCst) => Err(error),
            Some(event) => {
                let rest = stream::unfold(receiver, |mut receiver| async move {
                    receiver.recv().await.map(|event| (event, receiver))
                });
                Ok(Box::pin(stream::once(async move { event }).chain(rest)))
            }
            None => Ok(Box::pin(stream::empty())),
        }
    }
}

enum PartialBlock {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        partial_json: String,
    },
}

struct AnthropicStream {
    bytes: BoxStream<'static, Result<Bytes, reqwest::Error>>,
    decoder: SseDecoder,
    pending: VecDeque<StreamEvent>,
    blocks: BTreeMap<u32, PartialBlock>,
    usage: Usage,
    stop_reason: Option<String>,
    finished: bool,
    finalized: bool,
    watchdog: StreamWatchdog,
}

impl AnthropicStream {
    #[cfg(test)]
    fn test_state() -> Self {
        Self {
            bytes: stream::empty().boxed(),
            decoder: SseDecoder::new(),
            pending: VecDeque::new(),
            blocks: BTreeMap::new(),
            usage: Usage::default(),
            stop_reason: None,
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
            self.handle_event(&event);
        }
    }

    fn handle_event(&mut self, event: &SseEvent) {
        let data = event.data.trim();
        if data.is_empty() || data == "[DONE]" {
            if data == "[DONE]" {
                self.finalize();
            }
            return;
        }
        let Ok(payload) = serde_json::from_str::<Value>(data) else {
            return;
        };
        let name = event
            .event
            .clone()
            .or_else(|| {
                payload
                    .get("type")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();

        if matches!(
            name.as_str(),
            "message_start"
                | "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "message_delta"
                | "message_stop"
                | "error"
        ) {
            self.watchdog.progress();
        }
        match name.as_str() {
            "message_start" => self.on_message_start(&payload),
            "content_block_start" => self.on_block_start(&payload),
            "content_block_delta" => self.on_block_delta(&payload),
            "content_block_stop" => {}
            "message_delta" => self.on_message_delta(&payload),
            "message_stop" => self.finalize(),
            "ping" => {}
            "error" => {
                let error = payload.get("error").unwrap_or(&payload);
                self.fail(stream_error(error));
            }
            _ => {}
        }
    }

    fn on_message_start(&mut self, payload: &Value) {
        if let Some(usage) = payload.pointer("/message/usage") {
            let input = usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_write = usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read = usage
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            // Normalize to total prompt tokens like the other providers so
            // uncached = total - cache_read - cache_write is consistent.
            self.usage.input_tokens = input + cache_write + cache_read;
            self.usage.cached_input_tokens = cache_read;
            self.usage.cache_write_tokens = cache_write;
            self.usage.output_tokens = output;
            self.pending
                .push_back(StreamEvent::Usage(self.usage.clone()));
        }
    }

    fn on_block_start(&mut self, payload: &Value) {
        let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let Some(block) = payload.get("content_block") else {
            return;
        };
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.blocks.insert(index, PartialBlock::Text(text));
            }
            "thinking" => {
                let text = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.blocks.insert(
                    index,
                    PartialBlock::Thinking {
                        text,
                        signature: None,
                    },
                );
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.blocks.insert(
                    index,
                    PartialBlock::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        partial_json: String::new(),
                    },
                );
                self.pending.push_back(StreamEvent::ToolCallDelta {
                    index,
                    id: Some(id),
                    name: Some(name),
                    arguments_delta: String::new(),
                });
            }
            _ => {}
        }
    }

    fn on_block_delta(&mut self, payload: &Value) {
        let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let Some(delta) = payload.get("delta") else {
            return;
        };
        match delta.get("type").and_then(Value::as_str).unwrap_or("") {
            "text_delta" => {
                let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                if let Some(PartialBlock::Text(buffer)) = self.blocks.get_mut(&index) {
                    buffer.push_str(text);
                }
                if !text.is_empty() {
                    self.pending
                        .push_back(StreamEvent::TextDelta(text.to_string()));
                }
            }
            "thinking_delta" => {
                let text = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                if let Some(PartialBlock::Thinking { text: buffer, .. }) =
                    self.blocks.get_mut(&index)
                {
                    buffer.push_str(text);
                }
                if !text.is_empty() {
                    self.pending
                        .push_back(StreamEvent::ThinkingDelta(text.to_string()));
                }
            }
            "signature_delta" => {
                let signature = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                if let Some(PartialBlock::Thinking {
                    signature: buffer, ..
                }) = self.blocks.get_mut(&index)
                {
                    buffer.get_or_insert_with(String::new).push_str(signature);
                }
            }
            "input_json_delta" => {
                let partial = delta
                    .get("partial_json")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(PartialBlock::ToolUse { partial_json, .. }) =
                    self.blocks.get_mut(&index)
                {
                    partial_json.push_str(partial);
                }
                self.pending.push_back(StreamEvent::ToolCallDelta {
                    index,
                    id: None,
                    name: None,
                    arguments_delta: partial.to_string(),
                });
            }
            _ => {}
        }
    }

    fn on_message_delta(&mut self, payload: &Value) {
        if let Some(reason) = payload
            .pointer("/delta/stop_reason")
            .and_then(Value::as_str)
        {
            self.stop_reason = Some(reason.to_string());
        }
        if let Some(output) = payload
            .pointer("/usage/output_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.output_tokens = output;
            self.pending
                .push_back(StreamEvent::Usage(self.usage.clone()));
        }
    }

    fn finalize(&mut self) {
        if self.finalized {
            self.finished = true;
            return;
        }
        self.finalized = true;
        self.finished = true;

        let blocks = std::mem::take(&mut self.blocks);
        let mut content = Vec::new();
        let mut calls: Vec<ToolCall> = Vec::new();
        for (index, block) in blocks {
            match block {
                PartialBlock::Text(text) => {
                    if !text.is_empty() {
                        content.push(ContentBlock::Text { text });
                    }
                }
                PartialBlock::Thinking { text, signature } => {
                    content.push(ContentBlock::Thinking { text, signature });
                }
                PartialBlock::ToolUse {
                    id,
                    name,
                    partial_json,
                } => {
                    let raw = partial_json.trim().to_string();
                    let (arguments, raw_arguments) = if raw.is_empty() {
                        (json!({}), None)
                    } else {
                        match serde_json::from_str::<Value>(&raw) {
                            Ok(value) => (value, Some(raw)),
                            Err(_) => (Value::Null, Some(raw)),
                        }
                    };
                    let id = if id.is_empty() {
                        format!("call_{index}")
                    } else {
                        id
                    };
                    calls.push(ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        raw_arguments: raw_arguments.clone(),
                        thought_signature: None,
                    });
                    content.push(ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        raw_arguments,
                        thought_signature: None,
                    });
                }
            }
        }

        // max_tokens wins over partial tool_use: the completion gate keeps
        // complete leading calls and drops the truncated tail.
        let stop_reason = if self.stop_reason.as_deref() == Some("max_tokens") {
            StopReason::MaxTokens
        } else if !calls.is_empty() || self.stop_reason.as_deref() == Some("tool_use") {
            StopReason::ToolCalls
        } else {
            StopReason::EndTurn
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

fn render_message(message: &Message, echo_thinking: bool, out: &mut Vec<Value>) {
    match message.role {
        Role::System => {}
        Role::User => {
            let text = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            out.push(json!({"role": "user", "content": [{"type": "text", "text": text}]}));
        }
        Role::Assistant => {
            let mut blocks: Vec<Value> = Vec::new();
            for block in &message.content {
                match block {
                    ContentBlock::Thinking { text, signature } => {
                        if !echo_thinking {
                            continue;
                        }
                        let mut value = json!({"type": "thinking", "thinking": text});
                        if let Some(signature) = signature {
                            value["signature"] = json!(signature);
                        }
                        blocks.push(value);
                    }
                    ContentBlock::Text { text } => {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        ..
                    } => {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": if arguments.is_object() { arguments.clone() } else { json!({}) },
                        }));
                    }
                    ContentBlock::ToolResult { .. } => {}
                }
            }
            if !blocks.is_empty() {
                out.push(json!({"role": "assistant", "content": blocks}));
            }
        }
        Role::Tool => {
            let blocks: Vec<Value> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        is_error,
                        ..
                    } => {
                        let mut value = json!({
                            "type": "tool_result",
                            "tool_use_id": tool_call_id,
                            "content": content,
                        });
                        if *is_error {
                            value["is_error"] = json!(true);
                        }
                        Some(value)
                    }
                    _ => None,
                })
                .collect();
            if !blocks.is_empty() {
                out.push(json!({"role": "user", "content": blocks}));
            }
        }
    }
}

pub fn classify_http(status: u16, headers: &HeaderMap, body: &str) -> ProviderError {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let error = value.get("error").unwrap_or(&value);
    let error_type = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| body.chars().take(300).collect::<String>());

    let should_retry = headers
        .get("x-should-retry")
        .and_then(|value| value.to_str().ok())
        .map(|value| !value.trim().eq_ignore_ascii_case("false"));

    let kind = match status {
        401 | 403 => ProviderErrorKind::AuthFailed,
        413 => ProviderErrorKind::ContextOverflow,
        400 | 404 | 405 | 409 | 422 => {
            if is_context_overflow_text(&message) {
                ProviderErrorKind::ContextOverflow
            } else {
                ProviderErrorKind::InvalidRequest
            }
        }
        429 => {
            if should_retry == Some(false) {
                ProviderErrorKind::QuotaExhausted
            } else {
                ProviderErrorKind::RateLimited
            }
        }
        529 => ProviderErrorKind::Overloaded,
        500..=599 => ProviderErrorKind::Overloaded,
        _ => ProviderErrorKind::TransportBroken,
    };
    let mut failure = ProviderError::new(
        kind,
        format!("HTTP {status} {error_type}: {message}")
            .trim_end_matches(": ")
            .to_string(),
    );
    failure.retry_after = parse_retry_after(headers);
    failure
}

fn stream_error(error: &Value) -> ProviderError {
    let error_type = error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("api_error");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("anthropic stream error")
        .to_string();
    let kind = match error_type {
        "overloaded_error" | "api_error" | "timeout_error" => ProviderErrorKind::Overloaded,
        "rate_limit_error" => ProviderErrorKind::RateLimited,
        "authentication_error" | "permission_error" => ProviderErrorKind::AuthFailed,
        "invalid_request_error" => ProviderErrorKind::InvalidRequest,
        _ => ProviderErrorKind::TransportBroken,
    };
    ProviderError::new(kind, format!("{error_type}: {message}"))
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    value.parse::<f64>().ok().map(Duration::from_secs_f64)
}

// ---- bridge from the C Anthropic stream back into AnthropicStream ----

#[cfg(not(feature = "lts"))]
struct AnthropicBridge {
    sender: mpsc::UnboundedSender<StreamEvent>,
    state: Mutex<AnthropicBridgeState>,
    http_error: std::sync::Arc<AtomicBool>,
}

#[cfg(not(feature = "lts"))]
struct AnthropicBridgeState {
    stream: AnthropicStream,
    next_index: u32,
    text_index: Option<u32>,
    thinking_index: Option<u32>,
}

#[cfg(not(feature = "lts"))]
fn anthropic_bridge_state(idle: Duration) -> AnthropicStream {
    AnthropicStream {
        bytes: stream::empty().boxed(),
        decoder: SseDecoder::new(),
        pending: VecDeque::new(),
        blocks: BTreeMap::new(),
        usage: Usage::default(),
        stop_reason: None,
        finished: false,
        finalized: false,
        watchdog: StreamWatchdog::new(idle),
    }
}

#[cfg(not(feature = "lts"))]
fn feed_anthropic(
    state: &mut AnthropicBridgeState,
    sender: &mpsc::UnboundedSender<StreamEvent>,
    event: &str,
    payload: Value,
) {
    state.stream.handle_event(&SseEvent {
        event: Some(event.to_string()),
        data: payload.to_string(),
    });
    while let Some(event) = state.stream.pending.pop_front() {
        let _ = sender.send(event);
    }
}

#[cfg(not(feature = "lts"))]
fn ensure_anthro_block(
    state: &mut AnthropicBridgeState,
    sender: &mpsc::UnboundedSender<StreamEvent>,
    kind: &str,
) -> u32 {
    let existing = if kind == "text" {
        state.text_index
    } else {
        state.thinking_index
    };
    if let Some(index) = existing {
        return index;
    }
    let index = state.next_index;
    state.next_index += 1;
    if kind == "text" {
        state.text_index = Some(index);
        feed_anthropic(
            state,
            sender,
            "content_block_start",
            json!({"type": "content_block_start", "index": index,
                   "content_block": {"type": "text", "text": ""}}),
        );
    } else {
        state.thinking_index = Some(index);
        feed_anthropic(
            state,
            sender,
            "content_block_start",
            json!({"type": "content_block_start", "index": index,
                   "content_block": {"type": "thinking", "thinking": ""}}),
        );
    }
    index
}

#[cfg(not(feature = "lts"))]
fn anthro_userdata<'a>(userdata: *mut c_void) -> &'a AnthropicBridge {
    unsafe { &*(userdata as *const AnthropicBridge) }
}

#[cfg(not(feature = "lts"))]
fn c_text(pointer: *const c_char, len: usize) -> String {
    if pointer.is_null() {
        return String::new();
    }
    String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), len) })
        .into_owned()
}

#[cfg(not(feature = "lts"))]
fn c_owned(pointer: *const c_char) -> Option<String> {
    (!pointer.is_null()).then(|| {
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    })
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn anthro_on_text(delta: *const c_char, len: usize, userdata: *mut c_void) {
    let bridge = anthro_userdata(userdata);
    let text = c_text(delta, len);
    let mut state = bridge
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let index = ensure_anthro_block(&mut state, &bridge.sender, "text");
    feed_anthropic(
        &mut state,
        &bridge.sender,
        "content_block_delta",
        json!({"type": "content_block_delta", "index": index,
               "delta": {"type": "text_delta", "text": text}}),
    );
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn anthro_on_reasoning(delta: *const c_char, len: usize, userdata: *mut c_void) {
    let bridge = anthro_userdata(userdata);
    let text = c_text(delta, len);
    let mut state = bridge
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let index = ensure_anthro_block(&mut state, &bridge.sender, "thinking");
    feed_anthropic(
        &mut state,
        &bridge.sender,
        "content_block_delta",
        json!({"type": "content_block_delta", "index": index,
               "delta": {"type": "thinking_delta", "thinking": text}}),
    );
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn anthro_on_signature(signature: *const c_char, userdata: *mut c_void) {
    let bridge = anthro_userdata(userdata);
    let signature = c_owned(signature).unwrap_or_default();
    let mut state = bridge
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let index = ensure_anthro_block(&mut state, &bridge.sender, "thinking");
    feed_anthropic(
        &mut state,
        &bridge.sender,
        "content_block_delta",
        json!({"type": "content_block_delta", "index": index,
               "delta": {"type": "signature_delta", "signature": signature}}),
    );
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn anthro_on_tool_call(
    index: u32,
    id: *const c_char,
    name: *const c_char,
    arguments: *const c_char,
    len: usize,
    _signature: *const c_char,
    userdata: *mut c_void,
) {
    let bridge = anthro_userdata(userdata);
    let id = c_owned(id);
    let name = c_owned(name);
    let arguments = c_text(arguments, len);
    // Synthetic indices never collide with tool_use blocks.
    let block = 1_000 + index;
    let mut state = bridge
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if id.is_some() || name.is_some() {
        feed_anthropic(
            &mut state,
            &bridge.sender,
            "content_block_start",
            json!({"type": "content_block_start", "index": block,
                   "content_block": {"type": "tool_use", "id": id.unwrap_or_default(),
                                     "name": name.unwrap_or_default(), "input": {}}}),
        );
    }
    if !arguments.is_empty() {
        feed_anthropic(
            &mut state,
            &bridge.sender,
            "content_block_delta",
            json!({"type": "content_block_delta", "index": block,
                   "delta": {"type": "input_json_delta", "partial_json": arguments}}),
        );
    }
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn anthro_on_usage(
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    _reasoning: u64,
    userdata: *mut c_void,
) {
    let bridge = anthro_userdata(userdata);
    let mut state = bridge
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if input > 0 {
        feed_anthropic(
            &mut state,
            &bridge.sender,
            "message_start",
            json!({"type": "message_start", "message": {"usage": {
                "input_tokens": input,
                "cache_creation_input_tokens": cache_write,
                "cache_read_input_tokens": cached,
                "output_tokens": output,
            }}}),
        );
    } else if output > 0 {
        feed_anthropic(
            &mut state,
            &bridge.sender,
            "message_delta",
            json!({"type": "message_delta", "delta": {}, "usage": {"output_tokens": output}}),
        );
    }
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn anthro_on_finish(reason: *const c_char, userdata: *mut c_void) {
    let bridge = anthro_userdata(userdata);
    let reason = c_owned(reason).unwrap_or_default();
    let mut state = bridge
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    feed_anthropic(
        &mut state,
        &bridge.sender,
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": reason}}),
    );
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn anthro_on_error(
    kind: c_int,
    _retryable: c_int,
    watchdog: c_int,
    stage: c_int,
    retry_after_ms: c_int,
    message: *const c_char,
    userdata: *mut c_void,
) {
    let bridge = anthro_userdata(userdata);
    let message = c_owned(message).unwrap_or_else(|| "provider error".to_string());
    let mut error = ProviderError::new(anthropic_error_kind(kind), message);
    if watchdog == 1 {
        error = error.with_watchdog(crate::core::types::WatchdogKind::Idle);
    } else if watchdog == 2 {
        error = error.with_watchdog(crate::core::types::WatchdogKind::NoProgress);
    }
    if retry_after_ms > 0 {
        error.retry_after = Some(Duration::from_millis(retry_after_ms as u64));
    }
    if stage == 1 {
        bridge.http_error.store(true, Ordering::SeqCst);
    }
    let mut state = bridge
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    state.stream.fail(error);
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn anthro_should_cancel(userdata: *mut c_void) -> c_int {
    let bridge = anthro_userdata(userdata);
    c_int::from(bridge.sender.is_closed())
}

/// Map `LlmErrorKind` numbers from `llm.h` onto trine's provider errors.
#[cfg(not(feature = "lts"))]
fn anthropic_error_kind(kind: c_int) -> ProviderErrorKind {
    match kind {
        3 => ProviderErrorKind::AuthFailed,
        4 => ProviderErrorKind::QuotaExhausted,
        6 | 7 => ProviderErrorKind::ContextOverflow,
        10 => ProviderErrorKind::RateLimited,
        11 => ProviderErrorKind::Overloaded,
        12 => ProviderErrorKind::TransportBroken,
        _ => ProviderErrorKind::InvalidRequest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, payload: Value) -> SseEvent {
        SseEvent {
            event: Some(name.to_string()),
            data: payload.to_string(),
        }
    }

    fn done_message(state: AnthropicStream) -> Message {
        state
            .pending
            .iter()
            .find_map(|event| match event {
                StreamEvent::Done { message, .. } => Some(message.clone()),
                _ => None,
            })
            .expect("done message")
    }

    #[test]
    fn signature_delta_is_glued_into_thinking_block() {
        let mut state = AnthropicStream::test_state();
        state.handle_event(&event(
            "message_start",
            json!({"message": {"usage": {"input_tokens": 11, "cache_read_input_tokens": 7}}}),
        ));
        state.handle_event(&event(
            "content_block_start",
            json!({"index": 0, "content_block": {"type": "thinking"}}),
        ));
        state.handle_event(&event(
            "content_block_delta",
            json!({"index": 0, "delta": {"type": "thinking_delta", "thinking": "hmm"}}),
        ));
        state.handle_event(&event(
            "content_block_delta",
            json!({"index": 0, "delta": {"type": "signature_delta", "signature": "sig-"}}),
        ));
        state.handle_event(&event(
            "content_block_delta",
            json!({"index": 0, "delta": {"type": "signature_delta", "signature": "abc"}}),
        ));
        state.handle_event(&event(
            "message_delta",
            json!({"delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        ));
        state.handle_event(&event("message_stop", json!({})));

        let message = done_message(state);
        match &message.content[0] {
            ContentBlock::Thinking { text, signature } => {
                assert_eq!(text, "hmm");
                assert_eq!(signature.as_deref(), Some("sig-abc"));
            }
            other => panic!("expected thinking block, got {other:?}"),
        }
    }

    #[test]
    fn input_json_delta_builds_tool_use() {
        let mut state = AnthropicStream::test_state();
        state.handle_event(&event("message_start", json!({"message": {"usage": {}}})));
        state.handle_event(&event(
            "content_block_start",
            json!({"index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read"}}),
        ));
        state.handle_event(&event(
            "content_block_delta",
            json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}}),
        ));
        state.handle_event(&event(
            "content_block_delta",
            json!({"index": 0, "delta": {"type": "input_json_delta", "partial_json": "\"a.txt\"}"}}),
        ));
        state.handle_event(&event(
            "message_delta",
            json!({"delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 3}}),
        ));
        state.handle_event(&event("message_stop", json!({})));

        let message = done_message(state);
        let calls = message.tool_calls.expect("tool call");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "toolu_1");
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].arguments, json!({"path": "a.txt"}));
    }

    #[test]
    fn error_event_after_http_200_is_surfaced() {
        let mut state = AnthropicStream::test_state();
        state.handle_event(&event("message_start", json!({"message": {"usage": {}}})));
        state.handle_event(&event(
            "error",
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
        ));
        let error = state
            .pending
            .iter()
            .find_map(|event| match event {
                StreamEvent::Error(error) => Some(error.clone()),
                _ => None,
            })
            .expect("stream error");
        assert_eq!(error.kind, ProviderErrorKind::Overloaded);
    }

    #[test]
    fn x_should_retry_false_is_not_rate_limited() {
        let mut headers = HeaderMap::new();
        headers.insert("x-should-retry", "false".parse().unwrap());
        let error = classify_http(
            429,
            &headers,
            r#"{"error":{"type":"rate_limit_error","message":"quota"}}"#,
        );
        assert_eq!(error.kind, ProviderErrorKind::QuotaExhausted);
        assert_eq!(error.retry_after, None);
    }

    #[test]
    fn past_thinking_is_not_echoed_by_default() {
        let provider = AnthropicProvider::new("http://unused", None);
        let assistant = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    text: "old".to_string(),
                    signature: Some("sig".to_string()),
                },
                ContentBlock::Text {
                    text: "hi".to_string(),
                },
            ],
            tool_calls: None,
        };
        let body = provider.build_body(&ProviderRequest::new("claude", "sys", vec![assistant]));
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert!(
            blocks.iter().all(|b| b["type"] != json!("thinking")),
            "stateless must not echo past thinking: {blocks:?}"
        );
        assert_eq!(
            body["system"][0]["cache_control"]["type"],
            json!("ephemeral")
        );
    }

    #[test]
    fn cache_breakpoints_follow_the_warmer_and_tools_are_pinned() {
        let provider = AnthropicProvider::new("http://unused", None);
        let tools = vec![
            crate::core::types::ToolDefinition {
                name: "read".into(),
                description: "read".into(),
                parameters: json!({"type": "object"}),
            },
            crate::core::types::ToolDefinition {
                name: "bash".into(),
                description: "bash".into(),
                parameters: json!({"type": "object"}),
            },
        ];
        let request = ProviderRequest::new("claude", "sys", vec![])
            .with_tools(tools)
            .with_prompt_cache(false);
        let body = provider.build_body(&request);
        assert!(
            body["system"][0].get("cache_control").is_none(),
            "no breakpoint when the warmer says the cache is not worth it"
        );
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool.get("cache_control").is_none())
        );
        let cached = provider.build_body(
            &ProviderRequest::new("claude", "sys", vec![]).with_tools(vec![
                crate::core::types::ToolDefinition {
                    name: "read".into(),
                    description: "read".into(),
                    parameters: json!({"type": "object"}),
                },
            ]),
        );
        assert_eq!(
            cached["tools"][0]["cache_control"]["type"],
            json!("ephemeral"),
            "the last tool carries the breakpoint that caches the whole schema prefix"
        );
    }

    #[test]
    fn native_compaction_branch_adds_context_management_only_when_asked() {
        let provider = AnthropicProvider::new("http://unused", None);
        assert!(
            provider.capabilities().supports_native_compaction,
            "anthropic advertises native compaction"
        );
        let plain = provider.build_body(&ProviderRequest::new("claude", "sys", vec![]));
        assert!(plain.get("context_management").is_none());
        let native = provider.build_body(
            &ProviderRequest::new("claude", "sys", vec![]).with_native_compaction(true),
        );
        assert_eq!(
            native["context_management"]["edits"][0]["type"],
            json!("compact_20260112")
        );
    }
}
