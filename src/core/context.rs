use serde::{Deserialize, Serialize};

use crate::core::ledger::{LedgerLimits, StateLedger};
use crate::core::types::{ContentBlock, Message, Role, ToolDefinition};
use crate::providers::ProviderRequest;

pub const TRUNCATION_MARKER: &str = "[truncated to fit budget]";
const MIN_SLICE_TOKENS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BudgetProfile {
    TightTpm,
    #[default]
    Balanced,
    TightRpm,
}

impl BudgetProfile {
    pub fn token_budget(self) -> usize {
        match self {
            BudgetProfile::TightTpm => 2_500,
            BudgetProfile::Balanced => 4_500,
            BudgetProfile::TightRpm => 10_000,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "tight-tpm" | "tight_tpm" | "tighttpm" => Some(BudgetProfile::TightTpm),
            "balanced" | "default" => Some(BudgetProfile::Balanced),
            "tight-rpm" | "tight_rpm" | "tightrpm" => Some(BudgetProfile::TightRpm),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            BudgetProfile::TightTpm => "tight-tpm",
            BudgetProfile::Balanced => "balanced",
            BudgetProfile::TightRpm => "tight-rpm",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextSlice {
    FileLines {
        path: String,
        start_line: usize,
        end_line: usize,
        hashlined_body: String,
        #[serde(default)]
        pinned: bool,
    },
    AstOutline {
        path: String,
        signatures: Vec<String>,
    },
    GitDiff {
        stat: String,
        patch: String,
    },
    CommandTail {
        command: String,
        exit_code: i32,
        tail: String,
        artifact_path: Option<String>,
    },
    RagNote {
        source: String,
        relevance: f32,
        text: String,
    },
}

impl ContextSlice {
    pub fn priority_rank(&self) -> u8 {
        match self {
            ContextSlice::CommandTail { exit_code, .. } if *exit_code != 0 => 0,
            ContextSlice::FileLines { .. } => 1,
            ContextSlice::CommandTail { .. } => 2,
            ContextSlice::GitDiff { .. } => 3,
            ContextSlice::AstOutline { .. } => 4,
            ContextSlice::RagNote { .. } => 5,
        }
    }

    pub fn render(&self) -> String {
        match self {
            ContextSlice::FileLines {
                path,
                start_line,
                end_line,
                hashlined_body,
                ..
            } => {
                let range = if *start_line == 0 {
                    String::new()
                } else {
                    format!(" (lines {start_line}-{end_line})")
                };
                format!("## FileLines: {path}{range}\n{hashlined_body}")
            }
            ContextSlice::AstOutline { path, signatures } => {
                let mut out = format!("## AstOutline: {path}\n");
                for signature in signatures {
                    out.push_str("  ");
                    out.push_str(signature.trim_end());
                    out.push('\n');
                }
                out
            }
            ContextSlice::GitDiff { stat, patch } => {
                let mut out = String::from("## GitDiff\n");
                if !stat.trim().is_empty() {
                    out.push_str(stat.trim_end());
                    out.push('\n');
                }
                out.push_str(patch.trim_end());
                out
            }
            ContextSlice::CommandTail {
                command,
                exit_code,
                tail,
                artifact_path,
            } => {
                let mut out = format!("## CommandTail: {command} (exit {exit_code})\n");
                out.push_str(tail.trim_end());
                if let Some(path) = artifact_path {
                    out.push_str(&format!("\n[full log: {path}]"));
                }
                out
            }
            ContextSlice::RagNote {
                source,
                relevance,
                text,
            } => format!("## RagNote: {source} (relevance {relevance:.2})\n{text}"),
        }
    }

    pub fn body(&self) -> &str {
        match self {
            ContextSlice::FileLines { hashlined_body, .. } => hashlined_body,
            ContextSlice::AstOutline { .. } => "",
            ContextSlice::GitDiff { patch, .. } => patch,
            ContextSlice::CommandTail { tail, .. } => tail,
            ContextSlice::RagNote { text, .. } => text,
        }
    }

    pub fn with_body_truncated(&self, max_chars: usize) -> ContextSlice {
        let mut cloned = self.clone();
        match &mut cloned {
            ContextSlice::FileLines { hashlined_body, .. } => {
                *hashlined_body = truncate_with_marker(hashlined_body, max_chars);
            }
            ContextSlice::AstOutline { signatures, .. } => {
                let total = signatures.len();
                let mut kept = Vec::new();
                let mut used = 0usize;
                for signature in signatures.iter() {
                    let cost = signature.chars().count() + 1;
                    if used + cost > max_chars {
                        break;
                    }
                    used += cost;
                    kept.push(signature.clone());
                }
                // Only mark a truncation when something was actually dropped.
                if kept.len() < total {
                    kept.push(format!("… {TRUNCATION_MARKER}"));
                }
                *signatures = kept;
            }
            ContextSlice::GitDiff { patch, .. } => {
                *patch = truncate_with_marker(patch, max_chars);
            }
            ContextSlice::CommandTail { tail, .. } => {
                *tail = truncate_with_marker(tail, max_chars);
            }
            ContextSlice::RagNote { text, .. } => {
                *text = truncate_with_marker(text, max_chars);
            }
        }
        cloned
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContextTier {
    Pinned,
    Diagnostics,
    Recent,
    Retrieval,
    Notes,
}

impl ContextTier {
    pub const ALL: [ContextTier; 5] = [
        ContextTier::Pinned,
        ContextTier::Diagnostics,
        ContextTier::Recent,
        ContextTier::Retrieval,
        ContextTier::Notes,
    ];

    /// Incremental share of the available packet budget. Shares are summed
    /// into cumulative caps by [`ContextAssembler`], so unused earlier budget
    /// flows to later tiers.
    pub fn share_percent(self) -> usize {
        match self {
            ContextTier::Pinned => 30,
            ContextTier::Diagnostics => 25,
            ContextTier::Recent => 20,
            ContextTier::Retrieval => 15,
            ContextTier::Notes => 10,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ContextTier::Pinned => "pinned",
            ContextTier::Diagnostics => "diagnostics",
            ContextTier::Recent => "recent",
            ContextTier::Retrieval => "retrieval",
            ContextTier::Notes => "notes",
        }
    }
}

/// Limits that scale with the packet budget instead of staying fixed for
/// every model and every window size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextLimits {
    pub recent_reads: usize,
    pub recent_read_tokens: usize,
    pub observations: usize,
    pub observation_tail_chars: usize,
    pub git_diff_lines: usize,
    pub error_tail_chars: usize,
    pub failed_record_chars: usize,
    pub max_failed_attempts: usize,
    pub max_confirmed_facts: usize,
    pub max_chronology_chars: usize,
    pub prefetch_limit: usize,
    pub recent_prompts: usize,
    pub recent_prompt_chars: usize,
    pub oracle_note_chars: usize,
}

impl ContextLimits {
    pub fn for_budget(tokens: usize) -> Self {
        let tokens = tokens.max(1);
        Self {
            recent_reads: (tokens / 1_500).clamp(3, 8),
            recent_read_tokens: (tokens * 35 / 100).clamp(1_400, 24_000),
            observations: (tokens / 700).clamp(8, 32),
            observation_tail_chars: (tokens / 2).clamp(2_000, 12_000),
            git_diff_lines: (tokens / 100).clamp(40, 600),
            error_tail_chars: (tokens / 8).clamp(240, 4_000),
            failed_record_chars: (tokens / 24).clamp(120, 1_000),
            max_failed_attempts: (tokens / 1_000).clamp(8, 24),
            max_confirmed_facts: (tokens / 500).clamp(16, 64),
            max_chronology_chars: (tokens / 4).clamp(1_000, 8_000),
            prefetch_limit: (tokens / 1_500).clamp(4, 16),
            recent_prompts: (tokens / 1_500).clamp(3, 8),
            recent_prompt_chars: (tokens / 30).clamp(200, 600),
            oracle_note_chars: (tokens / 4).clamp(1_200, 6_000),
        }
    }

    pub fn ledger(self) -> LedgerLimits {
        LedgerLimits {
            max_failed_attempts: self.max_failed_attempts,
            error_tail_chars: self.error_tail_chars,
            failed_record_chars: self.failed_record_chars,
            max_confirmed_facts: self.max_confirmed_facts,
            max_chronology_chars: self.max_chronology_chars,
        }
    }
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self::for_budget(BudgetProfile::Balanced.token_budget())
    }
}

impl ContextSlice {
    pub fn tier(&self) -> ContextTier {
        match self {
            ContextSlice::FileLines { pinned: true, .. } => ContextTier::Pinned,
            ContextSlice::CommandTail { exit_code, .. } if *exit_code != 0 => {
                ContextTier::Diagnostics
            }
            ContextSlice::FileLines { .. }
            | ContextSlice::GitDiff { .. }
            | ContextSlice::CommandTail { .. } => ContextTier::Recent,
            ContextSlice::AstOutline { .. } => ContextTier::Retrieval,
            ContextSlice::RagNote { source, .. } => {
                if source.starts_with("recent user turns") {
                    ContextTier::Notes
                } else {
                    ContextTier::Retrieval
                }
            }
        }
    }

    pub fn with_pinned(mut self, pinned: bool) -> Self {
        if let ContextSlice::FileLines {
            pinned: current, ..
        } = &mut self
        {
            *current = pinned;
        }
        self
    }
}

/// Merge overlapping/adjacent line ranges of the same file and drop exact
/// duplicate non-file slices. Keeps the packet compact before budgeting.
pub fn dedupe_and_merge(slices: Vec<ContextSlice>) -> Vec<ContextSlice> {
    use std::collections::{BTreeMap, HashSet};

    let mut files: BTreeMap<String, Vec<ContextSlice>> = BTreeMap::new();
    let mut others = Vec::new();
    let mut seen = HashSet::new();

    for slice in slices {
        match slice {
            ContextSlice::FileLines { ref path, .. } => {
                files.entry(path.clone()).or_default().push(slice);
            }
            other => {
                let key = other.render();
                if seen.insert(key) {
                    others.push(other);
                }
            }
        }
    }

    let mut merged = Vec::new();
    for (_, mut group) in files {
        group.sort_by_key(|slice| match slice {
            ContextSlice::FileLines { start_line, .. } => *start_line,
            _ => 0,
        });
        let mut current: Option<ContextSlice> = None;
        for slice in group {
            match current.take() {
                None => current = Some(slice),
                Some(previous) => {
                    if let Some(combined) = merge_file_lines(&previous, &slice) {
                        current = Some(combined);
                    } else {
                        merged.push(previous);
                        current = Some(slice);
                    }
                }
            }
        }
        if let Some(slice) = current {
            merged.push(slice);
        }
    }
    merged.extend(others);
    merged
}

fn merge_file_lines(a: &ContextSlice, b: &ContextSlice) -> Option<ContextSlice> {
    let ContextSlice::FileLines {
        path,
        start_line: a_start,
        end_line: a_end,
        hashlined_body: a_body,
        pinned: a_pinned,
    } = a
    else {
        return None;
    };
    let ContextSlice::FileLines {
        start_line: b_start,
        end_line: b_end,
        hashlined_body: b_body,
        pinned: b_pinned,
        ..
    } = b
    else {
        return None;
    };
    if *a_start == 0 || *b_start == 0 {
        return None;
    }
    let overlap_or_adjacent =
        *a_start <= b_end.saturating_add(1) && *b_start <= a_end.saturating_add(1);
    if !overlap_or_adjacent {
        return None;
    }
    let mut lines = parse_hashlines(a_body)?;
    for (number, line) in parse_hashlines(b_body)? {
        lines.insert(number, line);
    }
    let start_line = (*a_start).min(*b_start);
    let end_line = (*a_end).max(*b_end);
    let hashlined_body = lines.into_values().collect::<Vec<_>>().join("\n");
    Some(ContextSlice::FileLines {
        path: path.clone(),
        start_line,
        end_line,
        hashlined_body,
        pinned: *a_pinned || *b_pinned,
    })
}

fn parse_hashlines(body: &str) -> Option<std::collections::BTreeMap<usize, String>> {
    let mut lines = std::collections::BTreeMap::new();
    for line in body.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("---") && !trimmed.contains('#') {
            continue;
        }
        let (anchor, _) = trimmed.split_once(':')?;
        let (number, _) = anchor.split_once('#')?;
        let number: usize = number.trim().parse().ok()?;
        lines.insert(number, trimmed.to_string());
    }
    if lines.is_empty() { None } else { Some(lines) }
}

pub fn estimate_tokens(text: &str) -> usize {
    (text.len() / 4).max(1)
}

pub const OUTLINE_SYMBOL_CAP: usize = 30;

pub fn goal_terms(goal: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut rest = goal;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        push_goal_term(&mut terms, &after[..end]);
        rest = &after[end + 1..];
    }
    for raw in goal.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        push_goal_term(&mut terms, raw);
    }
    terms.truncate(24);
    terms
}

