use serde::{Deserialize, Serialize};

use crate::core::ledger::StateLedger;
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
                kept.push(format!("… {TRUNCATION_MARKER}"));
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
        let mut used = estimate_tokens(static_header)
            + estimate_tokens(&ledger.render_compact())
            + estimate_tokens(step_directive);

        let mut ordered = slices;
        ordered.sort_by_key(ContextSlice::priority_rank);

        let mut kept = Vec::new();
        for slice in ordered {
            let tokens = estimate_tokens(&slice.render());
            if used + tokens <= budget {
                used += tokens;
                kept.push(slice);
                continue;
            }
            let remaining = budget.saturating_sub(used);
            if remaining < MIN_SLICE_TOKENS {
                break;
            }
            let max_chars = remaining * 4;
            let truncated = slice.with_body_truncated(max_chars);
            kept.push(truncated);
            break;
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
