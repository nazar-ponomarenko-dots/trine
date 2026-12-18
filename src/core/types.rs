use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        #[serde(default)]
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_arguments: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    ToolResult {
        tool_call_id: String,
        name: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_arguments: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Total prompt tokens reported by the provider, including cache reads
    /// and cache writes when the provider reports them as part of the prompt.
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
}

/// Tool calls carried by a message: the structured `tool_calls` field when the
/// provider filled it, otherwise the `ToolCall` content blocks.
pub fn collect_tool_calls(message: &Message) -> Vec<ToolCall> {
    if let Some(calls) = &message.tool_calls {
        return calls.clone();
    }
    message
        .content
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

impl Message {
    /// Concatenated text blocks, one per line. Thinking, tool calls and tool
    /// results are not text and are skipped.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Usage {
    /// Add one step's usage to a running total.
    pub fn accumulate(&mut self, step: &Usage) {
        self.input_tokens += step.input_tokens;
        self.cached_input_tokens += step.cached_input_tokens;
        self.cache_write_tokens += step.cache_write_tokens;
        self.output_tokens += step.output_tokens;
        self.thinking_tokens += step.thinking_tokens;
    }

    /// Prompt tokens that missed the cache and were billed as fresh input.
    pub fn uncached_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_sub(self.cached_input_tokens)
            .saturating_sub(self.cache_write_tokens)
    }

    /// Fraction of prompt tokens served from the prompt cache.
    pub fn cache_hit_rate(&self) -> f64 {
        if self.input_tokens == 0 {
            return 0.0;
        }
        self.cached_input_tokens as f64 / self.input_tokens as f64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolCalls,
    MaxTokens,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderKind {
    #[serde(rename = "openai_compat")]
    OpenAiCompat,
    #[serde(rename = "gemini")]
    Gemini,
    #[serde(rename = "anthropic")]
    Anthropic,
}

impl ProviderKind {
    /// Map a kind name or a common vendor alias to a provider kind.
    pub fn from_alias(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "openai_compat" | "openai-compat" | "openaicompatible" | "openai" | "ollama"
            | "deepseek" | "groq" | "openrouter" | "together" | "mistral" | "xai" | "grok"
            | "azure" | "lmstudio" | "vllm" => Some(Self::OpenAiCompat),
            "gemini" | "google" | "vertex" => Some(Self::Gemini),
            "anthropic" | "claude" => Some(Self::Anthropic),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderErrorKind {
    #[error("rate limited")]
    RateLimited,
    #[error("quota exhausted")]
    QuotaExhausted,
    #[error("overloaded")]
    Overloaded,
    #[error("transport broken")]
    TransportBroken,
    #[error("invalid request")]
    InvalidRequest,
    #[error("auth failed")]
    AuthFailed,
    #[error("context overflow")]
    ContextOverflow,
}

/// Substrings providers use for "the request does not fit the context
/// window". Shared by every adapter so classification does not depend on
/// each adapter remembering the list.
pub fn is_context_overflow_text(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "context length",
        "context_length_exceeded",
        "context window",
        "maximum context",
        "too many tokens",
        "prompt is too long",
        "input is too long",
        "reduce the length",
        "exceeds the model",
        "request too large",
        "max_tokens",
        "token limit",
        "input length exceeds",
        "exceeds context",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Substrings providers use for "this model does not accept tool schemas".
/// The harness answers by switching to the text protocol instead of retrying
/// the same rejected request.
pub fn is_tools_unsupported_text(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "does not support tools",
        "does not support tool",
        "tools are not supported",
        "tool use is not supported",
        "tool calling is not supported",
        "function calling is not supported",
        "unsupported tools",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

impl ProviderKind {
    pub fn default_base_url(self) -> &'static str {
        match self {
            ProviderKind::OpenAiCompat => "https://api.openai.com/v1",
            ProviderKind::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            ProviderKind::Anthropic => "https://api.anthropic.com/v1",
        }
    }
}

impl ProviderErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderErrorKind::RateLimited => "rate_limited",
            ProviderErrorKind::QuotaExhausted => "quota_exhausted",
            ProviderErrorKind::Overloaded => "overloaded",
            ProviderErrorKind::TransportBroken => "transport_broken",
            ProviderErrorKind::InvalidRequest => "invalid_request",
            ProviderErrorKind::AuthFailed => "auth_failed",
            ProviderErrorKind::ContextOverflow => "context_overflow",
        }
    }
}

/// Which watchdog tripped on a provider stream. Keeping this separate from
/// the generic transport error lets failover/diagnostics distinguish a dead
/// connection from a live stream that only emits heartbeats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchdogKind {
    /// No bytes/chunk arrived within the per-chunk idle window.
    Idle,
    /// Transport stayed alive (keepalives/empty events) but the model
    /// produced no text/thinking/tool/finish progress.
    NoProgress,
}

impl WatchdogKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            WatchdogKind::Idle => "idle",
            WatchdogKind::NoProgress => "no_progress",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}: {}", .kind, .message)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub message: String,
    pub retry_after: Option<std::time::Duration>,
    pub watchdog: Option<WatchdogKind>,
}

impl ProviderError {
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after: None,
            watchdog: None,
        }
    }

    pub fn with_watchdog(mut self, watchdog: WatchdogKind) -> Self {
        self.watchdog = Some(watchdog);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_call_keeps_raw_arguments_and_thought_signature() {
        let block = ContentBlock::ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
            raw_arguments: Some("{\"path\":\"a.rs\"}".into()),
            thought_signature: Some("sig-xyz".into()),
        };
        let json = serde_json::to_string(&block).unwrap();
        let back: ContentBlock = serde_json::from_str(&json).unwrap();
        assert_eq!(back, block);
        assert!(json.contains("thought_signature"));
        assert!(json.contains("raw_arguments"));
    }

    #[test]
    fn usage_splits_cache_reads_writes_and_hit_rate() {
        let usage = Usage {
            input_tokens: 1_000,
            cached_input_tokens: 600,
            cache_write_tokens: 100,
            output_tokens: 50,
            thinking_tokens: 5,
        };
        assert_eq!(usage.uncached_input_tokens(), 300);
        assert!((usage.cache_hit_rate() - 0.6).abs() < 1e-9);
        // Saturating: a provider that reports more cache than prompt tokens
        // never underflows.
        let odd = Usage {
            input_tokens: 10,
            cached_input_tokens: 40,
            cache_write_tokens: 5,
            ..Usage::default()
        };
        assert_eq!(odd.uncached_input_tokens(), 0);
        assert_eq!(Usage::default().cache_hit_rate(), 0.0);
        // The new field is optional on the wire (old transcripts replay).
        let legacy: Usage = serde_json::from_str(
            "{\"input_tokens\":5,\"cached_input_tokens\":1,\"output_tokens\":2,\"thinking_tokens\":0}",
        )
        .unwrap();
        assert_eq!(legacy.cache_write_tokens, 0);
    }

    #[test]
    fn message_roundtrip() {
        let msg = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: "hi".into() }],
            tool_calls: Some(vec![ToolCall {
                id: "c".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "ls"}),
                raw_arguments: None,
                thought_signature: None,
            }]),
        };
        let back: Message = serde_json::from_str(&serde_json::to_string(&msg).unwrap()).unwrap();
        assert_eq!(back, msg);
    }
}
