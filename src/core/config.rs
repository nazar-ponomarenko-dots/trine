use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;

use crate::core::types::ProviderKind;

pub const OLLAMA_DEFAULT_MODEL: &str = "nemotron-3.5-bolt:e4b";
use crate::oracle::{BridgeConfig, BridgeFormat, OracleBackend, OracleTaskKind, RelayConfig};

const ENV_PROVIDER: &str = "TRINE_PROVIDER";
const ENV_API_KEY: &str = "TRINE_API_KEY";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: String,
    pub default_model: String,
    pub timeout_idle_secs: u64,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u32>,
    pub anthropic_beta: Option<String>,
    pub model: Option<String>,
    pub models: Vec<String>,
    pub max_context_tokens: Option<usize>,
    pub model_context_tokens: HashMap<String, usize>,
}

impl ProviderConfig {
    pub fn new(
        kind: ProviderKind,
        base_url: Option<String>,
        api_key_env: String,
        default_model: String,
        timeout_idle_secs: u64,
    ) -> Self {
        Self {
            kind,
            base_url,
            api_key: None,
            api_key_env,
            default_model,
            timeout_idle_secs,
            rpm_limit: None,
            tpm_limit: None,
            anthropic_beta: None,
            model: None,
            models: Vec::new(),
            max_context_tokens: None,
            model_context_tokens: HashMap::new(),
        }
    }

    /// Context window for a concrete model: per-model override, then the
    /// provider override, then an automatic default for the provider kind.
    pub fn context_tokens_for(&self, model: &str) -> usize {
        self.model_context_tokens
            .get(model)
            .copied()
            .or(self.max_context_tokens)
            .unwrap_or_else(|| {
                default_context_tokens(self.kind, self.base_url.as_deref().unwrap_or_default())
            })
    }

    pub fn api_key(&self) -> Option<String> {
        self.api_key
            .clone()
            .filter(|key| !key.trim().is_empty())
            .or_else(|| {
                std::env::var(&self.api_key_env)
                    .ok()
                    .filter(|key| !key.trim().is_empty())
            })
            .or_else(|| {
                std::env::var(ENV_API_KEY)
                    .ok()
                    .filter(|key| !key.trim().is_empty())
            })
    }
}

pub fn is_local_base_url(base_url: &str) -> bool {
    let url = base_url.to_ascii_lowercase();
    url.contains("localhost")
        || url.contains("127.0.0.1")
        || url.contains("[::1]")
        || url.contains("0.0.0.0")
        || url.contains("ollama")
        || url.contains(":11434")
}

