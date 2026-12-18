//! Per-model profiles: context window, max output, tool support, prompt
//! cache support, and pricing. The stateless loop uses the profile to size
//! its packet budget, to cap `max_tokens`, and to fall back to the text
//! protocol for models without native tool support.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Cost per million tokens, in USD.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_per_1m: f64,
    pub cached_per_1m: f64,
    pub output_per_1m: f64,
}

impl ModelPricing {
    pub fn estimate_cost_usd(&self, uncached_in: u64, cached_in: u64, output: u64) -> f64 {
        (uncached_in as f64 * self.input_per_1m
            + cached_in as f64 * self.cached_per_1m
            + output as f64 * self.output_per_1m)
            / 1_000_000.0
    }

    pub fn builtin_for_model(model: &str) -> Option<Self> {
        let is_local = model.trim().to_ascii_lowercase().starts_with("ollama");
        if is_local {
            // Everything served by Ollama is free.
            return Some(ModelPricing::free());
        }
        builtin_profile(model, false).map(|profile| profile.pricing)
    }

    pub fn free() -> Self {
        Self::default()
    }
}

/// Coarse capability class the user picks when selecting a model. It is the
/// fallback source for every profile parameter when no explicit
/// `[models.profiles]` entry matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelClass {
    Weak,
    Medium,
    Strong,
    Frontier,
}

