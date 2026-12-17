//! Prompt-cache discipline: pin the system prompt and tool schemas for the
//! lifetime of an epoch and decide whether warming the cache is
//! economically worthwhile.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::core::context::estimate_tokens;
use crate::core::model_profiles::ModelPricing;
use crate::core::types::ToolDefinition;

/// Anthropic caches prefixes of at least 1024 tokens by default. The warmer
/// requires a prefix no smaller than this before considering a write.
pub const MIN_CACHEABLE_PREFIX_TOKENS: usize = 1024;
/// Cache writes typically cost 1.25× the base input price.
pub const CACHE_WRITE_PREMIUM: f64 = 0.25;

/// Immutable system prompt + tool schema snapshot pinned for one epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedPrompt {
    pub system_prompt: String,
    pub tools: Vec<ToolDefinition>,
}

impl PinnedPrompt {
    pub fn new(system_prompt: impl Into<String>, mut tools: Vec<ToolDefinition>) -> Self {
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            system_prompt: system_prompt.into(),
            tools,
        }
    }

    pub fn matches(&self, system_prompt: &str, tools: &[ToolDefinition]) -> bool {
        if self.system_prompt != system_prompt || self.tools.len() != tools.len() {
            return false;
        }
        let mut sorted: Vec<&ToolDefinition> = tools.iter().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        self.tools
            .iter()
            .zip(sorted)
            .all(|(pinned, current)| pinned == current)
    }

    pub fn fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.system_prompt.hash(&mut hasher);
        for tool in &self.tools {
            tool.name.hash(&mut hasher);
            tool.description.hash(&mut hasher);
            tool.parameters.to_string().hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Estimated token cost of the stable prefix (system + schemas).
    pub fn prefix_tokens(&self) -> usize {
        let tools = serde_json::to_string(&self.tools).unwrap_or_default();
        estimate_tokens(&self.system_prompt) + estimate_tokens(&tools)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WarmerDecision {
    pub warm: bool,
    pub prefix_tokens: usize,
    pub expected_reads: u32,
    pub savings_usd: f64,
    pub write_cost_usd: f64,
}

/// Decide whether paying the cache-write premium is worthwhile for a prefix
/// that is expected to be read `expected_reads` times. Warming is only
/// enabled when expected savings strictly exceed write cost and the prefix
/// is large enough to be cacheable.
pub fn decide_cache_warmer(
    prefix_tokens: usize,
    expected_reads: u32,
    pricing: &ModelPricing,
) -> WarmerDecision {
    let cacheable = prefix_tokens >= MIN_CACHEABLE_PREFIX_TOKENS;
    let input = pricing.input_per_1m;
    let cached = pricing.cached_per_1m;
    let savings_per_read = ((input - cached).max(0.0) * prefix_tokens as f64) / 1_000_000.0;
    let write_cost = (input * CACHE_WRITE_PREMIUM * prefix_tokens as f64) / 1_000_000.0;
    let savings = savings_per_read * expected_reads.saturating_sub(1) as f64;
    let warm = cacheable && input > cached && expected_reads >= 2 && savings > write_cost;
    WarmerDecision {
        warm,
        prefix_tokens,
        expected_reads,
        savings_usd: savings,
        write_cost_usd: write_cost,
    }
}

/// Stable cache-routing key for a session. Providers that support a
/// `prompt_cache_key` use it to keep a session's requests on the same cache
/// shard; it deliberately contains no epoch or step, so compaction does not
/// change it (Colosseum's warm KV-cache epochs).
pub fn prompt_cache_key(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        "trine".to_string()
    } else {
        format!("trine-{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model_profiles::ModelPricing;

    fn tool(name: &str, desc: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: desc.into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    #[test]
    fn pinning_is_stable_and_matches_reordered_tools() {
        let pinned = PinnedPrompt::new("system", vec![tool("read", "a"), tool("bash", "b")]);
        assert!(pinned.matches("system", &[tool("bash", "b"), tool("read", "a")]));
        assert!(!pinned.matches("other", &[tool("bash", "b"), tool("read", "a")]));
        assert!(!pinned.matches("system", &[tool("bash", "b")]));
        let changed = PinnedPrompt::new("system", vec![tool("read", "A"), tool("bash", "b")]);
        assert_ne!(pinned.fingerprint(), changed.fingerprint());
        assert!(pinned.prefix_tokens() >= 1);
    }

    #[test]
    fn prompt_cache_key_is_stable_across_epochs() {
        let key = prompt_cache_key("sess-hybrid-123-456");
        assert_eq!(key, prompt_cache_key("sess-hybrid-123-456"));
        assert!(key.starts_with("trine-sess-hybrid"));
        assert!(!key.contains("epoch"));
        assert_eq!(prompt_cache_key("  "), "trine");
    }

    #[test]
    fn warmer_requires_prefix_and_positive_economics() {
        let pricing = ModelPricing {
            input_per_1m: 3.0,
            cached_per_1m: 0.3,
            output_per_1m: 15.0,
        };
        // Tiny prefix is never warmed even with many reads.
        assert!(!decide_cache_warmer(512, 10, &pricing).warm);
        // Single read cannot recoup the write premium.
        assert!(!decide_cache_warmer(8_000, 1, &pricing).warm);
        // Two reads: saving per extra read = 2.7/1M * 8000 = 0.0216 > write
        // premium 0.75/1M * 8000 = 0.006 → warm.
        let decision = decide_cache_warmer(8_000, 2, &pricing);
        assert!(decision.warm, "{decision:?}");
        assert!(decision.savings_usd > decision.write_cost_usd);
        // Free local models have no economic benefit.
        let free = ModelPricing::free();
        assert!(!decide_cache_warmer(50_000, 20, &free).warm);
        // A model with no cache discount cannot benefit.
        let no_discount = ModelPricing {
            input_per_1m: 2.0,
            cached_per_1m: 2.0,
            output_per_1m: 4.0,
        };
        assert!(!decide_cache_warmer(50_000, 20, &no_discount).warm);
    }
}
