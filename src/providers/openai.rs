use std::collections::{BTreeMap, VecDeque};
#[cfg(not(feature = "lts"))]
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
#[cfg(not(feature = "lts"))]
use std::sync::Mutex;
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

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone)]
pub struct OpenAiConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub max_context_tokens: usize,
    pub idle_timeout: Duration,
    pub connect_timeout: Duration,
    pub supports_stream_options: bool,
    pub supports_native_tools: bool,
    pub supports_prompt_cache: bool,
    pub reasoning_dialect: ReasoningDialect,
    pub echo_reasoning_content: bool,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u32>,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: None,
            max_context_tokens: 128_000,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            supports_stream_options: true,
            supports_native_tools: true,
            supports_prompt_cache: true,
            reasoning_dialect: ReasoningDialect::None,
            echo_reasoning_content: false,
            rpm_limit: None,
            tpm_limit: None,
        }
    }
}

pub struct OpenAiProvider {
    id: String,
    config: OpenAiConfig,
    client: reqwest::Client,
    capabilities: ProviderCapabilities,
}

impl OpenAiProvider {
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        Self::with_config(OpenAiConfig {
            base_url: base_url.into(),
            api_key,
            ..OpenAiConfig::default()
        })
    }

    pub fn with_config(config: OpenAiConfig) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .build()
            .expect("failed to build reqwest client");
        let capabilities = ProviderCapabilities {
            max_context_tokens: config.max_context_tokens,
            rpm_limit: config.rpm_limit,
            tpm_limit: config.tpm_limit,
            is_local: crate::core::config::is_local_base_url(&config.base_url),
            supports_native_tools: config.supports_native_tools,
            supports_prompt_cache: config.supports_prompt_cache,
            supports_native_compaction: false,
            reasoning_dialect: config.reasoning_dialect,
            supports_stream_options: config.supports_stream_options,
        };
        Self {
            id: "openai-compat".to_string(),
            config,
            client,
            capabilities,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn config(&self) -> &OpenAiConfig {
        &self.config
    }

    fn endpoint(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    fn build_body(&self, req: &ProviderRequest) -> Value {
        let mut messages: Vec<Value> = Vec::new();
        if !req.system_prompt.trim().is_empty() {
            messages.push(json!({"role": "system", "content": req.system_prompt}));
        }
        for msg in &req.messages {
            messages.extend(render_message(
                msg,
                self.config.reasoning_dialect,
                self.config.echo_reasoning_content,
            ));
        }

        let mut body = Map::new();
        body.insert("model".to_string(), json!(req.model));
        body.insert("messages".to_string(), Value::Array(messages));
        body.insert("stream".to_string(), json!(true));
        if self.config.supports_stream_options {
            body.insert("stream_options".to_string(), json!({"include_usage": true}));
        }
        if let Some(t) = req.temperature {
            body.insert("temperature".to_string(), json!(t));
        }
        if let Some(num_ctx) = req.num_ctx {
            body.insert("options".to_string(), json!({"num_ctx": num_ctx}));
        }
        if let Some(max_tokens) = req.max_tokens {
            body.insert("max_tokens".to_string(), json!(max_tokens));
        }
        if let Some(key) = req.prompt_cache_key.as_deref()
            && !key.is_empty()
        {
            // Stable per-session key: keeps the provider's prefix cache warm
            // across steps and epochs.
            body.insert("prompt_cache_key".to_string(), json!(key));
        }
        if self.config.supports_native_tools && !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            body.insert("tools".to_string(), Value::Array(tools));
        }
        Value::Object(body)
    }
}

#[async_trait::async_trait]
impl LlmProvider for OpenAiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn is_local(&self) -> bool {
        crate::core::config::is_local_base_url(&self.config.base_url)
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
            // Migration switch: `TRINE_SSE_BACKEND=rust` keeps the old
            // pure-Rust SSE path while the C native client is validated.
            if std::env::var("TRINE_SSE_BACKEND").as_deref() == Ok("rust") {
                return self.stream_sse(req).await;
            }
            self.stream_colo(req).await
        }
    }
}