impl ModelClass {
    pub const ALL: [ModelClass; 4] = [
        ModelClass::Weak,
        ModelClass::Medium,
        ModelClass::Strong,
        ModelClass::Frontier,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Weak => "weak",
            Self::Medium => "medium",
            Self::Strong => "strong",
            Self::Frontier => "frontier",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "weak" | "small" | "tiny" | "low" => Some(Self::Weak),
            "medium" | "mid" | "normal" | "balanced" => Some(Self::Medium),
            "strong" | "large" | "big" | "high" => Some(Self::Strong),
            "frontier" | "huge" | "max" | "xl" => Some(Self::Frontier),
            _ => None,
        }
    }

    /// Base profile for this class. Explicit per-model overrides are applied
    /// afterwards and win.
    pub fn profile(self, is_local: bool) -> ModelProfile {
        let (window, output) = match self {
            Self::Weak => (16_384, 4_096),
            Self::Medium => (131_072, 16_384),
            Self::Strong => (200_000, 64_000),
            Self::Frontier => (1_000_000, 64_000),
        };
        let pricing = if is_local {
            ModelPricing::free()
        } else {
            match self {
                Self::Weak => ModelPricing {
                    input_per_1m: 0.10,
                    cached_per_1m: 0.025,
                    output_per_1m: 0.40,
                },
                Self::Medium => ModelPricing {
                    input_per_1m: 1.0,
                    cached_per_1m: 0.25,
                    output_per_1m: 4.0,
                },
                Self::Strong => ModelPricing {
                    input_per_1m: 3.0,
                    cached_per_1m: 0.75,
                    output_per_1m: 15.0,
                },
                Self::Frontier => ModelPricing {
                    input_per_1m: 5.0,
                    cached_per_1m: 1.25,
                    output_per_1m: 25.0,
                },
            }
        };
        ModelProfile {
            context_window: window,
            max_output_tokens: output,
            supports_tools: true,
            supports_prompt_cache: !is_local,
            pricing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelProfile {
    pub context_window: usize,
    pub max_output_tokens: usize,
    pub supports_tools: bool,
    pub supports_prompt_cache: bool,
    pub pricing: ModelPricing,
}

/// User-supplied corrections for a single model, keyed by name fragment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelProfileOverride {
    #[serde(default)]
    pub context_window: Option<usize>,
    #[serde(default, alias = "max_output")]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    #[serde(default)]
    pub supports_prompt_cache: Option<bool>,
    #[serde(default)]
    pub input_per_1m: Option<f64>,
    #[serde(default)]
    pub cached_per_1m: Option<f64>,
    #[serde(default)]
    pub output_per_1m: Option<f64>,
}

impl ModelProfileOverride {
    fn apply(self, profile: &mut ModelProfile) {
        if let Some(window) = self.context_window {
            profile.context_window = window;
        }
        if let Some(output) = self.max_output_tokens {
            profile.max_output_tokens = output;
        }
        if let Some(tools) = self.supports_tools {
            profile.supports_tools = tools;
        }
        if let Some(cache) = self.supports_prompt_cache {
            profile.supports_prompt_cache = cache;
        }
        if let Some(price) = self.input_per_1m {
            profile.pricing.input_per_1m = price;
        }
        if let Some(price) = self.cached_per_1m {
            profile.pricing.cached_per_1m = price;
        }
        if let Some(price) = self.output_per_1m {
            profile.pricing.output_per_1m = price;
        }
    }
}

/// `"ollama/qwen2.5-coder:14b"` → `"qwen2.5-coder"`.
pub fn short_model_name(model: &str) -> &str {
    let short = model.rsplit('/').next().unwrap_or(model);
    short.split(':').next().unwrap_or(short).trim()
}

fn free(window: usize, output: usize) -> ModelProfile {
    ModelProfile {
        context_window: window,
        max_output_tokens: output,
        supports_tools: true,
        supports_prompt_cache: false,
        pricing: ModelPricing::free(),
    }
}

fn priced(
    window: usize,
    output: usize,
    input_per_1m: f64,
    cached_per_1m: f64,
    output_per_1m: f64,
) -> ModelProfile {
    ModelProfile {
        context_window: window,
        max_output_tokens: output,
        supports_tools: true,
        supports_prompt_cache: true,
        pricing: ModelPricing {
            input_per_1m,
            cached_per_1m,
            output_per_1m,
        },
    }
}

/// Built-in profile for a known model name. `is_local` selects the
/// Ollama-style entry for models that are also served remotely.
pub fn builtin_profile(model: &str, is_local: bool) -> Option<ModelProfile> {
    let short = short_model_name(model);
    let lower = short.to_ascii_lowercase();

    if is_local {
        // Ollama serves a small default context window unless num_ctx is
        // raised; local models never have prompt cache or token cost.
        if lower.starts_with("qwen3-coder") || lower.starts_with("qwen3") {
            return Some(free(16_384, 8_192));
        }
        if lower.starts_with("qwen2.5-coder") || lower.starts_with("qwen2.5") {
            return Some(free(16_384, 8_192));
        }
        if lower.starts_with("deepseek-r1") {
            return Some(ModelProfile {
                supports_tools: false,
                ..free(8_192, 8_192)
            });
        }
        return None;
    }

    if lower.starts_with("gpt-5") {
        return Some(priced(400_000, 128_000, 1.25, 0.125, 10.0));
    }
    if lower.starts_with("gpt-4.1-nano") {
        return Some(priced(1_000_000, 32_768, 0.10, 0.025, 0.40));
    }
    if lower.starts_with("gpt-4.1-mini") {
        return Some(priced(1_000_000, 32_768, 0.40, 0.10, 1.60));
    }
    if lower.starts_with("gpt-4.1") {
        return Some(priced(1_000_000, 32_768, 2.0, 0.50, 8.0));
    }
    if lower.starts_with("gpt-4o-mini") {
        return Some(priced(128_000, 16_384, 0.15, 0.075, 0.60));
    }
    if lower.starts_with("gpt-4o") {
        return Some(priced(128_000, 16_384, 2.50, 1.25, 10.0));
    }
    if lower.starts_with("o1") || lower.starts_with("o3") || lower.starts_with("o4-mini") {
        return Some(priced(200_000, 100_000, 2.0, 0.50, 8.0));
    }
    if lower.starts_with("claude-opus") {
        return Some(priced(200_000, 32_000, 15.0, 1.50, 75.0));
    }
    if lower.starts_with("claude-sonnet") {
        return Some(priced(200_000, 64_000, 3.0, 0.30, 15.0));
    }
    if lower.starts_with("claude-haiku") {
        return Some(priced(200_000, 64_000, 1.0, 0.10, 5.0));
    }
    if lower.starts_with("gemini-") || lower.starts_with("gemini_") {
        if lower.contains("pro") {
            return Some(priced(1_000_000, 65_536, 1.25, 0.31, 10.0));
        }
        if lower.contains("flash-lite") {
            // gemini-2.5-flash-lite list price (the -latest alias resolves to it).
            return Some(priced(1_000_000, 65_536, 0.10, 0.025, 0.40));
        }
        return Some(priced(1_000_000, 65_536, 0.30, 0.075, 2.50));
    }
    if lower.starts_with("deepseek-reasoner") {
        return Some(priced(64_000, 8_192, 0.55, 0.07, 2.19));
    }
    if lower.starts_with("deepseek-chat") || lower.starts_with("deepseek-v3") {
        return Some(priced(64_000, 8_192, 0.27, 0.07, 1.10));
    }
    if lower.starts_with("deepseek-r1") {
        return Some(ModelProfile {
            supports_tools: false,
            ..priced(64_000, 8_192, 0.55, 0.07, 2.19)
        });
    }
    if lower.starts_with("kimi-k2") {
        return Some(priced(256_000, 8_192, 0.60, 0.15, 2.50));
    }
    if lower.starts_with("glm-4") {
        return Some(priced(128_000, 16_384, 0.60, 0.11, 2.20));
    }
    None
}

fn generic_profile(provider_window: Option<usize>, is_local: bool) -> ModelProfile {
    let window = provider_window.unwrap_or(if is_local { 8_192 } else { 131_072 });
    let output = if is_local { window.min(4_096) } else { 8_192 };
    free(window, output)
}

/// Context window from the shared C core's embedded models.dev catalog
/// (`models_db.c`), or 0 when the catalog has no entry.
pub fn catalog_context_window(model: &str) -> usize {
    #[cfg(feature = "lts")]
    {
        // The frozen Rust line has no embedded model catalog; callers fall
        // back to the provider window.
        let _ = model;
        0
    }
    #[cfg(not(feature = "lts"))]
    {
        colo_core_sys::catalog_context_window(model).max(0) as usize
    }
}

fn override_matches(key: &str, model: &str) -> bool {
    let key = key.to_ascii_lowercase();
    let short = short_model_name(model).to_ascii_lowercase();
    let full = model.to_ascii_lowercase();
    key == full || key == short || short.starts_with(key.as_str()) || full.starts_with(key.as_str())
}

/// Resolve the effective profile: config overrides first (exact or prefix
/// match on the model name), then the built-in registry, then a generic
/// profile derived from the provider window.
pub fn resolve_model_profile(
    model: &str,
    provider_window: Option<usize>,
    is_local: bool,
    overrides: &HashMap<String, ModelProfileOverride>,
    class: Option<ModelClass>,
) -> ModelProfile {
    // Priority: user's class choice -> built-in registry -> shared model
    // catalog -> generic window. Explicit `[models.profiles]` entries are
    // applied last and win over all.
    let catalog_window = if class.is_none() && !is_local && builtin_profile(model, false).is_none()
    {
        let window = catalog_context_window(model);
        (window >= 4_096).then_some(window)
    } else {
        None
    };
    let mut profile = match class {
        Some(class) => class.profile(is_local),
        None => match builtin_profile(model, is_local) {
            Some(profile) => profile,
            None => {
                let mut profile = generic_profile(provider_window, is_local);
                if let Some(window) = catalog_window {
                    profile.context_window = window;
                }
                profile
            }
        },
    };
    // A provider window is a hard fact for local runtimes (it is the num_ctx
    // we actually send) and the only signal when no class was chosen. For a
    // remote model with an explicit class it is just a provider-kind guess
    // (128k for openai-compat), so it must not silently shrink a frontier
    // preset to a fifth of its window. A catalog hit is more specific than
    // the provider default, so it is not shrunk either.
    if let Some(window) = provider_window
        && (class.is_none() || is_local)
        && catalog_window.is_none()
    {
        profile.context_window = profile.context_window.min(window);
    }
    let mut keys: Vec<&String> = overrides.keys().collect();
    keys.sort_by_key(|key| key.len());
    for key in keys {
        if override_matches(key, model) {
            overrides[key].apply(&mut profile);
        }
    }
    if is_local {
        profile.supports_prompt_cache = false;
    }
    profile.context_window = profile.context_window.max(1);
    profile.max_output_tokens = profile.max_output_tokens.max(1);
    profile
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_remote_profiles() {
        let gpt4o = builtin_profile("openai/gpt-4o", false).unwrap();
        assert_eq!(gpt4o.context_window, 128_000);
        assert_eq!(gpt4o.max_output_tokens, 16_384);
        assert!(gpt4o.pricing.input_per_1m > 0.0);

        let sonnet = builtin_profile("claude-sonnet-4-20250514", false).unwrap();
        assert_eq!(sonnet.context_window, 200_000);

        assert!(builtin_profile("unknown-model-x", false).is_none());
    }

    #[test]
    fn builtin_local_profiles() {
        let local = builtin_profile("qwen2.5-coder:14b", true).unwrap();
        assert_eq!(local.context_window, 16_384);
        assert_eq!(local.pricing.input_per_1m, 0.0);
        assert!(!local.supports_prompt_cache);

        let r1 = builtin_profile("deepseek-r1:7b", true).unwrap();
        assert!(!r1.supports_tools);
    }

    #[test]
    fn catalog_fills_the_window_for_unknown_models() {
        let overrides = HashMap::new();
        // In the shared models.dev catalog, not in trine's hand-written set.
        let profile = resolve_model_profile(
            "deepseek-v4.1-flash-1214",
            Some(128_000),
            false,
            &overrides,
            None,
        );
        #[cfg(not(feature = "lts"))]
        assert!(
            profile.context_window > 128_000,
            "catalog window must beat the provider default: {}",
            profile.context_window
        );
        #[cfg(feature = "lts")]
        assert_eq!(
            profile.context_window, 128_000,
            "the frozen Rust line has no embedded catalog"
        );
        let fallback = resolve_model_profile(
            "totally-unknown-model-xyz",
            Some(128_000),
            false,
            &overrides,
            None,
        );
        assert_eq!(fallback.context_window, 128_000);
        // Local runtimes use num_ctx, never the catalog.
        let local = resolve_model_profile(
            "deepseek-v4.1-flash-1214",
            Some(8_192),
            true,
            &overrides,
            None,
        );
        assert_eq!(local.context_window, 8_192);
        // An explicit class still wins.
        let class = resolve_model_profile(
            "deepseek-v4.1-flash-1214",
            Some(128_000),
            false,
            &overrides,
            Some(ModelClass::Weak),
        );
        assert_eq!(class.context_window, 16_384);
    }

    #[test]
    fn overrides_win_and_prefix_match() {
        let mut overrides = HashMap::new();
        overrides.insert(
            "qwen2.5-coder".to_string(),
            ModelProfileOverride {
                context_window: Some(8_192),
                max_output_tokens: Some(4_096),
                ..Default::default()
            },
        );
        let profile = resolve_model_profile(
            "ollama/qwen2.5-coder:14b",
            Some(16_384),
            true,
            &overrides,
            None,
        );
        assert_eq!(profile.context_window, 8_192);
        assert_eq!(profile.max_output_tokens, 4_096);
    }

    #[test]
    fn provider_window_caps_remote_profiles() {
        let profile = resolve_model_profile("gpt-4o", Some(32_768), false, &HashMap::new(), None);
        assert_eq!(profile.context_window, 32_768);
    }

    #[test]
    fn explicit_class_wins_over_a_provider_kind_default() {
        // Remote: the 128k openai-compat default must not shrink frontier.
        let frontier = resolve_model_profile(
            "mystery",
            Some(128_000),
            false,
            &HashMap::new(),
            Some(ModelClass::Frontier),
        );
        assert_eq!(frontier.context_window, 1_000_000);

        // Local: the runtime window stays a hard cap (it is sent as num_ctx).
        let local = resolve_model_profile(
            "mystery",
            Some(8_192),
            true,
            &HashMap::new(),
            Some(ModelClass::Frontier),
        );
        assert_eq!(local.context_window, 8_192);

        // An explicit profile override still wins over the class.
        let mut overrides = HashMap::new();
        overrides.insert(
            "mystery".to_string(),
            ModelProfileOverride {
                context_window: Some(64_000),
                ..Default::default()
            },
        );
        let capped = resolve_model_profile(
            "mystery",
            Some(128_000),
            false,
            &overrides,
            Some(ModelClass::Frontier),
        );
        assert_eq!(capped.context_window, 64_000);
    }

    #[test]
    fn generic_falls_back_to_provider_window() {
        let remote =
            resolve_model_profile("mystery/model", Some(131_072), false, &HashMap::new(), None);
        assert_eq!(remote.context_window, 131_072);
        assert_eq!(remote.max_output_tokens, 8_192);

        let local = resolve_model_profile("mystery", Some(4_096), true, &HashMap::new(), None);
        assert_eq!(local.context_window, 4_096);
        assert!(!local.supports_prompt_cache);
    }

    #[test]
    fn class_sets_parameters_and_explicit_overrides_still_win() {
        let weak = resolve_model_profile(
            "mystery",
            Some(1_000_000),
            false,
            &HashMap::new(),
            Some(ModelClass::Weak),
        );
        assert_eq!(weak.context_window, 16_384);
        assert_eq!(weak.max_output_tokens, 4_096);
        assert!(weak.supports_prompt_cache);

        let strong = resolve_model_profile(
            "mystery",
            None,
            false,
            &HashMap::new(),
            Some(ModelClass::Strong),
        );
        assert_eq!(strong.context_window, 200_000);
        assert_eq!(strong.max_output_tokens, 64_000);

        let frontier = resolve_model_profile(
            "mystery",
            None,
            false,
            &HashMap::new(),
            Some(ModelClass::Frontier),
        );
        assert_eq!(frontier.context_window, 1_000_000);
        assert_eq!(frontier.max_output_tokens, 64_000);

        let local = resolve_model_profile(
            "mystery",
            None,
            true,
            &HashMap::new(),
            Some(ModelClass::Medium),
        );
        assert!(!local.supports_prompt_cache);
        assert_eq!(local.pricing.input_per_1m, 0.0);

        let mut overrides = HashMap::new();
        overrides.insert(
            "mystery".to_string(),
            ModelProfileOverride {
                context_window: Some(8_192),
                ..Default::default()
            },
        );
        let capped =
            resolve_model_profile("mystery", None, false, &overrides, Some(ModelClass::Strong));
        assert_eq!(capped.context_window, 8_192, "explicit override wins");
    }

    #[test]
    fn short_name_strips_provider_and_tag() {
        assert_eq!(
            short_model_name("ollama/qwen2.5-coder:14b"),
            "qwen2.5-coder"
        );
        assert_eq!(short_model_name("gpt-4o"), "gpt-4o");
    }
}
