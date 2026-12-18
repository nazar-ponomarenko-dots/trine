pub mod anthropic;
pub mod gemini;
pub mod model_pool;
pub mod openai;
pub mod pool;
pub mod sse;
pub mod text_protocol;
pub mod watchdog;

pub use anthropic::{AnthropicConfig, AnthropicProvider};
pub use gemini::{GeminiConfig, GeminiProvider};
pub use model_pool::ModelPool;
pub use openai::{OpenAiConfig, OpenAiProvider};
pub use pool::{FallbackPool, ProviderState};
pub use text_protocol::{TextActionParser, TextParseError, TextProtocolResponse};
pub use watchdog::StreamWatchdog;

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::Stream;
use futures_util::stream::BoxStream;

use reqwest::header::HeaderMap;

use crate::core::config::ProviderConfig;
use crate::core::context::BudgetProfile;
use crate::core::types::{
    ContentBlock, Message, ProviderError, Role, StopReason, ToolDefinition, Usage,
};

/// System prompt text: the explicit prompt plus any system messages, joined
/// with blank lines.
pub(crate) fn system_text(req: &ProviderRequest) -> String {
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

/// `Retry-After` header in seconds (fractional values allowed).
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    value.parse::<f64>().ok().map(Duration::from_secs_f64)
}

/// Models that already rejected tool schemas in this process. Remembering the
/// rejection avoids paying one failed request per turn on endpoints such as
/// Ollama with a small model.
fn text_only_models() -> &'static Mutex<HashSet<String>> {
    static MODELS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    MODELS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn remember_text_only_model(model: &str) {
    if let Ok(mut models) = text_only_models().lock() {
        models.insert(model.to_string());
    }
}

pub fn model_is_text_only(model: &str) -> bool {
    text_only_models()
        .lock()
        .map(|models| models.contains(model))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReasoningDialect {
    #[default]
    None,
    OpenAiReasoningContent,
    GeminiThoughtSig,
    AnthropicSigned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub max_context_tokens: usize,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u32>,
    /// True when the endpoint runs on this machine (Ollama, LM Studio, …).
    pub is_local: bool,
    pub supports_native_tools: bool,
    pub supports_prompt_cache: bool,
    /// Provider can compact its own context server-side (e.g. Anthropic
    /// `context_management` compact edits), so the harness can skip a local
    /// checkpoint when configured to let the provider manage compaction.
    pub supports_native_compaction: bool,
    pub reasoning_dialect: ReasoningDialect,
    pub supports_stream_options: bool,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            max_context_tokens: 128_000,
            rpm_limit: None,
            tpm_limit: None,
            is_local: false,
            supports_native_tools: true,
            supports_prompt_cache: true,
            supports_native_compaction: false,
            reasoning_dialect: ReasoningDialect::None,
            supports_stream_options: true,
        }
    }
}

pub fn budget_profile_for(caps: &ProviderCapabilities) -> Option<BudgetProfile> {
    if let Some(tpm) = caps.tpm_limit
        && tpm <= 30_000
    {
        return Some(BudgetProfile::TightTpm);
    }
    if let Some(rpm) = caps.rpm_limit
        && rpm <= 30
    {
        return Some(BudgetProfile::TightRpm);
    }
    None
}

#[derive(Debug, Clone)]
pub struct ProviderRequest {
    pub model: String,
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub num_ctx: Option<u32>,
    pub allow_failover_replay: bool,
    /// Put cache breakpoints on the pinned system/tool prefix. Decided by the
    /// economic warmer, not by the provider adapter.
    pub prompt_cache: bool,
    /// Ask a capable provider to manage compaction server-side.
    pub native_compaction: bool,
    /// Stable routing key for provider prompt caches (no epoch/step).
    pub prompt_cache_key: Option<String>,
}

impl ProviderRequest {
    pub fn new(
        model: impl Into<String>,
        system_prompt: impl Into<String>,
        messages: Vec<Message>,
    ) -> Self {
        Self {
            model: model.into(),
            system_prompt: system_prompt.into(),
            messages,
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            num_ctx: None,
            allow_failover_replay: true,
            prompt_cache: true,
            native_compaction: false,
            prompt_cache_key: None,
        }
    }

    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    /// Whether the economic warmer decided the prefix is worth caching.
    pub fn with_prompt_cache(mut self, enabled: bool) -> Self {
        self.prompt_cache = enabled;
        self
    }

    /// Ask a capable provider to compact its context server-side.
    pub fn with_native_compaction(mut self, enabled: bool) -> Self {
        self.native_compaction = enabled;
        self
    }
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCallDelta {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: String,
    },
    Usage(Usage),
    Done {
        stop_reason: StopReason,
        message: Message,
    },
    Error(ProviderError),
}

pub type ProviderStream = Pin<Box<dyn Stream<Item = StreamEvent> + Send>>;