fn push_goal_term(terms: &mut Vec<String>, raw: &str) {
    let token = raw.trim().to_lowercase();
    if token.chars().count() < 3 || terms.contains(&token) {
        return;
    }
    terms.push(token);
}

pub fn rank_outline_signatures(signatures: &[String], goal: &str, cap: usize) -> Vec<String> {
    let cap = cap.max(1);
    let terms = goal_terms(goal);
    let mut scored: Vec<(usize, usize)> = signatures
        .iter()
        .enumerate()
        .map(|(index, signature)| {
            let lowered = signature.to_lowercase();
            let score = terms
                .iter()
                .filter(|term| lowered.contains(term.as_str()))
                .count();
            (score, index)
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let kept = scored.len().min(cap);
    let mut out: Vec<String> = scored[..kept]
        .iter()
        .map(|(_, index)| signatures[*index].clone())
        .collect();
    if scored.len() > kept {
        out.push(format!("… (+{} more symbols)", scored.len() - kept));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepPacket {
    pub static_header: String,
    pub ledger: StateLedger,
    pub slices: Vec<ContextSlice>,
    pub step_directive: String,
    pub token_budget: usize,
}

/// Per-step breakdown of the assembled context packet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextStats {
    pub step: u32,
    pub window_tokens: usize,
    pub packet_budget: usize,
    pub packet_used_tokens: usize,
    /// Index into the degradation ladder: 0 = peak budget.
    pub budget_level: usize,
    pub header_tokens: usize,
    pub ledger_tokens: usize,
    pub directive_tokens: usize,
    pub slice_count: usize,
    pub slices: Vec<SliceTierStat>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SliceTierStat {
    pub tier: String,
    pub count: usize,
    pub tokens: usize,
}

impl StepPacket {
    pub fn context_stats(
        &self,
        step: u32,
        window_tokens: usize,
        budget_level: usize,
    ) -> ContextStats {
        let header_tokens = estimate_tokens(&self.static_header);
        let ledger_tokens = estimate_tokens(&self.ledger.render_compact());
        let directive_tokens = estimate_tokens(&self.step_directive);
        let mut tiers: Vec<SliceTierStat> = ContextTier::ALL
            .iter()
            .map(|tier| SliceTierStat {
                tier: tier.label().to_string(),
                count: 0,
                tokens: 0,
            })
            .collect();
        let mut slice_tokens = 0usize;
        for slice in &self.slices {
            let tokens = estimate_tokens(&slice.render());
            slice_tokens += tokens;
            if let Some(stat) = tiers
                .iter_mut()
                .find(|stat| stat.tier == slice.tier().label())
            {
                stat.count += 1;
                stat.tokens += tokens;
            }
        }
        ContextStats {
            step,
            window_tokens,
            packet_budget: self.token_budget,
            packet_used_tokens: header_tokens + ledger_tokens + directive_tokens + slice_tokens,
            budget_level,
            header_tokens,
            ledger_tokens,
            directive_tokens,
            slice_count: self.slices.len(),
            slices: tiers.into_iter().filter(|stat| stat.count > 0).collect(),
        }
    }
}

impl StepPacket {
    pub fn render_user_message(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.ledger.render_compact());
        for slice in &self.slices {
            out.push_str("\n\n");
            out.push_str(&slice.render());
        }
        out.push_str("\n\n## STEP DIRECTIVE\n");
        out.push_str(self.step_directive.trim_end());
        out
    }

    pub fn into_provider_request(
        &self,
        model: impl Into<String>,
        tools: Vec<ToolDefinition>,
        schemaless: bool,
    ) -> ProviderRequest {
        ProviderRequest {
            model: model.into(),
            system_prompt: self.static_header.clone(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: self.render_user_message(),
                }],
                tool_calls: None,
            }],
            tools: if schemaless { Vec::new() } else { tools },
            temperature: None,
            max_tokens: None,
            num_ctx: None,
            allow_failover_replay: true,
            prompt_cache: true,
            native_compaction: false,
            prompt_cache_key: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextAssembler {
    pub budget: BudgetProfile,
}

impl ContextAssembler {
    pub fn new(budget: BudgetProfile) -> Self {
        Self { budget }
    }

    pub fn with_budget(mut self, budget: BudgetProfile) -> Self {
        self.budget = budget;
        self
    }

    pub fn token_budget(&self) -> usize {
        self.budget.token_budget()
    }

    pub fn prefetch_share(&self) -> usize {
        match self.budget {
            BudgetProfile::TightTpm => 500,
            BudgetProfile::Balanced => 1_200,
            BudgetProfile::TightRpm => 2_500,
        }
    }

    pub fn pack_prefetch(&self, slices: Vec<ContextSlice>) -> Vec<ContextSlice> {
        let mut budget = self.prefetch_share();
        let mut ordered: Vec<ContextSlice> = slices
            .into_iter()
            .filter(|slice| {
                matches!(
                    slice,
                    ContextSlice::AstOutline { .. } | ContextSlice::RagNote { .. }
                )
            })
            .collect();
        ordered.sort_by(|a, b| {
            a.priority_rank()
                .cmp(&b.priority_rank())
                .then_with(|| relevance(b).total_cmp(&relevance(a)))
        });

        let mut kept = Vec::new();
        for slice in ordered {
            let tokens = estimate_tokens(&slice.render());
            if tokens <= budget {
                budget -= tokens;
                kept.push(slice);
                continue;
            }
            if budget < MIN_SLICE_TOKENS {
                continue;
            }
            kept.push(slice.with_body_truncated(budget * 4));
            budget = 0;
        }
        kept
    }

    pub fn assemble(
        &self,
        static_header: &str,
        ledger: &StateLedger,
        slices: Vec<ContextSlice>,
        step_directive: &str,
    ) -> StepPacket {
        self.assemble_with_tokens(
            static_header,
            ledger,
            slices,
            step_directive,
            self.token_budget(),
        )
    }

    pub fn assemble_with_tokens(
        &self,
        static_header: &str,
        ledger: &StateLedger,
        slices: Vec<ContextSlice>,
        step_directive: &str,
        budget: usize,
    ) -> StepPacket {
        let overhead = estimate_tokens(static_header)
            + estimate_tokens(&ledger.render_compact())
            + estimate_tokens(step_directive);
        let available = budget.saturating_sub(overhead);

        let mut kept = Vec::new();
        if available >= MIN_SLICE_TOKENS {
            let mut groups: std::collections::BTreeMap<ContextTier, Vec<ContextSlice>> =
                std::collections::BTreeMap::new();
            for slice in dedupe_and_merge(slices) {
                groups.entry(slice.tier()).or_default().push(slice);
            }

            let mut cumulative_percent = 0usize;
            let mut used_by_tiers = 0usize;
            for tier in ContextTier::ALL {
                cumulative_percent += tier.share_percent();
                let cumulative_cap = available.saturating_mul(cumulative_percent) / 100;
                let tier_cap = cumulative_cap.saturating_sub(used_by_tiers);
                let mut remaining = tier_cap;
                let mut list = groups.remove(&tier).unwrap_or_default();
                match tier {
                    ContextTier::Diagnostics => list.reverse(),
                    ContextTier::Retrieval => list.sort_by(|a, b| {
                        relevance(b)
                            .total_cmp(&relevance(a))
                            .then_with(|| a.priority_rank().cmp(&b.priority_rank()))
                    }),
                    _ => {}
                }
                for slice in list {
                    let tokens = estimate_tokens(&slice.render());
                    if tokens == 0 {
                        continue;
                    }
                    if tokens <= remaining {
                        remaining -= tokens;
                        kept.push(slice);
                    } else if remaining >= MIN_SLICE_TOKENS {
                        kept.push(slice.with_body_truncated(remaining * 4));
                        remaining = 0;
                    }
                }
                used_by_tiers += tier_cap.saturating_sub(remaining);
            }
        }

        StepPacket {
            static_header: static_header.to_string(),
            ledger: ledger.clone(),
            slices: kept,
            step_directive: step_directive.to_string(),
            token_budget: budget,
        }
    }
}

/// Fallback ladder for a request that exceeded the model context window.
/// Level 0 is the full peak budget, then 75%, 50%, 38% and 25% of it.
pub const BUDGET_DEGRADE_PERCENT: [u32; 5] = [100, 75, 50, 38, 25];
pub const MIN_PACKET_TOKENS: usize = 512;

pub fn degrade_budget(peak_tokens: usize, level: usize) -> usize {
    let percent = BUDGET_DEGRADE_PERCENT
        .get(level)
        .copied()
        .unwrap_or(*BUDGET_DEGRADE_PERCENT.last().unwrap());
    (peak_tokens.saturating_mul(percent as usize) / 100).max(MIN_PACKET_TOKENS)
}

/// Peak input budget for a provider window. Output and tool schemas are
/// reserved first; `max_packet_tokens` can only lower the result.
pub fn packet_budget_from_window(
    window_tokens: usize,
    tools_tokens: usize,
    reserve_output_tokens: usize,
    max_packet_tokens: Option<usize>,
) -> usize {
    let usable = window_tokens
        .saturating_sub(reserve_output_tokens)
        .saturating_sub(tools_tokens)
        .max(MIN_PACKET_TOKENS);
    max_packet_tokens
        .map(|cap| cap.min(usable))
        .unwrap_or(usable)
        .max(MIN_PACKET_TOKENS)
}

fn relevance(slice: &ContextSlice) -> f32 {
    match slice {
        ContextSlice::RagNote { relevance, .. } => *relevance,
        _ => 0.0,
    }
}

fn truncate_with_marker(text: &str, max_chars: usize) -> String {
    let marker = format!("\n… {TRUNCATION_MARKER}");
    let marker_chars = marker.chars().count();
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= marker_chars {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text
        .chars()
        .take(max_chars.saturating_sub(marker_chars))
        .collect();
    out.push_str(&marker);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ledger::StateLedger;

    fn file_slice(path: &str, body: &str) -> ContextSlice {
        ContextSlice::FileLines {
            path: path.to_string(),
            start_line: 1,
            end_line: 1,
            hashlined_body: body.to_string(),
            pinned: false,
        }
    }

    #[test]
    fn always_includes_header_and_ledger() {
        let ledger = StateLedger::new("t", "fix foo");
        let assembler = ContextAssembler::new(BudgetProfile::TightTpm);
        let packet = assembler.assemble("HEADER", &ledger, Vec::new(), "do it");
        assert_eq!(packet.static_header, "HEADER");
        assert!(packet.render_user_message().contains("TASK: fix foo"));
        assert!(
            packet
                .render_user_message()
                .contains("## STEP DIRECTIVE\ndo it")
        );
    }

    #[test]
    fn budget_profile_values_match_contract() {
        assert_eq!(BudgetProfile::TightTpm.token_budget(), 2_500);
        assert_eq!(BudgetProfile::Balanced.token_budget(), 4_500);
        assert_eq!(BudgetProfile::TightRpm.token_budget(), 10_000);
    }

    #[test]
    fn error_command_tail_is_packed_before_file_lines() {
        let ledger = StateLedger::new("t", "fix foo");
        let slices = vec![
            file_slice("a.rs", "1#AA:fn main() {}"),
            ContextSlice::CommandTail {
                command: "cargo test".to_string(),
                exit_code: 101,
                tail: "error[E0425]".to_string(),
                artifact_path: None,
            },
            ContextSlice::RagNote {
                source: "notes".to_string(),
                relevance: 0.1,
                text: "old note".to_string(),
            },
        ];
        let packet =
            ContextAssembler::new(BudgetProfile::TightTpm).assemble("H", &ledger, slices, "fix");
        assert!(matches!(
            packet.slices.first(),
            Some(ContextSlice::CommandTail { exit_code: 101, .. })
        ));
        assert!(matches!(
            packet.slices.last(),
            Some(ContextSlice::RagNote { .. })
        ));
    }

    #[test]
    fn context_stats_break_down_tiers_and_totals() {
        let ledger = StateLedger::new("t", "fix foo");
        let slices = vec![
            file_slice("src/lib.rs", "fn a() {}"),
            ContextSlice::CommandTail {
                command: "cargo test".into(),
                exit_code: 1,
                tail: "boom".into(),
                artifact_path: None,
            },
            ContextSlice::RagNote {
                source: "memory".into(),
                relevance: 0.5,
                text: "note".into(),
            },
        ];
        let packet = ContextAssembler::new(BudgetProfile::Balanced)
            .assemble("HEADER", &ledger, slices, "go");
        let stats = packet.context_stats(7, 128_000, 2);
        assert_eq!(stats.step, 7);
        assert_eq!(stats.window_tokens, 128_000);
        assert_eq!(stats.budget_level, 2);
        assert_eq!(stats.packet_budget, packet.token_budget);
        assert_eq!(stats.slice_count, 3);
        assert!(stats.packet_used_tokens > 0);
        for stat in &stats.slices {
            assert!(stat.count > 0);
            assert!(stat.tokens > 0);
        }
        let tier_tokens: usize = stats.slices.iter().map(|s| s.tokens).sum();
        assert_eq!(
            tier_tokens + stats.header_tokens + stats.ledger_tokens + stats.directive_tokens,
            stats.packet_used_tokens
        );
    }

    #[test]
    fn oversized_slice_is_truncated_with_marker() {
        let ledger = StateLedger::new("t", "g");
        let assembler = ContextAssembler::new(BudgetProfile::TightTpm);
        let huge = "x".repeat(200_000);
        let packet = assembler.assemble("H", &ledger, vec![file_slice("big.rs", &huge)], "go");
        assert_eq!(packet.slices.len(), 1);
        let body = packet.slices[0].render();
        assert!(body.contains(TRUNCATION_MARKER));
        assert!(estimate_tokens(&packet.render_user_message()) < 2_500 + 400);
    }

    #[test]
    fn prefetch_is_budgeted_and_prefers_relevant_notes() {
        let assembler = ContextAssembler::new(BudgetProfile::TightTpm);
        let note = |value: f32, text: &str| ContextSlice::RagNote {
            source: format!("note-{value}"),
            relevance: value,
            text: text.to_string(),
        };
        let kept = assembler.pack_prefetch(vec![
            note(0.2, "low relevance"),
            file_slice("a.rs", "1#AA:fn main() {}"),
            note(0.9, "high relevance"),
            ContextSlice::AstOutline {
                path: "a.rs".to_string(),
                signatures: vec!["fn a()".to_string()],
            },
        ]);

        assert!(
            !kept
                .iter()
                .any(|slice| matches!(slice, ContextSlice::FileLines { .. })),
            "pack_prefetch must ignore non-memory slices: {kept:?}"
        );
        assert!(matches!(&kept[0], ContextSlice::AstOutline { .. }));
        assert!(
            matches!(&kept[1], ContextSlice::RagNote { relevance, .. } if *relevance == 0.9),
            "notes must be ordered by relevance: {kept:?}"
        );
        assert!(estimate_tokens(&kept[0].render()) <= assembler.prefetch_share());
    }

    #[test]
    fn outline_marker_only_appears_when_signatures_are_dropped() {
        let slice = ContextSlice::AstOutline {
            path: "a.rs".to_string(),
            signatures: vec!["fn a()".to_string(), "fn b()".to_string()],
        };
        let ContextSlice::AstOutline { signatures, .. } = slice.with_body_truncated(10_000) else {
            panic!("expected an outline");
        };
        assert_eq!(signatures, vec!["fn a()", "fn b()"]);

        let ContextSlice::AstOutline { signatures, .. } = slice.with_body_truncated(8) else {
            panic!("expected an outline");
        };
        assert!(signatures.last().unwrap().contains(TRUNCATION_MARKER));
    }

    #[test]
    fn request_has_one_user_message_and_drops_tools_when_schemaless() {
        let ledger = StateLedger::new("t", "g");
        let packet = ContextAssembler::new(BudgetProfile::Balanced).assemble(
            "HEADER",
            &ledger,
            vec![],
            "go",
        );
        let tools = vec![ToolDefinition {
            name: "read".to_string(),
            description: "read a file".to_string(),
            parameters: serde_json::json!({"type": "object"}),
        }];

        let native = packet.into_provider_request("m", tools.clone(), false);
        assert_eq!(native.system_prompt, "HEADER");
        assert_eq!(native.messages.len(), 1);
        assert_eq!(native.messages[0].role, Role::User);
        assert_eq!(native.tools.len(), 1);

        let text_mode = packet.into_provider_request("m", tools, true);
        assert_eq!(text_mode.messages.len(), 1);
        assert!(text_mode.tools.is_empty());
    }

    #[test]
    fn budget_ladder_matches_quarter_steps() {
        assert_eq!(degrade_budget(128_000, 0), 128_000);
        assert_eq!(degrade_budget(128_000, 1), 96_000);
        assert_eq!(degrade_budget(128_000, 2), 64_000);
        assert_eq!(degrade_budget(128_000, 3), 48_640);
        assert_eq!(degrade_budget(128_000, 9), 32_000);
    }

    #[test]
    fn window_budget_reserves_output_and_tools() {
        let budget = packet_budget_from_window(128_000, 2_000, 4_000, None);
        assert_eq!(budget, 122_000);
        let capped = packet_budget_from_window(128_000, 2_000, 4_000, Some(64_000));
        assert_eq!(capped, 64_000);
        let local = packet_budget_from_window(8_192, 1_500, 2_000, None);
        assert_eq!(local, 4_692);
    }

    #[test]
    fn dedupe_merges_overlapping_file_ranges_and_drops_duplicate_notes() {
        let a = ContextSlice::FileLines {
            path: "a.rs".to_string(),
            start_line: 1,
            end_line: 3,
            hashlined_body: "1#AA:a\n2#BB:b\n3#CC:c".to_string(),
            pinned: false,
        };
        let b = ContextSlice::FileLines {
            path: "a.rs".to_string(),
            start_line: 3,
            end_line: 4,
            hashlined_body: "3#CC:c\n4#DD:d".to_string(),
            pinned: true,
        };
        let note = ContextSlice::RagNote {
            source: "n".to_string(),
            relevance: 0.5,
            text: "same".to_string(),
        };
        let merged = dedupe_and_merge(vec![a, b, note.clone(), note]);
        assert_eq!(merged.len(), 2, "{merged:?}");
        let file = merged
            .iter()
            .find(|slice| matches!(slice, ContextSlice::FileLines { .. }))
            .unwrap();
        match file {
            ContextSlice::FileLines {
                start_line,
                end_line,
                hashlined_body,
                pinned,
                ..
            } => {
                assert_eq!((*start_line, *end_line), (1, 4));
                assert!(hashlined_body.contains("1#AA:a"));
                assert!(hashlined_body.contains("4#DD:d"));
                assert!(*pinned, "pinned flag must survive a merge");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn tiered_packing_keeps_later_tiers_alive_after_a_huge_slice() {
        let ledger = StateLedger::new("t", "g");
        let huge = ContextSlice::FileLines {
            path: "huge.rs".to_string(),
            start_line: 1,
            end_line: 1,
            hashlined_body: "1#AA:".to_string() + &"x".repeat(40_000),
            pinned: false,
        };
        let note = ContextSlice::RagNote {
            source: "recent user turns".to_string(),
            relevance: 0.6,
            text: "keep this instruction".to_string(),
        };
        let packet = ContextAssembler::new(BudgetProfile::Balanced).assemble_with_tokens(
            "H",
            &ledger,
            vec![huge, note],
            "go",
            2_000,
        );
        assert!(
            packet
                .slices
                .iter()
                .any(|slice| matches!(slice, ContextSlice::RagNote { .. })),
            "notes must still be packed after a huge recent slice: {:?}",
            packet.slices
        );
    }

    #[test]
    fn assemble_with_tokens_uses_explicit_budget() {
        let ledger = StateLedger::new("t", "g");
        let big = "x".repeat(40_000);
        let packet = ContextAssembler::new(BudgetProfile::Balanced).assemble_with_tokens(
            "H",
            &ledger,
            vec![file_slice("big.rs", &big)],
            "go",
            1_000,
        );
        assert_eq!(packet.token_budget, 1_000);
        assert!(packet.slices.len() <= 1);
        assert!(estimate_tokens(&packet.render_user_message()) < 1_200);
    }
}