/// Sensible starting windows when the user has not configured one.
pub fn default_context_tokens(kind: ProviderKind, base_url: &str) -> usize {
    if is_local_base_url(base_url) {
        8_192
    } else {
        match kind {
            ProviderKind::Gemini => 1_000_000,
            ProviderKind::Anthropic => 200_000,
            ProviderKind::OpenAiCompat => 128_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridModeConfig {
    pub epoch_percent: u8,
    pub max_context_tokens: usize,
    /// Budget-aware pruning of old tool results.
    pub prune_tool_results: bool,
    /// Structured checkpoint instead of a free-form epoch summary.
    pub checkpoint_compaction: bool,
    /// Let a capable provider compact server-side.
    pub native_compaction: bool,
}

impl Default for HybridModeConfig {
    fn default() -> Self {
        Self {
            epoch_percent: 80,
            max_context_tokens: 128_000,
            prune_tool_results: true,
            checkpoint_compaction: true,
            native_compaction: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredConfig {
    pub verify_cmd: Option<String>,
    pub max_verify_repairs: usize,
}

impl Default for StructuredConfig {
    fn default() -> Self {
        Self {
            verify_cmd: None,
            max_verify_repairs: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OracleConfig {
    pub mode: String,
    pub bridge_url: Option<String>,
    pub bridge_model: Option<String>,
    pub bridge_api_key_env: Option<String>,
    pub bridge_format: Option<String>,
    pub relay_dir: Option<PathBuf>,
    pub max_wait_sec: u64,
    pub poll_interval_ms: u64,
    pub auto_kind: OracleTaskKind,
    pub escalate_after_failures: usize,
}

impl OracleConfig {
    fn from_toml(raw: &TomlOracle) -> Self {
        let mut cfg = OracleConfig {
            mode: raw.mode.clone().unwrap_or_default(),
            bridge_url: raw.bridge_url.clone(),
            bridge_model: raw.model.clone(),
            bridge_api_key_env: raw.api_key_env.clone(),
            bridge_format: raw.format.clone(),
            relay_dir: raw.relay_dir.clone(),
            max_wait_sec: raw.max_wait_sec.unwrap_or(300),
            poll_interval_ms: raw.poll_interval_ms.unwrap_or(500),
            auto_kind: raw
                .auto_kind
                .as_deref()
                .and_then(OracleTaskKind::parse)
                .unwrap_or_default(),
            escalate_after_failures: 2,
        };
        if cfg.max_wait_sec == 0 {
            cfg.max_wait_sec = 300;
        }
        if cfg.poll_interval_ms == 0 {
            cfg.poll_interval_ms = 500;
        }
        cfg
    }

    /// `mode` is optional when the backend is obvious from the other keys:
    /// a bridge URL means bridge, a relay dir means relay. This keeps a
    /// half-filled `[oracle]` section usable instead of "not configured".
    pub fn effective_mode(&self) -> Option<&'static str> {
        match self.mode.trim().to_ascii_lowercase().as_str() {
            "bridge" => Some("bridge"),
            "relay" => Some("relay"),
            "" if self.bridge_url.is_some() => Some("bridge"),
            "" if self.relay_dir.is_some() => Some("relay"),
            _ => None,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.effective_mode().is_some()
    }

    pub fn backend(&self, workspace_root: &std::path::Path) -> Option<OracleBackend> {
        let mode = self.effective_mode()?;
        match mode {
            "bridge" => Some(OracleBackend::Bridge(BridgeConfig {
                url: self
                    .bridge_url
                    .clone()
                    .unwrap_or_else(|| "http://127.0.0.1:8001/v1/messages".to_string()),
                model: self.bridge_model.clone(),
                api_key_env: self.bridge_api_key_env.clone(),
                format: self
                    .bridge_format
                    .as_deref()
                    .and_then(BridgeFormat::parse)
                    .unwrap_or_default(),
            })),
            "relay" => {
                let mut relay = crate::oracle::default_relay_config(workspace_root);
                relay.dir = self
                    .relay_dir
                    .clone()
                    .unwrap_or_else(|| workspace_root.join(".trine/oracle"));
                relay.max_wait_sec = self.max_wait_sec;
                relay.poll_interval_ms = self.poll_interval_ms;
                Some(OracleBackend::Relay(RelayConfig { ..relay }))
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Config {
    pub default_provider: String,
    pub providers: HashMap<String, ProviderConfig>,
    pub modes: ModeSettings,
    pub oracle: OracleConfig,
    pub pricing: HashMap<String, PricingConfig>,
    pub model_profiles: HashMap<String, crate::core::model_profiles::ModelProfileOverride>,
    /// Lifecycle hooks in configuration order.
    pub hooks: Vec<crate::hooks::HookSpec>,
    /// MCP servers to connect at startup.
    pub mcp: Vec<crate::mcp::McpServerConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PricingConfig {
    pub input: f64,
    pub cached: f64,
    pub output: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModeSettings {
    pub hybrid: HybridModeConfig,
    pub structured: StructuredConfig,
    pub stateless: StatelessModeConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatelessModeConfig {
    pub auto_model_switch: bool,
    pub max_packet_tokens: Option<usize>,
    pub reserve_output_tokens: usize,
    /// Retries of one step after a provider error or malformed reply.
    pub max_step_retries: usize,
    /// Budget-aware pruning of old packet slices.
    pub prune_tool_results: bool,
}

impl Default for StatelessModeConfig {
    fn default() -> Self {
        Self {
            auto_model_switch: false,
            max_packet_tokens: None,
            reserve_output_tokens: 4_096,
            max_step_retries: 3,
            prune_tool_results: true,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
struct TomlProvider {
    kind: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    timeout_idle_secs: Option<u64>,
    #[serde(alias = "default_model")]
    model: Option<String>,
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    rpm_limit: u32,
    #[serde(default)]
    tpm_limit: u32,
    anthropic_beta: Option<String>,
    max_context_tokens: Option<usize>,
    #[serde(default)]
    model_context_tokens: HashMap<String, usize>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlOracle {
    mode: Option<String>,
    #[serde(alias = "url", alias = "bridge")]
    bridge_url: Option<String>,
    #[serde(alias = "bridge_model")]
    model: Option<String>,
    #[serde(alias = "bridge_api_key_env")]
    api_key_env: Option<String>,
    #[serde(alias = "bridge_format")]
    format: Option<String>,
    #[serde(alias = "dir")]
    relay_dir: Option<PathBuf>,
    max_wait_sec: Option<u64>,
    poll_interval_ms: Option<u64>,
    auto_kind: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlHybrid {
    #[serde(alias = "epoch_compaction_percent", alias = "epoch_percent")]
    epoch_percent: Option<u8>,
    max_context_tokens: Option<usize>,
    prune_tool_results: Option<bool>,
    checkpoint_compaction: Option<bool>,
    native_compaction: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlStructured {
    verify_cmd: Option<String>,
    max_verify_repairs: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlStateless {
    #[serde(default)]
    structured: TomlStructured,
    #[serde(default)]
    auto_model_switch: Option<bool>,
    #[serde(default, alias = "auto_switch_models", alias = "auto_switch")]
    auto_switch: Option<bool>,
    #[serde(alias = "target_packet_tokens")]
    max_packet_tokens: Option<usize>,
    reserve_output_tokens: Option<usize>,
    max_step_retries: Option<usize>,
    prune_tool_results: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlModes {
    #[serde(default)]
    hybrid: TomlHybrid,
    #[serde(default)]
    stateless: TomlStateless,
}

#[derive(Debug, Deserialize, Default)]
struct TomlPricing {
    #[serde(default)]
    input: f64,
    #[serde(default)]
    cached: f64,
    #[serde(default)]
    output: f64,
}

#[derive(Debug, Deserialize, Default)]
struct TomlConfig {
    default_provider: Option<String>,
    #[serde(default)]
    providers: HashMap<String, TomlProvider>,
    #[serde(default)]
    modes: TomlModes,
    #[serde(default)]
    oracle: TomlOracle,
    #[serde(default)]
    pricing: HashMap<String, TomlPricing>,
    #[serde(default)]
    models: TomlModels,
    #[serde(default)]
    hooks: Vec<TomlHook>,
    #[serde(default)]
    mcp: TomlMcp,
}

#[derive(Debug, Deserialize, Default)]
struct TomlModels {
    #[serde(default)]
    profiles: HashMap<String, crate::core::model_profiles::ModelProfileOverride>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlHook {
    event: Option<String>,
    matcher: Option<String>,
    command: Option<String>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlMcp {
    #[serde(default)]
    servers: HashMap<String, TomlMcpServer>,
}

#[derive(Debug, Deserialize, Default)]
struct TomlMcpServer {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    url: Option<String>,
    #[serde(default)]
    headers: HashMap<String, String>,
    enabled: Option<bool>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    oauth: TomlOAuth,
}

#[derive(Debug, Deserialize, Default)]
struct TomlOAuth {
    token_url: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    refresh_token: Option<String>,
}

impl Config {
    pub fn load() -> Self {
        let mut cfg = Config {
            default_provider: "ollama".to_string(),
            ..Default::default()
        };
        cfg.providers.insert(
            "ollama".to_string(),
            ProviderConfig {
                kind: ProviderKind::OpenAiCompat,
                base_url: Some("http://127.0.0.1:11434/v1".to_string()),
                api_key: None,
                api_key_env: "OLLAMA_API_KEY".to_string(),
                default_model: OLLAMA_DEFAULT_MODEL.to_string(),
                timeout_idle_secs: 600,
                rpm_limit: None,
                tpm_limit: None,
                anthropic_beta: None,
                model: Some(OLLAMA_DEFAULT_MODEL.to_string()),
                models: Vec::new(),
                max_context_tokens: None,
                model_context_tokens: HashMap::new(),
            },
        );
        for path in [
            crate::core::config::data_dir().join("config.toml"),
            PathBuf::from(".trine/config.toml"),
            home_config_path(),
        ] {
            if let Ok(text) = std::fs::read_to_string(&path)
                && let Ok(toml) = toml::from_str::<TomlConfig>(&text)
            {
                if let Some(name) = toml.default_provider {
                    cfg.default_provider = name;
                }
                cfg.modes = ModeSettings::from_toml(&toml.modes);
                cfg.oracle = OracleConfig::from_toml(&toml.oracle);
                for (model, price) in toml.pricing {
                    cfg.pricing.insert(
                        model,
                        PricingConfig {
                            input: price.input,
                            cached: price.cached,
                            output: price.output,
                        },
                    );
                }
                for (name, profile) in toml.models.profiles {
                    cfg.model_profiles.insert(name, profile);
                }
                cfg.hooks = hooks_from_toml(&toml.hooks);
                cfg.mcp = mcp_from_toml(toml.mcp.servers);
                for (name, p) in toml.providers {
                    cfg.providers.insert(
                        name.clone(),
                        ProviderConfig {
                            kind: p
                                .kind
                                .as_deref()
                                .and_then(ProviderConfig::kind_from_str)
                                .unwrap_or(ProviderKind::OpenAiCompat),
                            base_url: p.base_url,
                            api_key: p.api_key,
                            api_key_env: p
                                .api_key_env
                                .unwrap_or_else(|| "TRINE_API_KEY".to_string()),
                            default_model: p.model.clone().unwrap_or_default(),
                            timeout_idle_secs: p.timeout_idle_secs.unwrap_or(60),
                            rpm_limit: (p.rpm_limit > 0).then_some(p.rpm_limit),
                            tpm_limit: (p.tpm_limit > 0).then_some(p.tpm_limit),
                            anthropic_beta: p.anthropic_beta,
                            model: p.model.clone(),
                            models: p.models.clone().unwrap_or_default(),
                            max_context_tokens: p.max_context_tokens,
                            model_context_tokens: p.model_context_tokens,
                        },
                    );
                }
            }
        }
        if let Ok(name) = std::env::var(ENV_PROVIDER) {
            cfg.default_provider = name;
        }
        cfg
    }

    pub fn provider(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers.get(name)
    }

    pub fn default_provider(&self) -> &ProviderConfig {
        self.providers
            .get(&self.default_provider)
            .or_else(|| self.providers.get("default"))
            .expect("default provider must be configured")
    }
}

fn hooks_from_toml(hooks: &[TomlHook]) -> Vec<crate::hooks::HookSpec> {
    hooks
        .iter()
        .filter_map(|hook| {
            let event = hook.event.as_deref()?;
            let command = hook.command.clone()?;
            crate::hooks::HookSpec::new(event, hook.matcher.clone(), command)
                .map(|spec| spec.with_timeout_ms(hook.timeout_ms.unwrap_or(0)))
        })
        .collect()
}

fn mcp_from_toml(servers: HashMap<String, TomlMcpServer>) -> Vec<crate::mcp::McpServerConfig> {
    let mut mcp: Vec<crate::mcp::McpServerConfig> = servers
        .into_iter()
        .map(|(name, server)| crate::mcp::McpServerConfig {
            name,
            command: server.command,
            args: server.args,
            env: server.env,
            url: server.url,
            headers: server.headers,
            enabled: server.enabled.unwrap_or(true),
            allow: server.allow,
            deny: server.deny,
            oauth: {
                let oauth = crate::mcp::OAuthRefresh {
                    token_url: server.oauth.token_url.unwrap_or_default(),
                    client_id: server.oauth.client_id.unwrap_or_default(),
                    client_secret: server.oauth.client_secret,
                    refresh_token: server.oauth.refresh_token.unwrap_or_default(),
                };
                (!oauth.token_url.is_empty() && !oauth.refresh_token.is_empty()).then_some(oauth)
            },
        })
        .collect();
    mcp.sort_by(|a, b| a.name.cmp(&b.name));
    mcp
}

impl ModeSettings {
    fn from_toml(toml: &TomlModes) -> Self {
        let defaults = HybridModeConfig::default();
        Self {
            hybrid: HybridModeConfig {
                epoch_percent: toml
                    .hybrid
                    .epoch_percent
                    .unwrap_or(defaults.epoch_percent)
                    .clamp(1, 95),
                max_context_tokens: toml
                    .hybrid
                    .max_context_tokens
                    .unwrap_or(defaults.max_context_tokens)
                    .max(1_000),
                prune_tool_results: toml
                    .hybrid
                    .prune_tool_results
                    .unwrap_or(defaults.prune_tool_results),
                checkpoint_compaction: toml
                    .hybrid
                    .checkpoint_compaction
                    .unwrap_or(defaults.checkpoint_compaction),
                native_compaction: toml
                    .hybrid
                    .native_compaction
                    .unwrap_or(defaults.native_compaction),
            },
            structured: StructuredConfig {
                verify_cmd: toml.stateless.structured.verify_cmd.clone(),
                max_verify_repairs: toml.stateless.structured.max_verify_repairs.unwrap_or(3),
            },
            stateless: StatelessModeConfig {
                auto_model_switch: toml
                    .stateless
                    .auto_model_switch
                    .or(toml.stateless.auto_switch)
                    .unwrap_or(false),
                max_packet_tokens: toml
                    .stateless
                    .max_packet_tokens
                    .filter(|tokens| *tokens >= crate::core::context::MIN_PACKET_TOKENS),
                reserve_output_tokens: toml.stateless.reserve_output_tokens.unwrap_or(4_096),
                max_step_retries: toml.stateless.max_step_retries.unwrap_or(3).clamp(1, 10),
                prune_tool_results: toml.stateless.prune_tool_results.unwrap_or(true),
            },
        }
    }
}

impl ProviderConfig {
    fn kind_from_str(s: &str) -> Option<ProviderKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "openai_compat" | "openai-compat" | "openaicompatible" | "openai" | "ollama"
            | "deepseek" | "groq" | "openrouter" | "together" | "mistral" | "xai" | "grok"
            | "azure" | "lmstudio" | "vllm" => Some(ProviderKind::OpenAiCompat),
            "gemini" | "google" | "vertex" => Some(ProviderKind::Gemini),
            "anthropic" | "claude" => Some(ProviderKind::Anthropic),
            _ => None,
        }
    }
}

pub fn data_dir() -> PathBuf {
    for var in ["TRINE_DATA_DIR", "TRINE_HOME"] {
        if let Some(dir) = std::env::var_os(var).filter(|value| !value.is_empty()) {
            return PathBuf::from(dir);
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".trine")
}

#[cfg(test)]
pub(crate) fn test_env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    &LOCK
}

pub(crate) fn home_config_path() -> PathBuf {
    std::env::var("HOME")
        .map(|h| {
            let mut p = PathBuf::from(h);
            p.push(".config/trine/config.toml");
            p
        })
        .unwrap_or_else(|_| PathBuf::from("~/.config/trine/config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_provider_table() {
        let toml = r#"
            default_provider = "default"
            [providers.default]
            kind = "openai_compat"
            base_url = "https://api.openai.com/v1"
            api_key_env = "OPENAI_API_KEY"
            default_model = "gpt-4o-mini"
            timeout_idle_secs = 42

            [providers.gem]
            kind = "gemini"
            default_model = "gemini-x"
        "#;
        let parsed: TomlConfig = toml::from_str(toml).unwrap();
        assert_eq!(parsed.default_provider.as_deref(), Some("default"));
        let p = &parsed.providers["default"];
        assert_eq!(p.kind.as_deref(), Some("openai_compat"));
        assert_eq!(p.timeout_idle_secs, Some(42));
        assert_eq!(parsed.providers["gem"].kind.as_deref(), Some("gemini"));
    }

    #[test]
    fn provider_api_key_prefers_config_and_kind_aliases() {
        let toml = r#"
            [providers.custom]
            kind = "openai"
            base_url = "https://example.test/v1"
            api_key = "sk-from-config"
            default_model = "some-model"
        "#;
        let parsed: TomlConfig = toml::from_str(toml).unwrap();
        let raw = &parsed.providers["custom"];
        assert_eq!(raw.api_key.as_deref(), Some("sk-from-config"));
        for alias in [
            "openai",
            "openai_compat",
            "deepseek",
            "groq",
            "ollama",
            "vllm",
        ] {
            assert_eq!(
                ProviderConfig::kind_from_str(alias),
                Some(ProviderKind::OpenAiCompat),
                "alias {alias}"
            );
        }
        assert_eq!(
            ProviderConfig::kind_from_str("claude"),
            Some(ProviderKind::Anthropic)
        );
        assert_eq!(
            ProviderConfig::kind_from_str("google"),
            Some(ProviderKind::Gemini)
        );
        let cfg = ProviderConfig::new(
            ProviderKind::OpenAiCompat,
            Some("https://example.test/v1".into()),
            "TRINE_API_KEY".into(),
            "some-model".into(),
            60,
        );
        let mut cfg = cfg;
        cfg.api_key = Some("sk-direct".into());
        assert_eq!(cfg.api_key().as_deref(), Some("sk-direct"));
    }

    #[test]
    fn parse_hooks_and_mcp_sections() {
        let text = r#"
            [[hooks]]
            event = "PreToolUse"
            matcher = "bash"
            command = "./scripts/check.sh"
            timeout_ms = 1500

            [[hooks]]
            event = "PostToolUse"
            command = "echo done"

            [[hooks]]
            command = "missing event is ignored"

            [mcp.servers.mail]
            command = "npx"
            args = ["-y", "@mail/mcp"]
            env = { MAIL_TOKEN = "x" }
            allow = ["send*"]
            deny = ["send_spam"]

            [mcp.servers.remote]
            url = "https://mcp.example/rpc"
            headers = { Authorization = "Bearer tok" }
            enabled = false
            oauth = { token_url = "https://auth.example/token", client_id = "trine", refresh_token = "r1" }
        "#;
        let parsed: TomlConfig = toml::from_str(text).unwrap();
        let hooks = hooks_from_toml(&parsed.hooks);
        assert_eq!(hooks.len(), 2, "a hook without an event is ignored");
        assert_eq!(hooks[0].event, crate::hooks::HookEvent::PreToolUse);
        assert_eq!(hooks[0].matcher.as_deref(), Some("bash"));
        assert_eq!(hooks[0].timeout, std::time::Duration::from_millis(1500));
        assert_eq!(hooks[1].event, crate::hooks::HookEvent::PostToolUse);
        assert_eq!(hooks[1].timeout, std::time::Duration::from_millis(5000));

        let mcp = mcp_from_toml(parsed.mcp.servers);
        assert_eq!(mcp.len(), 2);
        assert_eq!(mcp[0].name, "mail");
        assert_eq!(mcp[0].command.as_deref(), Some("npx"));
        assert_eq!(mcp[0].args, vec!["-y", "@mail/mcp"]);
        assert_eq!(mcp[0].env["MAIL_TOKEN"], "x");
        assert_eq!(mcp[0].allow, vec!["send*"]);
        assert!(mcp[0].enabled);
        assert_eq!(mcp[1].name, "remote");
        assert!(!mcp[1].enabled);
        assert_eq!(mcp[1].url.as_deref(), Some("https://mcp.example/rpc"));
        let oauth = mcp[1].oauth.clone().expect("oauth credentials parsed");
        assert_eq!(oauth.token_url, "https://auth.example/token");
        assert_eq!(oauth.refresh_token, "r1");
    }

    #[test]
    fn parse_modes_and_oracle_sections() {
        let toml = r#"
            [modes.hybrid]
            epoch_compaction_percent = 20
            max_context_tokens = 1000

            [modes.stateless]
            target_packet_tokens = 2048
            max_step_retries = 5

            [modes.stateless.structured]
            verify_cmd = "cargo test"
            max_verify_repairs = 2

            [oracle]
            mode = "relay"
            max_wait_sec = 120
            auto_kind = "diff_review"
        "#;
        let parsed: TomlConfig = toml::from_str(toml).unwrap();
        let modes = ModeSettings::from_toml(&parsed.modes);
        assert_eq!(modes.hybrid.epoch_percent, 20);
        assert_eq!(modes.hybrid.max_context_tokens, 1_000);
        assert_eq!(
            modes.stateless.max_packet_tokens,
            Some(2_048),
            "target_packet_tokens is an alias of max_packet_tokens"
        );
        assert_eq!(modes.stateless.max_step_retries, 5);
        assert_eq!(modes.structured.verify_cmd.as_deref(), Some("cargo test"));
        assert_eq!(modes.structured.max_verify_repairs, 2);

        let oracle = OracleConfig::from_toml(&parsed.oracle);
        assert!(oracle.is_enabled());
        assert_eq!(oracle.max_wait_sec, 120);
        assert_eq!(oracle.auto_kind, OracleTaskKind::DiffReview);
        assert_eq!(oracle.escalate_after_failures, 2);
        let backend = oracle.backend(std::path::Path::new("/ws")).unwrap();
        assert_eq!(backend.mode_str(), "relay");
    }

    #[test]
    fn oracle_bridge_config_resolves() {
        let toml = r#"
            [oracle]
            mode = "bridge"
            url = "http://127.0.0.1:8001/v1/messages"
            format = "anthropic"
        "#;
        let parsed: TomlConfig = toml::from_str(toml).unwrap();
        let oracle = OracleConfig::from_toml(&parsed.oracle);
        match oracle.backend(std::path::Path::new("/ws")).unwrap() {
            OracleBackend::Bridge(bridge) => {
                assert_eq!(bridge.url, "http://127.0.0.1:8001/v1/messages");
                assert_eq!(bridge.format, BridgeFormat::AnthropicMessages);
            }
            other => panic!("expected bridge, got {other:?}"),
        }
        assert!(!OracleConfig::default().is_enabled());
    }
}