impl OpenAiProvider {
    #[cfg(not(feature = "lts"))]
    async fn stream_colo(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        // The C core owns the SSE transport and native tool-call parsing;
        // this side only assembles the final message with StreamState.
        let body = self.build_body(&req);
        let mut messages = body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if messages
            .first()
            .and_then(|message| message.get("role"))
            .and_then(Value::as_str)
            == Some("system")
        {
            // The C request carries the system prompt separately.
            messages.remove(0);
        }
        let messages_json = Value::Array(messages).to_string();
        let tools_json = body.get("tools").map(Value::to_string);
        let idle = self.config.idle_timeout;
        let progress = StreamWatchdog::new(idle).progress_timeout();
        let base_url = self.config.base_url.clone();
        let api_key = self.config.api_key.clone();
        let model = req.model.clone();
        let system_prompt = req.system_prompt.clone();
        let prompt_cache_key = req.prompt_cache_key.clone();
        let max_tokens = req.max_tokens.map(|value| value as c_int).unwrap_or(0);
        let temperature = req.temperature.map(f64::from);
        let stream_options = self.config.supports_stream_options;

        let (sender, mut receiver) = mpsc::unbounded_channel::<StreamEvent>();
        let http_error = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bridge_flag = http_error.clone();
        tokio::task::spawn_blocking(move || {
            let c = |value: &str| CString::new(value.as_bytes()).unwrap_or_default();
            let base = c(&base_url);
            let model = c(&model);
            let system = c(&system_prompt);
            let messages = c(&messages_json);
            let api_key = api_key.as_deref().map(c);
            let tools = tools_json.as_deref().map(c);
            let cache = prompt_cache_key.as_deref().map(c);
            let request = colo_core_sys::LlmRequest {
                base_url: base.as_ptr(),
                api_key: api_key
                    .as_ref()
                    .map(|value| value.as_ptr())
                    .unwrap_or(std::ptr::null()),
                model: model.as_ptr(),
                system_prompt: system.as_ptr(),
                messages_json: messages.as_ptr(),
                tools_json: tools
                    .as_ref()
                    .map(|value| value.as_ptr())
                    .unwrap_or(std::ptr::null()),
                prompt_cache_key: cache
                    .as_ref()
                    .map(|value| value.as_ptr())
                    .unwrap_or(std::ptr::null()),
                max_tokens,
                has_temperature: c_int::from(temperature.is_some()),
                temperature: temperature.unwrap_or(0.0),
                stream_options: c_int::from(stream_options),
                idle_timeout_ms: idle.as_millis().min(u32::MAX as u128) as u32,
                progress_timeout_ms: progress.as_millis().min(u32::MAX as u128) as u32,
            };
            let bridge = ColoBridge {
                sender: sender.clone(),
                state: Mutex::new(bridge_state(idle)),
                http_error: bridge_flag,
            };
            let callbacks = colo_core_sys::LlmCallbacks {
                on_text: Some(colo_on_text),
                on_reasoning: Some(colo_on_reasoning),
                on_tool_call: Some(colo_on_tool_call),
                on_usage: Some(colo_on_usage),
                on_signature: None,
                on_finish: Some(colo_on_finish),
                on_error: Some(colo_on_error),
                should_cancel: Some(colo_should_cancel),
                userdata: (&bridge as *const ColoBridge).cast_mut().cast(),
            };
            let _ = colo_core_sys::llm_openai_stream(&request, &callbacks);
            let events: Vec<StreamEvent> = {
                let mut state = bridge
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                state.finalize();
                state.pending.drain(..).collect()
            };
            for event in events {
                let _ = sender.send(event);
            }
        });
        // Wait for the first event: an HTTP status error becomes `Err` here
        // (so provider failover still works), everything else stays a
        // stream event.
        match receiver.recv().await {
            Some(StreamEvent::Error(error))
                if http_error.load(std::sync::atomic::Ordering::SeqCst) =>
            {
                Err(error)
            }
            Some(event) => {
                let rest = stream::unfold(receiver, |mut receiver| async move {
                    receiver.recv().await.map(|event| (event, receiver))
                });
                Ok(Box::pin(stream::once(async move { event }).chain(rest)))
            }
            None => Ok(Box::pin(stream::empty())),
        }
    }