#[async_trait::async_trait]
pub trait LlmProvider: Send + Sync {
    fn id(&self) -> &str;
    fn capabilities(&self) -> &ProviderCapabilities;
    async fn stream(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError>;

    fn budget_hint(&self) -> Option<BudgetProfile> {
        budget_profile_for(self.capabilities())
    }

    fn active_id(&self) -> String {
        self.id().to_string()
    }

    /// True when the provider serves a local runtime (Ollama, LM Studio,
    /// vLLM on localhost) with a small default context window.
    fn is_local(&self) -> bool {
        false
    }

    /// Model name that will actually serve the next request. `None` for
    /// single-model providers (the request carries the model); multi-model
    /// pools report the currently active entry so the packet budget can be
    /// recomputed per model.
    fn active_model(&self) -> Option<String> {
        None
    }
}

pub fn build_provider(id: &str, cfg: &ProviderConfig) -> Result<Arc<dyn LlmProvider>, String> {
    build_provider_with_key(id, cfg, None)
}

pub fn build_provider_with_key(
    id: &str,
    cfg: &ProviderConfig,
    api_key: Option<String>,
) -> Result<Arc<dyn LlmProvider>, String> {
    let api_key = api_key.or_else(|| cfg.api_key());
    let base_url = cfg
        .base_url
        .clone()
        .unwrap_or_else(|| cfg.kind.default_base_url().to_string());
    let idle_timeout = Duration::from_secs(cfg.timeout_idle_secs.max(1));
    let context_model = cfg.model.as_deref().unwrap_or(&cfg.default_model);
    let max_context_tokens = cfg.context_tokens_for(context_model);
    let provider: Arc<dyn LlmProvider> = match cfg.kind {
        crate::core::types::ProviderKind::OpenAiCompat => Arc::new(
            OpenAiProvider::with_config(OpenAiConfig {
                base_url,
                api_key,
                idle_timeout,
                max_context_tokens,
                rpm_limit: cfg.rpm_limit,
                tpm_limit: cfg.tpm_limit,
                ..OpenAiConfig::default()
            })
            .with_id(id),
        ),
        crate::core::types::ProviderKind::Gemini => Arc::new(
            GeminiProvider::with_config(GeminiConfig {
                base_url,
                api_key,
                idle_timeout,
                max_context_tokens,
                rpm_limit: cfg.rpm_limit,
                tpm_limit: cfg.tpm_limit,
                ..GeminiConfig::default()
            })
            .with_id(id),
        ),
        crate::core::types::ProviderKind::Anthropic => Arc::new(
            AnthropicProvider::with_config(AnthropicConfig {
                base_url,
                api_key,
                beta: cfg.anthropic_beta.clone(),
                idle_timeout,
                max_context_tokens,
                rpm_limit: cfg.rpm_limit,
                tpm_limit: cfg.tpm_limit,
                ..AnthropicConfig::default()
            })
            .with_id(id),
        ),
    };
    Ok(provider)
}

pub(crate) enum ChunkOutcome {
    Data(bytes::Bytes),
    Eof,
    /// No bytes at all within `idle_timeout`.
    Timeout,
    /// Bytes keep arriving but the model made no meaningful progress.
    NoProgress,
    Error(String),
}

pub(crate) async fn next_chunk(
    bytes: &mut BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>,
    watchdog: &mut StreamWatchdog,
) -> ChunkOutcome {
    let idle = watchdog.idle_timeout();
    let progress_remaining = watchdog.remaining_progress();
    if progress_remaining.is_zero() {
        return ChunkOutcome::NoProgress;
    }
    let wait = idle.min(progress_remaining);
    match tokio::time::timeout(wait, futures_util::StreamExt::next(bytes)).await {
        Err(_) if progress_remaining <= idle => ChunkOutcome::NoProgress,
        Err(_) => ChunkOutcome::Timeout,
        Ok(None) => ChunkOutcome::Eof,
        Ok(Some(Ok(chunk))) => ChunkOutcome::Data(chunk),
        Ok(Some(Err(e))) => ChunkOutcome::Error(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_hint_follows_limits() {
        let mut caps = ProviderCapabilities::default();
        assert_eq!(budget_profile_for(&caps), None);
        caps.tpm_limit = Some(8_000);
        assert_eq!(budget_profile_for(&caps), Some(BudgetProfile::TightTpm));
        caps.tpm_limit = None;
        caps.rpm_limit = Some(20);
        assert_eq!(budget_profile_for(&caps), Some(BudgetProfile::TightRpm));
        caps.rpm_limit = Some(10_000);
        assert_eq!(budget_profile_for(&caps), None);
    }

    #[test]
    fn a_rejected_tool_model_is_remembered() {
        let model = "unit-test-text-only-model";
        assert!(!model_is_text_only(model));
        remember_text_only_model(model);
        assert!(model_is_text_only(model));
    }
}
