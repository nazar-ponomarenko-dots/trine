//! Structured checkpoint schema used to hand context across compaction
//! boundaries. The schema is fixed (nine sections) so a checkpoint can be
//! validated deterministically, updated incrementally, and golden-tested.

use serde::{Deserialize, Serialize};

use crate::core::ledger::{PlanStatus, StateLedger, VerifyStatus};
use crate::core::types::{ContentBlock, Message, Role};

pub const CHECKPOINT_HEADING: &str = "## CHECKPOINT";
pub const NONE_ENTRY: &str = "(none)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointSection {
    Goal,
    Pending,
    InProgress,
    Next,
    Done,
    Decisions,
    Constraints,
    Identifiers,
    Unverified,
}

impl CheckpointSection {
    pub const ALL: [CheckpointSection; 9] = [
        CheckpointSection::Goal,
        CheckpointSection::Pending,
        CheckpointSection::InProgress,
        CheckpointSection::Next,
        CheckpointSection::Done,
        CheckpointSection::Decisions,
        CheckpointSection::Constraints,
        CheckpointSection::Identifiers,
        CheckpointSection::Unverified,
    ];

    pub fn title(self) -> &'static str {
        match self {
            CheckpointSection::Goal => "Goal",
            CheckpointSection::Pending => "Pending",
            CheckpointSection::InProgress => "In Progress",
            CheckpointSection::Next => "Next",
            CheckpointSection::Done => "Done",
            CheckpointSection::Decisions => "Decisions",
            CheckpointSection::Constraints => "Constraints",
            CheckpointSection::Identifiers => "Identifiers",
            CheckpointSection::Unverified => "Unverified",
        }
    }

    pub fn parse_title(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|section| section.title().to_ascii_lowercase() == normalized)
    }

    pub fn order(self) -> usize {
        Self::ALL
            .into_iter()
            .position(|section| section == self)
            .unwrap_or(usize::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointError {
    #[error("checkpoint is missing section `{0}`")]
    MissingSection(&'static str),
    #[error("checkpoint section `{0}` appears more than once")]
    DuplicateSection(String),
    #[error("checkpoint has unknown section `{0}`")]
    UnknownSection(String),
    #[error("checkpoint section `{0}` is out of schema order")]
    OutOfOrder(String),
    #[error("checkpoint must have a non-empty Goal")]
    EmptyGoal,
    #[error("checkpoint section `{0}` has an empty entry")]
    EmptyEntry(String),
    #[error("checkpoint update changed no sections")]
    EmptyUpdate,
    #[error("messages contain an unpaired tool call/result: {0}")]
    BrokenToolPair(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub goal: Vec<String>,
    pub pending: Vec<String>,
    pub in_progress: Vec<String>,
    pub next: Vec<String>,
    pub done: Vec<String>,
    pub decisions: Vec<String>,
    pub constraints: Vec<String>,
    pub identifiers: Vec<String>,
    pub unverified: Vec<String>,
}

impl Checkpoint {
    pub fn section(&self, section: CheckpointSection) -> &[String] {
        match section {
            CheckpointSection::Goal => &self.goal,
            CheckpointSection::Pending => &self.pending,
            CheckpointSection::InProgress => &self.in_progress,
            CheckpointSection::Next => &self.next,
            CheckpointSection::Done => &self.done,
            CheckpointSection::Decisions => &self.decisions,
            CheckpointSection::Constraints => &self.constraints,
            CheckpointSection::Identifiers => &self.identifiers,
            CheckpointSection::Unverified => &self.unverified,
        }
    }

    pub fn section_mut(&mut self, section: CheckpointSection) -> &mut Vec<String> {
        match section {
            CheckpointSection::Goal => &mut self.goal,
            CheckpointSection::Pending => &mut self.pending,
            CheckpointSection::InProgress => &mut self.in_progress,
            CheckpointSection::Next => &mut self.next,
            CheckpointSection::Done => &mut self.done,
            CheckpointSection::Decisions => &mut self.decisions,
            CheckpointSection::Constraints => &mut self.constraints,
            CheckpointSection::Identifiers => &mut self.identifiers,
            CheckpointSection::Unverified => &mut self.unverified,
        }
    }

    fn clean(&mut self) {
        for section in CheckpointSection::ALL {
            let list = self.section_mut(section);
            for item in list.iter_mut() {
                *item = one_line(item);
            }
            list.retain(|item| !item.is_empty());
        }
    }

    pub fn validate(&self) -> Result<(), CheckpointError> {
        if self.goal.iter().all(|item| item.trim().is_empty()) {
            return Err(CheckpointError::EmptyGoal);
        }
        for section in CheckpointSection::ALL {
            if self
                .section(section)
                .iter()
                .any(|item| item.trim().is_empty())
            {
                return Err(CheckpointError::EmptyEntry(section.title().to_string()));
            }
        }
        Ok(())
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(CHECKPOINT_HEADING);
        out.push('\n');
        for section in CheckpointSection::ALL {
            out.push_str("## ");
            out.push_str(section.title());
            out.push('\n');
            let items = self.section(section);
            if items.is_empty() {
                out.push_str("- ");
                out.push_str(NONE_ENTRY);
                out.push('\n');
            } else {
                for item in items {
                    out.push_str("- ");
                    out.push_str(&one_line(item));
                    out.push('\n');
                }
            }
        }
        out.trim_end().to_string()
    }

    /// Parse a full checkpoint. Every schema section must be present exactly
    /// once and in order; unknown sections are rejected.
    pub fn parse(input: &str) -> Result<Self, CheckpointError> {
        let sections = parse_sections(input, false)?;
        let mut checkpoint = Checkpoint::default();
        for section in CheckpointSection::ALL {
            let Some((_, items)) = sections.iter().find(|(s, _)| *s == section) else {
                return Err(CheckpointError::MissingSection(section.title()));
            };
            *checkpoint.section_mut(section) = items.clone();
        }
        checkpoint.clean();
        checkpoint.validate()?;
        Ok(checkpoint)
    }

    /// Update mode: accept any subset of schema sections and replace only
    /// those sections. The operation is atomic; an invalid update leaves the
    /// checkpoint untouched.
    pub fn apply_update(&mut self, update: &str) -> Result<(), CheckpointError> {
        let sections = parse_sections(update, true)?;
        if sections.is_empty() {
            return Err(CheckpointError::EmptyUpdate);
        }
        let mut next = self.clone();
        for (section, items) in sections {
            *next.section_mut(section) = items;
        }
        next.clean();
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Build a checkpoint from the state ledger and the dialogue being
    /// compacted. Refuses histories with broken tool pairs so compaction can
    /// never drop half of a tool exchange.
    pub fn from_ledger_and_messages(
        ledger: &StateLedger,
        messages: &[Message],
    ) -> Result<Self, CheckpointError> {
        crate::core::cutpoint::validate_tool_pairs(messages)
            .map_err(|error| CheckpointError::BrokenToolPair(error.to_string()))?;

        let goal_text = if ledger.goal.trim().is_empty() {
            messages
                .iter()
                .find(|message| message.role == Role::User)
                .map(message_text)
                .unwrap_or_default()
        } else {
            ledger.goal.clone()
        };
        let goal_item = one_line(&goal_text);
        if goal_item.is_empty() {
            return Err(CheckpointError::EmptyGoal);
        }

        let mut checkpoint = Checkpoint {
            goal: vec![goal_item],
            ..Checkpoint::default()
        };
        for item in &ledger.plan {
            match item.status {
                PlanStatus::Pending => checkpoint.pending.push(item.description.clone()),
                PlanStatus::Active => checkpoint.in_progress.push(item.description.clone()),
                PlanStatus::Done => checkpoint.done.push(item.description.clone()),
            }
        }
        // Next: the active plan item when present, otherwise the first
        // pending item; fall back to the phase when the plan is empty.
        if let Some(active) = checkpoint.in_progress.first() {
            checkpoint.next.push(format!("continue: {active}"));
        } else if let Some(pending) = checkpoint.pending.first() {
            checkpoint.next.push(format!("start: {pending}"));
        } else if !ledger.current_phase.trim().is_empty() {
            checkpoint
                .next
                .push(format!("phase: {}", ledger.current_phase));
        }

        // Done: completed plan items plus the recent chronology summaries.
        for entry in ledger
            .chronology
            .iter()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            checkpoint.done.push(entry.clone());
        }
        // A later summary can mention the same finish as a plan item.
        dedupe(&mut checkpoint.done);
        if checkpoint.done.len() > 12 {
            let excess = checkpoint.done.len() - 12;
            checkpoint.done.drain(..excess);
        }

        checkpoint.decisions = ledger.confirmed_facts.clone();
        checkpoint.constraints = ledger.constraints.clone();
        for file in &ledger.touched_files {
            checkpoint
                .identifiers
                .push(format!("{}: {}", file.path, file.summary));
        }
        for fact in &ledger.confirmed_facts {
            collect_identifiers(fact, &mut checkpoint.identifiers);
        }
        for message in messages {
            for block in &message.content {
                if let ContentBlock::ToolResult { name, content, .. } = block
                    && name == "read"
                {
                    collect_read_identifier(content, &mut checkpoint.identifiers);
                }
            }
        }
        dedupe(&mut checkpoint.identifiers);
        if checkpoint.identifiers.len() > 16 {
            checkpoint.identifiers.truncate(16);
        }
        if ledger.verification_status != VerifyStatus::Passed {
            let command = ledger
                .verification_command
                .clone()
                .unwrap_or_else(|| "verification".to_string());
            checkpoint.unverified.push(format!(
                "{}: {} ({})",
                command,
                ledger.verification_status.as_str(),
                ledger.current_phase
            ));
        }
        for failed in &ledger.failed_attempts {
            checkpoint.unverified.push(format!(
                "failed step {}: {} — {}",
                failed.step, failed.summary, failed.error_tail
            ));
        }
        if checkpoint.unverified.len() > 8 {
            checkpoint.unverified.truncate(8);
        }
        checkpoint.clean();
        checkpoint.validate()?;
        Ok(checkpoint)
    }
}

fn parse_sections(
    input: &str,
    partial: bool,
) -> Result<Vec<(CheckpointSection, Vec<String>)>, CheckpointError> {
    let mut sections: Vec<(CheckpointSection, Vec<String>)> = Vec::new();
    let mut current: Option<(CheckpointSection, Vec<String>)> = None;
    let mut last_order = 0usize;
    let mut saw_heading = false;
    for raw_line in input.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.eq_ignore_ascii_case(CHECKPOINT_HEADING.trim()) || line == CHECKPOINT_HEADING {
            saw_heading = true;
            continue;
        }
        if let Some(title) = line.strip_prefix("## ") {
            let title = title.trim();
            let Some(section) = CheckpointSection::parse_title(title) else {
                return Err(CheckpointError::UnknownSection(title.to_string()));
            };
            if sections.iter().any(|(existing, _)| *existing == section)
                || current
                    .as_ref()
                    .is_some_and(|(existing, _)| *existing == section)
            {
                return Err(CheckpointError::DuplicateSection(
                    section.title().to_string(),
                ));
            }
            if let Some((previous, items)) = current.take() {
                sections.push((previous, items));
            }
            if !partial && section.order() < last_order {
                return Err(CheckpointError::OutOfOrder(section.title().to_string()));
            }
            last_order = section.order();
            current = Some((section, Vec::new()));
            continue;
        }
        let Some((section, items)) = current.as_mut() else {
            if !saw_heading && partial {
                return Err(CheckpointError::UnknownSection(line.to_string()));
            }
            continue;
        };
        let entry = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .unwrap_or(line)
            .trim();
        if entry.is_empty() || entry == NONE_ENTRY {
            continue;
        }
        let _ = section;
        items.push(entry.to_string());
    }
    if let Some(pair) = current.take() {
        sections.push(pair);
    }
    if !partial {
        for section in CheckpointSection::ALL {
            if !sections.iter().any(|(existing, _)| *existing == section) {
                return Err(CheckpointError::MissingSection(section.title()));
            }
        }
    }
    Ok(sections)
}

fn one_line(text: &str) -> String {
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn dedupe(items: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| seen.insert(item.to_ascii_lowercase()));
}

fn collect_identifiers(fact: &str, out: &mut Vec<String>) {
    for token in fact.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| {
            matches!(
                c,
                ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\''
            )
        });
        if cleaned.is_empty() || cleaned.len() > 120 {
            continue;
        }
        let looks_like_path = cleaned.contains('/') && cleaned.contains('.');
        let looks_like_symbol = cleaned.contains("::") || cleaned.contains("()");
        if looks_like_path || looks_like_symbol {
            out.push(cleaned.to_string());
        }
    }
}

fn collect_read_identifier(content: &str, out: &mut Vec<String>) {
    if let Some(first) = content.lines().next() {
        let trimmed = first.trim();
        if let Some(rest) = trimmed.strip_prefix("--- ")
            && let Some((path, _)) = rest.split_once(" (")
            && !path.trim().is_empty()
        {
            out.push(path.trim().to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{Message, Role, ToolCall};

    fn sample_checkpoint() -> Checkpoint {
        Checkpoint {
            goal: vec!["fix the parser".into()],
            pending: vec!["add regression test".into()],
            in_progress: vec!["port lexer".into()],
            next: vec!["run cargo test".into()],
            done: vec!["read src/parser.rs".into()],
            decisions: vec!["keep public API".into()],
            constraints: vec!["no new deps".into()],
            identifiers: vec!["src/parser.rs".into()],
            unverified: vec!["cargo test: not run".into()],
        }
    }

    #[test]
    fn render_parse_roundtrip_has_fixed_schema() {
        let checkpoint = sample_checkpoint();
        let rendered = checkpoint.render();
        for section in CheckpointSection::ALL {
            assert!(
                rendered.contains(&format!("## {}", section.title())),
                "missing section {}",
                section.title()
            );
        }
        let parsed = Checkpoint::parse(&rendered).unwrap();
        assert_eq!(parsed, checkpoint);
    }

    #[test]
    fn validator_rejects_missing_duplicate_unknown_and_empty_goal() {
        let checkpoint = sample_checkpoint();
        let rendered = checkpoint.render();
        let missing = rendered.replace("## Unverified\n- cargo test: not run", "");
        assert!(matches!(
            Checkpoint::parse(&missing),
            Err(CheckpointError::MissingSection("Unverified"))
        ));
        let duplicate = rendered.replace("## Done\n", "## Goal\n- dup\n## Done\n");
        assert!(matches!(
            Checkpoint::parse(&duplicate),
            Err(CheckpointError::DuplicateSection(_))
        ));
        let unknown = rendered.replace("## Next\n", "## Mystery\n- x\n## Next\n");
        assert!(matches!(
            Checkpoint::parse(&unknown),
            Err(CheckpointError::UnknownSection(_))
        ));
        let mut bad = checkpoint;
        bad.goal.clear();
        assert_eq!(bad.validate(), Err(CheckpointError::EmptyGoal));
    }

    #[test]
    fn update_mode_replaces_only_named_sections_atomically() {
        let mut checkpoint = sample_checkpoint();
        checkpoint
            .apply_update("## Done\n- ported lexer\n- added tests\n## Unverified\n- (none)\n")
            .unwrap();
        assert_eq!(checkpoint.goal, vec!["fix the parser"]);
        assert_eq!(checkpoint.done, vec!["ported lexer", "added tests"]);
        assert!(checkpoint.unverified.is_empty());
        // Invalid update leaves previous state untouched.
        let before = checkpoint.clone();
        assert!(checkpoint.apply_update("## Nope\n- x\n").is_err());
        assert_eq!(checkpoint, before);
        let cleared_goal = checkpoint.apply_update("## Goal\n- (none)\n");
        assert_eq!(cleared_goal, Err(CheckpointError::EmptyGoal));
        assert_eq!(checkpoint.goal, before.goal);
    }

    use crate::core::ledger::PlanItem;
    use crate::core::ledger::PlanStatus;
    #[test]
    fn builder_rejects_broken_tool_pairs() {
        let mut ledger = StateLedger::new("t", "goal");
        ledger.plan.push(PlanItem::new(1, "step"));
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                raw_arguments: None,
                thought_signature: None,
            }],
            tool_calls: Some(vec![ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                raw_arguments: None,
                thought_signature: None,
            }]),
        }];
        let error = Checkpoint::from_ledger_and_messages(&ledger, &messages).unwrap_err();
        assert!(matches!(error, CheckpointError::BrokenToolPair(_)));
    }

    #[test]
    fn builder_maps_ledger_and_history() {
        let mut ledger = StateLedger::new("task-9", "fix the lexer");
        let mut first = PlanItem::new(1, "port the lexer");
        first.status = PlanStatus::Active;
        ledger.plan.push(first);
        ledger.plan.push(PlanItem::new(2, "add tests"));
        ledger.record_chronology("read src/lexer.rs");
        ledger.record_confirmed_fact("call parse_token() before parse_expr()");
        ledger.record_touched_file("src/lexer.rs", "read");
        ledger.set_verification(VerifyStatus::Failed, "cargo test");
        ledger.record_failed_attempt(1, "cargo test", "assertion failed: tok");
        let messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "fix the lexer".into(),
                }],
                tool_calls: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "src/lexer.rs"}),
                    raw_arguments: None,
                    thought_signature: None,
                }],
                tool_calls: Some(vec![ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path": "src/lexer.rs"}),
                    raw_arguments: None,
                    thought_signature: None,
                }]),
            },
            Message {
                role: Role::Tool,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "read".into(),
                    content: "--- src/lexer.rs (lines 1-2 of 2) ---\n1#AA:fn lex() {}".into(),
                    is_error: false,
                }],
                tool_calls: None,
            },
        ];
        let checkpoint = Checkpoint::from_ledger_and_messages(&ledger, &messages).unwrap();
        assert_eq!(checkpoint.goal, vec!["fix the lexer"]);
        assert!(checkpoint.pending.iter().any(|s| s.contains("add tests")));
        assert!(
            checkpoint
                .in_progress
                .iter()
                .any(|s| s.contains("port the lexer"))
        );
        assert!(
            checkpoint
                .done
                .iter()
                .any(|s| s.contains("read src/lexer.rs"))
        );
        assert!(
            checkpoint
                .decisions
                .iter()
                .any(|s| s.contains("parse_token"))
        );
        assert!(checkpoint.identifiers.iter().any(|s| s == "src/lexer.rs"));
        assert!(
            checkpoint
                .unverified
                .iter()
                .any(|s| s.contains("failed step 1"))
        );
        assert!(
            checkpoint
                .unverified
                .iter()
                .any(|s| s.contains("cargo test"))
        );
        // The rendered checkpoint is parseable by the validator.
        Checkpoint::parse(&checkpoint.render()).unwrap();
    }

    #[test]
    fn golden_checkpoint_on_long_history_is_stable_and_bounded() {
        let mut ledger = StateLedger::new("run-gold", "refactor the context pipeline");
        for index in 0..30u32 {
            let mut item = PlanItem::new(index + 1, format!("task {index}"));
            item.status = match index % 3 {
                0 => PlanStatus::Done,
                1 => PlanStatus::Active,
                _ => PlanStatus::Pending,
            };
            ledger.plan.push(item);
        }
        for index in 0..20 {
            ledger.record_chronology(format!("chronology entry {index}"));
        }
        for index in 0..10 {
            ledger.record_confirmed_fact(format!("src/module{index}.rs exposes fn item{index}()"));
        }
        ledger.record_touched_file("src/context.rs", "edit applied");
        ledger.set_verification(VerifyStatus::Failed, "cargo test");
        ledger.record_failed_attempt(7, "cargo test", "assertion failed: budget");

        // 60 well-formed turns: user → assistant tool call → tool result.
        let mut messages = Vec::new();
        for turn in 0..60usize {
            messages.push(Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: format!("turn {turn}"),
                }],
                tool_calls: None,
            });
            let id = format!("call-{turn}");
            let call = ToolCall {
                id: id.clone(),
                name: "read".into(),
                arguments: serde_json::json!({"path": format!("src/file{turn}.rs")}),
                raw_arguments: None,
                thought_signature: None,
            };
            messages.push(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: id.clone(),
                    name: "read".into(),
                    arguments: call.arguments.clone(),
                    raw_arguments: None,
                    thought_signature: None,
                }],
                tool_calls: Some(vec![call]),
            });
            messages.push(Message {
                role: Role::Tool,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: id,
                    name: "read".into(),
                    content: format!(
                        "--- src/file{turn}.rs (lines 1-1 of 1) ---\n1#AA:fn f{turn}() {{}}"
                    ),
                    is_error: false,
                }],
                tool_calls: None,
            });
        }
        crate::core::cutpoint::validate_tool_pairs(&messages).unwrap();

        let checkpoint = Checkpoint::from_ledger_and_messages(&ledger, &messages).unwrap();
        let rendered = checkpoint.render();
        // Round-trips through the validator unchanged.
        assert_eq!(Checkpoint::parse(&rendered).unwrap(), checkpoint);
        // Every section appears exactly once, in schema order.
        let positions: Vec<usize> = CheckpointSection::ALL
            .iter()
            .map(|section| {
                let hits: Vec<usize> = rendered
                    .match_indices(&format!("## {}", section.title()))
                    .map(|(index, _)| index)
                    .collect();
                assert_eq!(
                    hits.len(),
                    1,
                    "section {} appears {} times",
                    section.title(),
                    hits.len()
                );
                hits[0]
            })
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        // Golden prefix: heading, goal, then the first section list.
        assert!(
            rendered.starts_with(
                "## CHECKPOINT\n## Goal\n- refactor the context pipeline\n## Pending\n"
            ),
            "{rendered}"
        );
        // Sections stay bounded on a long history.
        assert!(checkpoint.done.len() <= 12, "{}", checkpoint.done.len());
        assert!(
            checkpoint.identifiers.len() <= 16,
            "{}",
            checkpoint.identifiers.len()
        );
        assert!(
            checkpoint.unverified.len() <= 8,
            "{}",
            checkpoint.unverified.len()
        );
        assert!(checkpoint.goal.len() == 1);
    }
}