    async fn stream_sse(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        let body = self.build_body(&req);
        let mut builder = self
            .client
            .post(self.endpoint())
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&body);
        if let Some(key) = self.config.api_key.as_deref() {
            builder = builder.bearer_auth(key);
        }
        let resp = builder.send().await.map_err(|e| {
            ProviderError::new(
                ProviderErrorKind::TransportBroken,
                format!("request to {} failed: {e}", self.endpoint()),
            )
        })?;

        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            return Err(classify_http(status.as_u16(), &headers, &text));
        }

        let state = StreamState {
            bytes: resp.bytes_stream().boxed(),
            decoder: SseDecoder::new(),
            pending: VecDeque::new(),
            text: String::new(),
            thinking: String::new(),
            usage: None,
            tool_calls: BTreeMap::new(),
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
                                "SSE idle timeout: no chunk for {:?}",
                                st.watchdog.idle_timeout()
                            ),
                        )
                        .with_watchdog(WatchdogKind::Idle),
                    ),
                    ChunkOutcome::NoProgress => st.fail(
                        ProviderError::new(
                            ProviderErrorKind::TransportBroken,
                            format!(
                                "SSE no-progress watchdog: stream alive but no model progress for {:?}",
                                st.watchdog.progress_timeout()
                            ),
                        )
                        .with_watchdog(WatchdogKind::NoProgress),
                    ),
                    ChunkOutcome::Error(message) => st.fail(ProviderError::new(
                        ProviderErrorKind::TransportBroken,
                        format!("SSE transport error: {message}"),
                    )),
                }
            }
        });
        Ok(Box::pin(events))
    }
}

struct StreamState {
    bytes: BoxStream<'static, Result<Bytes, reqwest::Error>>,
    decoder: SseDecoder,
    pending: VecDeque<StreamEvent>,
    text: String,
    thinking: String,
    usage: Option<Usage>,
    tool_calls: BTreeMap<u32, PartialToolCall>,
    finish_reason: Option<String>,
    finished: bool,
    finalized: bool,
    watchdog: StreamWatchdog,
}

struct PartialToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
    thought_signature: Option<String>,
}

impl StreamState {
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

        if let Some(err) = payload.get("error").filter(|v| !v.is_null()) {
            self.watchdog.progress();
            self.pending
                .push_back(StreamEvent::Error(payload_error(err)));
            self.finished = true;
            self.finalized = true;
            return;
        }

        let mut progressed = false;
        if let Some(usage) = payload.get("usage").filter(|v| !v.is_null()) {
            let usage = parse_usage(usage);
            self.usage = Some(usage.clone());
            self.pending.push_back(StreamEvent::Usage(usage));
            progressed = true;
        }

        let Some(choice) = payload.get("choices").and_then(|c| c.get(0)) else {
            if progressed {
                self.watchdog.progress();
            }
            return;
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(text) = delta.get("content").and_then(Value::as_str)
                && !text.is_empty()
            {
                self.text.push_str(text);
                self.pending
                    .push_back(StreamEvent::TextDelta(text.to_string()));
                progressed = true;
            }
            for key in ["reasoning_content", "reasoning"] {
                if let Some(text) = delta.get(key).and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.thinking.push_str(text);
                    self.pending
                        .push_back(StreamEvent::ThinkingDelta(text.to_string()));
                    progressed = true;
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                if !calls.is_empty() {
                    progressed = true;
                }
                for call in calls {
                    self.handle_tool_call_delta(call);
                }
            }
        }

        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
            progressed = true;
        }
        if progressed {
            self.watchdog.progress();
        }
    }

    fn handle_tool_call_delta(&mut self, delta: &Value) {
        let index = delta.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let id = delta
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let function = delta.get("function");
        let name = function
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let arguments = function
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("");

        self.pending.push_back(StreamEvent::ToolCallDelta {
            index,
            id: id.map(str::to_string),
            name: name.map(str::to_string),
            arguments_delta: arguments.to_string(),
        });

        let entry = self
            .tool_calls
            .entry(index)
            .or_insert_with(|| PartialToolCall {
                id: None,
                name: String::new(),
                arguments: String::new(),
                thought_signature: None,
            });
        if let Some(id) = id {
            entry.id = Some(id.to_string());
        }
        if let Some(name) = name
            && entry.name.is_empty()
        {
            entry.name = name.to_string();
        }
        entry.arguments.push_str(arguments);

        if entry.thought_signature.is_none()
            && let Some(signature) = delta
                .pointer("/extra_content/google/thought_signature")
                .or_else(|| delta.pointer("/extra_content/vertex/thought_signature"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            entry.thought_signature = Some(signature.to_string());
        }
    }

    fn finalize(&mut self) {
        if self.finalized {
            self.finished = true;
            return;
        }
        self.finalized = true;
        self.finished = true;

        let mut calls: Vec<ToolCall> = Vec::new();
        for (index, partial) in std::mem::take(&mut self.tool_calls) {
            let raw = partial.arguments.trim().to_string();
            let (arguments, raw_arguments) = if raw.is_empty() {
                (json!({}), None)
            } else {
                match serde_json::from_str::<Value>(&raw) {
                    Ok(value) => (value, Some(raw)),
                    Err(_) => (Value::Null, Some(raw)),
                }
            };
            calls.push(ToolCall {
                id: partial.id.unwrap_or_else(|| format!("call_{index}")),
                name: partial.name,
                arguments,
                raw_arguments,
                thought_signature: partial.thought_signature,
            });
        }

        // A length-truncated reply is never a clean tool-call turn: the
        // completion gate in the mode salvages complete leading calls and
        // drops/names any incomplete trailing block.
        let stop_reason = if self.finish_reason.as_deref() == Some("length") {
            StopReason::MaxTokens
        } else if !calls.is_empty() {
            StopReason::ToolCalls
        } else {
            StopReason::EndTurn
        };

        let mut content = Vec::new();
        if !self.thinking.is_empty() {
            content.push(ContentBlock::Thinking {
                text: std::mem::take(&mut self.thinking),
                signature: None,
            });
        }
        if !self.text.is_empty() {
            content.push(ContentBlock::Text {
                text: std::mem::take(&mut self.text),
            });
        }
        for call in &calls {
            content.push(ContentBlock::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                raw_arguments: call.raw_arguments.clone(),
                thought_signature: call.thought_signature.clone(),
            });
        }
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

/// Shared state between the blocking C stream and the Rust stream consumer.
#[cfg(not(feature = "lts"))]
struct ColoBridge {
    sender: mpsc::UnboundedSender<StreamEvent>,
    state: Mutex<StreamState>,
    http_error: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(not(feature = "lts"))]
fn bridge_state(idle: Duration) -> StreamState {
    StreamState {
        bytes: stream::empty::<Result<Bytes, reqwest::Error>>().boxed(),
        decoder: SseDecoder::new(),
        pending: VecDeque::new(),
        text: String::new(),
        thinking: String::new(),
        usage: None,
        tool_calls: BTreeMap::new(),
        finish_reason: None,
        finished: false,
        finalized: false,
        watchdog: StreamWatchdog::new(idle),
    }
}

/// # Safety
/// `userdata` must be the `ColoBridge` pointer passed to the C call.
#[cfg(not(feature = "lts"))]
unsafe fn bridge<'a>(userdata: *mut c_void) -> &'a ColoBridge {
    unsafe { &*(userdata as *const ColoBridge) }
}

#[cfg(not(feature = "lts"))]
unsafe fn text_of(pointer: *const c_char, len: usize) -> String {
    if pointer.is_null() {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), len) };
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(not(feature = "lts"))]
unsafe fn optional_text(pointer: *const c_char) -> Option<String> {
    (!pointer.is_null()).then(|| {
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    })
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn colo_on_text(delta: *const c_char, len: usize, userdata: *mut c_void) {
    let bridge = unsafe { bridge(userdata) };
    let text = unsafe { text_of(delta, len) };
    if let Ok(mut state) = bridge.state.lock() {
        state.text.push_str(&text);
    }
    let _ = bridge.sender.send(StreamEvent::TextDelta(text));
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn colo_on_reasoning(delta: *const c_char, len: usize, userdata: *mut c_void) {
    let bridge = unsafe { bridge(userdata) };
    let text = unsafe { text_of(delta, len) };
    if let Ok(mut state) = bridge.state.lock() {
        state.thinking.push_str(&text);
    }
    let _ = bridge.sender.send(StreamEvent::ThinkingDelta(text));
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn colo_on_tool_call(
    index: c_uint,
    id: *const c_char,
    name: *const c_char,
    arguments: *const c_char,
    len: usize,
    signature: *const c_char,
    userdata: *mut c_void,
) {
    let bridge = unsafe { bridge(userdata) };
    let arguments = unsafe { text_of(arguments, len) };
    let mut delta = Map::new();
    delta.insert("index".to_string(), json!(index));
    if let Some(id) = unsafe { optional_text(id) } {
        delta.insert("id".to_string(), json!(id));
    }
    let mut function = Map::new();
    if let Some(name) = unsafe { optional_text(name) } {
        function.insert("name".to_string(), json!(name));
    }
    function.insert("arguments".to_string(), json!(arguments));
    delta.insert("function".to_string(), Value::Object(function));
    if let Some(signature) = unsafe { optional_text(signature) } {
        delta.insert(
            "extra_content".to_string(),
            json!({"google": {"thought_signature": signature}}),
        );
    }
    let event = {
        let mut state = bridge
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.handle_tool_call_delta(&Value::Object(delta));
        state.pending.pop_back()
    };
    if let Some(event) = event {
        let _ = bridge.sender.send(event);
    }
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn colo_on_usage(
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    userdata: *mut c_void,
) {
    let bridge = unsafe { bridge(userdata) };
    let usage = parse_usage(&json!({
        "prompt_tokens": input,
        "completion_tokens": output,
        "prompt_tokens_details": {"cached_tokens": cached, "cache_write_tokens": cache_write},
        "completion_tokens_details": {"reasoning_tokens": reasoning},
    }));
    if let Ok(mut state) = bridge.state.lock() {
        state.usage = Some(usage.clone());
    }
    let _ = bridge.sender.send(StreamEvent::Usage(usage));
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn colo_on_finish(reason: *const c_char, userdata: *mut c_void) {
    let bridge = unsafe { bridge(userdata) };
    let reason = unsafe { optional_text(reason) };
    if let Ok(mut state) = bridge.state.lock() {
        state.finish_reason = reason;
    }
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn colo_on_error(
    kind: c_int,
    _retryable: c_int,
    watchdog: c_int,
    stage: c_int,
    retry_after_ms: c_int,
    message: *const c_char,
    userdata: *mut c_void,
) {
    let bridge = unsafe { bridge(userdata) };
    let message = unsafe { optional_text(message) }.unwrap_or_else(|| "provider error".to_string());
    let mut error = ProviderError::new(provider_kind(kind), message);
    if watchdog == 1 {
        error = error.with_watchdog(WatchdogKind::Idle);
    } else if watchdog == 2 {
        error = error.with_watchdog(WatchdogKind::NoProgress);
    }
    if retry_after_ms > 0 {
        error.retry_after = Some(Duration::from_millis(retry_after_ms as u64));
    }
    if stage == 1 {
        // HTTP status errors surface from `stream()` like the Rust path.
        bridge
            .http_error
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    if let Ok(mut state) = bridge.state.lock() {
        state.fail(error);
    }
}

#[cfg(not(feature = "lts"))]
unsafe extern "C" fn colo_should_cancel(userdata: *mut c_void) -> c_int {
    let bridge = unsafe { bridge(userdata) };
    c_int::from(bridge.sender.is_closed())
}

/// Map `LlmErrorKind` numbers from `llm.h` onto trine's provider errors.
#[cfg(not(feature = "lts"))]
fn provider_kind(kind: c_int) -> ProviderErrorKind {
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

fn render_message(msg: &Message, dialect: ReasoningDialect, echo_reasoning: bool) -> Vec<Value> {
    match msg.role {
        Role::System | Role::User => {
            let role = if msg.role == Role::System {
                "system"
            } else {
                "user"
            };
            vec![json!({"role": role, "content": blocks_text(&msg.content)})]
        }
        Role::Assistant => {
            let mut obj = Map::new();
            obj.insert("role".to_string(), json!("assistant"));
            let calls = collect_tool_calls(msg);
            let text =
                blocks_text_filtered(&msg.content, |b| matches!(b, ContentBlock::Text { .. }));
            let content = if text.is_empty() && !calls.is_empty() {
                Value::Null
            } else {
                Value::String(text)
            };
            obj.insert("content".to_string(), content);
            if dialect == ReasoningDialect::OpenAiReasoningContent && echo_reasoning {
                let thinking = blocks_text_filtered(&msg.content, |b| {
                    matches!(b, ContentBlock::Thinking { .. })
                });
                if !thinking.is_empty() {
                    obj.insert("reasoning_content".to_string(), Value::String(thinking));
                }
            }
            if !calls.is_empty() {
                let rendered: Vec<Value> = calls
                    .iter()
                    .map(|call| {
                        let mut obj = Map::new();
                        obj.insert("id".to_string(), json!(call.id));
                        obj.insert("type".to_string(), json!("function"));
                        obj.insert(
                            "function".to_string(),
                            json!({
                                "name": call.name,
                                "arguments": serialize_arguments(call),
                            }),
                        );
                        if let Some(signature) = call.thought_signature.as_deref() {
                            obj.insert(
                                "extra_content".to_string(),
                                json!({"google": {"thought_signature": signature}}),
                            );
                        }
                        Value::Object(obj)
                    })
                    .collect();
                obj.insert("tool_calls".to_string(), Value::Array(rendered));
            }
            vec![Value::Object(obj)]
        }
        Role::Tool => msg
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } => Some(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": content,
                })),
                _ => None,
            })
            .collect(),
    }
}

pub(crate) fn collect_tool_calls(msg: &Message) -> Vec<ToolCall> {
    if let Some(calls) = &msg.tool_calls {
        return calls.clone();
    }
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                raw_arguments,
                thought_signature,
            } => Some(ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                raw_arguments: raw_arguments.clone(),
                thought_signature: thought_signature.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn serialize_arguments(call: &ToolCall) -> String {
    if let Some(raw) = call.raw_arguments.as_deref()
        && !raw.trim().is_empty()
    {
        return raw.to_string();
    }
    serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_string())
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks_text_filtered(blocks, |_| true)
}

fn blocks_text_filtered(blocks: &[ContentBlock], keep: impl Fn(&ContentBlock) -> bool) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } if keep(block) => Some(text.as_str()),
            ContentBlock::Thinking { text, .. } if keep(block) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_usage(usage: &Value) -> Usage {
    let input_tokens = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_input_tokens = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let thinking_tokens = usage
        .pointer("/completion_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input_tokens,
        cached_input_tokens,
        cache_write_tokens: usage
            .pointer("/prompt_tokens_details/cache_write_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens,
        thinking_tokens,
    }
}

fn classify_http(status: u16, headers: &HeaderMap, body: &str) -> ProviderError {
    let (code, message) = error_body(body);
    let detail = message.or(code.clone()).unwrap_or_else(|| {
        body.chars()
            .take(300)
            .collect::<String>()
            .trim()
            .to_string()
    });
    let kind = match status {
        402 => ProviderErrorKind::QuotaExhausted,
        429 => {
            let exhausted = code
                .as_deref()
                .map(|c| {
                    c.contains("insufficient_quota") || c.contains("billing_hard_limit_reached")
                })
                .unwrap_or(false)
                || body.contains("insufficient_quota")
                || body.contains("billing_hard_limit_reached");
            if exhausted {
                ProviderErrorKind::QuotaExhausted
            } else {
                ProviderErrorKind::RateLimited
            }
        }
        401 | 403 => ProviderErrorKind::AuthFailed,
        413 => ProviderErrorKind::ContextOverflow,
        400 | 404 | 405 | 409 | 415 | 422 => {
            if is_context_overflow_text(&detail) {
                ProviderErrorKind::ContextOverflow
            } else {
                ProviderErrorKind::InvalidRequest
            }
        }
        500..=599 => ProviderErrorKind::Overloaded,
        _ => ProviderErrorKind::TransportBroken,
    };
    let mut error = ProviderError::new(kind, format!("HTTP {status}: {detail}"));
    error.retry_after = parse_retry_after(headers);
    error
}

fn error_body(body: &str) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return (None, None);
    };
    let err = value.get("error").unwrap_or(&value);
    let code = err
        .get("code")
        .or_else(|| err.get("type"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string);
    (code, message)
}

fn payload_error(err: &Value) -> ProviderError {
    let code = err
        .get("code")
        .or_else(|| err.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("provider stream error")
        .to_string();
    let kind = if code.contains("insufficient_quota") {
        ProviderErrorKind::QuotaExhausted
    } else if code.contains("rate_limit") {
        ProviderErrorKind::RateLimited
    } else {
        ProviderErrorKind::TransportBroken
    };
    ProviderError::new(kind, message)
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(value) = headers.get("retry-after-ms").and_then(|v| v.to_str().ok())
        && let Ok(ms) = value.trim().parse::<f64>()
        && ms.is_finite()
    {
        return Some(Duration::from_millis(ms.max(0.0) as u64));
    }
    if let Some(value) = headers.get("retry-after").and_then(|v| v.to_str().ok())
        && let Ok(secs) = value.trim().parse::<f64>()
        && secs.is_finite()
    {
        return Some(Duration::from_secs_f64(secs.max(0.0)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        map
    }

    #[test]
    fn prompt_cache_key_is_sent_only_when_set() {
        let provider = OpenAiProvider::new("http://unused", None);
        let plain = provider.build_body(&ProviderRequest::new("m", "sys", vec![]));
        assert!(plain.get("prompt_cache_key").is_none());
        let mut request = ProviderRequest::new("m", "sys", vec![]);
        request.prompt_cache_key = Some("trine-sess-1".to_string());
        let body = provider.build_body(&request);
        assert_eq!(body["prompt_cache_key"], "trine-sess-1");
        request.prompt_cache_key = Some(String::new());
        assert!(
            provider
                .build_body(&request)
                .get("prompt_cache_key")
                .is_none()
        );
    }

    #[test]
    fn classifies_context_overflow_from_status_and_text() {
        let overflow_413 = classify_http(413, &HeaderMap::new(), "{}");
        assert_eq!(overflow_413.kind, ProviderErrorKind::ContextOverflow);

        let overflow_400 = classify_http(
            400,
            &HeaderMap::new(),
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens"}}"#,
        );
        assert_eq!(overflow_400.kind, ProviderErrorKind::ContextOverflow);

        let plain_400 = classify_http(
            400,
            &HeaderMap::new(),
            r#"{"error":{"message":"missing required field: path"}}"#,
        );
        assert_eq!(plain_400.kind, ProviderErrorKind::InvalidRequest);
    }

    #[test]
    fn classifies_429_quota_and_rate_limit() {
        let rate = classify_http(
            429,
            &headers(&[("retry-after", "1")]),
            r#"{"error":{"code":"rate_limit_exceeded","message":"slow"}}"#,
        );
        assert_eq!(rate.kind, ProviderErrorKind::RateLimited);
        assert_eq!(rate.retry_after, Some(Duration::from_secs(1)));

        let quota = classify_http(
            429,
            &HeaderMap::new(),
            r#"{"error":{"code":"insufficient_quota"}}"#,
        );
        assert_eq!(quota.kind, ProviderErrorKind::QuotaExhausted);

        let payment = classify_http(402, &HeaderMap::new(), "");
        assert_eq!(payment.kind, ProviderErrorKind::QuotaExhausted);
    }

    #[test]
    fn classifies_5xx_and_auth() {
        assert_eq!(
            classify_http(503, &HeaderMap::new(), "").kind,
            ProviderErrorKind::Overloaded
        );
        assert_eq!(
            classify_http(401, &HeaderMap::new(), "").kind,
            ProviderErrorKind::AuthFailed
        );
        assert_eq!(
            classify_http(400, &HeaderMap::new(), "").kind,
            ProviderErrorKind::InvalidRequest
        );
    }

    #[test]
    fn retry_after_ms_has_priority() {
        let map = headers(&[("retry-after", "5"), ("retry-after-ms", "1500")]);
        assert_eq!(parse_retry_after(&map), Some(Duration::from_millis(1500)));
    }

    #[test]
    fn reasoning_is_not_echoed_by_default() {
        let msg = Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    text: "secret".into(),
                    signature: None,
                },
                ContentBlock::Text { text: "hi".into() },
            ],
            tool_calls: None,
        };
        let rendered = render_message(&msg, ReasoningDialect::None, false);
        assert!(rendered[0].get("reasoning_content").is_none());
        assert_eq!(rendered[0]["content"], json!("hi"));

        let echoed = render_message(&msg, ReasoningDialect::OpenAiReasoningContent, true);
        assert_eq!(echoed[0]["reasoning_content"], json!("secret"));
    }

    #[test]
    fn tool_results_render_as_tool_role() {
        let msg = Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "call_1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            }],
            tool_calls: None,
        };
        let rendered = render_message(&msg, ReasoningDialect::None, false);
        assert_eq!(rendered[0]["role"], json!("tool"));
        assert_eq!(rendered[0]["tool_call_id"], json!("call_1"));
    }
}
