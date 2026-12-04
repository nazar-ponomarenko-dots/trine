use serde::{Deserialize, Serialize};

pub const MAX_FAILED_ATTEMPTS: usize = 8;
pub const ERROR_TAIL_CHARS: usize = 240;
pub const FAILED_RECORD_CHARS: usize = 120;

pub const MAX_CHRONOLOGY_CHARS: usize = 1000;
pub const MAX_CONFIRMED_FACTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerLimits {
    pub max_failed_attempts: usize,
    pub error_tail_chars: usize,
    pub failed_record_chars: usize,
    pub max_confirmed_facts: usize,
    pub max_chronology_chars: usize,
}

impl Default for LedgerLimits {
    fn default() -> Self {
        Self {
            max_failed_attempts: MAX_FAILED_ATTEMPTS,
            error_tail_chars: ERROR_TAIL_CHARS,
            failed_record_chars: FAILED_RECORD_CHARS,
            max_confirmed_facts: MAX_CONFIRMED_FACTS,
            max_chronology_chars: MAX_CHRONOLOGY_CHARS,
        }
    }
}

fn one_line(text: &str) -> String {
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    #[default]
    Pending,
    Active,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItem {
    pub step: u32,
    pub description: String,
    pub status: PlanStatus,
}

impl PlanItem {
    pub fn new(step: u32, description: impl Into<String>) -> Self {
        Self {
            step,
            description: description.into(),
            status: PlanStatus::Pending,
        }
    }

    fn marker(&self) -> &'static str {
        match self.status {
            PlanStatus::Done => "[x]",
            PlanStatus::Active => "[>]",
            PlanStatus::Pending => "[ ]",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedAttempt {
    pub step: u32,
    pub summary: String,
    pub error_tail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeNote {
    pub path: String,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VerifyStatus {
    #[default]
    NotRun,
    Passed,
    Failed,
}

impl VerifyStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            VerifyStatus::NotRun => "not run",
            VerifyStatus::Passed => "passed",
            VerifyStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateLedger {
    pub task_id: String,
    pub goal: String,
    pub constraints: Vec<String>,
    pub current_phase: String,
    pub plan: Vec<PlanItem>,
    pub confirmed_facts: Vec<String>,
    pub failed_attempts: Vec<FailedAttempt>,
    pub touched_files: Vec<FileChangeNote>,
    pub verification_status: VerifyStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_command: Option<String>,
    #[serde(default)]
    pub chronology: Vec<String>,
    #[serde(default)]
    pub limits: LedgerLimits,
}

impl StateLedger {
    pub fn new(task_id: impl Into<String>, goal: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            goal: goal.into(),
            constraints: Vec::new(),
            current_phase: "start".to_string(),
            plan: Vec::new(),
            confirmed_facts: Vec::new(),
            failed_attempts: Vec::new(),
            touched_files: Vec::new(),
            verification_status: VerifyStatus::NotRun,
            verification_command: None,
            chronology: Vec::new(),
            limits: LedgerLimits::default(),
        }
    }

    pub fn set_limits(&mut self, limits: LedgerLimits) {
        self.limits = limits;
    }

    pub fn record_failed_attempt(
        &mut self,
        step: u32,
        summary: impl Into<String>,
        error_tail: impl Into<String>,
    ) {
        self.failed_attempts.push(FailedAttempt {
            step,
            summary: summary.into(),
            error_tail: truncate_chars(&error_tail.into(), self.limits.error_tail_chars),
        });
        let excess = self
            .failed_attempts
            .len()
            .saturating_sub(self.limits.max_failed_attempts);
        if excess > 0 {
            self.failed_attempts.drain(..excess);
        }
    }

    pub fn record_touched_file(&mut self, path: impl Into<String>, summary: impl Into<String>) {
        let path = path.into();
        let summary = summary.into();
        if let Some(note) = self.touched_files.iter_mut().find(|n| n.path == path) {
            note.summary = summary;
        } else {
            self.touched_files.push(FileChangeNote { path, summary });
        }
    }

    pub fn record_confirmed_fact(&mut self, fact: impl Into<String>) {
        let fact = fact.into();
        if fact.trim().is_empty() || self.confirmed_facts.iter().any(|f| f == &fact) {
            return;
        }
        self.confirmed_facts.push(fact);
        let excess = self
            .confirmed_facts
            .len()
            .saturating_sub(self.limits.max_confirmed_facts);
        if excess > 0 {
            self.confirmed_facts.drain(..excess);
        }
    }

    pub fn set_verification_status(&mut self, status: VerifyStatus) {
        self.verification_status = status;
    }

    pub fn set_verification(&mut self, status: VerifyStatus, command: impl Into<String>) {
        self.verification_status = status;
        self.verification_command = Some(command.into());
    }

    pub fn set_plan_from_todos(&mut self, todos: &[crate::core::types::TodoItem]) {
        self.plan = todos
            .iter()
            .filter(|item| item.status != "cancelled")
            .enumerate()
            .map(|(index, item)| PlanItem {
                step: (index + 1) as u32,
                description: item.content.clone(),
                status: match item.status.as_str() {
                    "completed" => PlanStatus::Done,
                    "in_progress" => PlanStatus::Active,
                    _ => PlanStatus::Pending,
                },
            })
            .collect();
    }

    pub fn set_phase(&mut self, phase: impl Into<String>) {
        self.current_phase = phase.into();
    }

    pub fn record_chronology(&mut self, summary: impl Into<String>) {
        let summary = one_line(&summary.into());
        if summary.trim().is_empty() {
            return;
        }
        self.chronology.push(summary);
        let mut total: usize = self.chronology.iter().map(|s| s.chars().count()).sum();
        while total > self.limits.max_chronology_chars && self.chronology.len() > 1 {
            let removed = self.chronology.remove(0);
            total = total.saturating_sub(removed.chars().count());
        }
        if let Some(last) = self.chronology.last_mut()
            && last.chars().count() > self.limits.max_chronology_chars
        {
            *last = truncate_chars(last, self.limits.max_chronology_chars);
        }
    }

    pub fn render_compact(&self) -> String {
        let mut out = String::new();
        out.push_str("TASK: ");
        out.push_str(&one_line(&self.goal));
        out.push('\n');
        if !self.current_phase.trim().is_empty() {
            out.push_str("PHASE: ");
            out.push_str(self.current_phase.trim());
            out.push('\n');
        }
        if !self.constraints.is_empty() {
            out.push_str("CONSTRAINTS:\n");
            for constraint in &self.constraints {
                out.push_str("  - ");
                out.push_str(&one_line(constraint));
                out.push('\n');
            }
        }
        if !self.plan.is_empty() {
            out.push_str("PLAN:\n");
            for item in &self.plan {
                out.push_str(&format!(
                    "  {} {}. {}\n",
                    item.marker(),
                    item.step,
                    one_line(&item.description)
                ));
            }
        }
        if !self.confirmed_facts.is_empty() {
            out.push_str("CONFIRMED FACTS:\n");
            for fact in &self.confirmed_facts {
                out.push_str("  - ");
                out.push_str(&one_line(fact));
                out.push('\n');
            }
        }
        if !self.touched_files.is_empty() {
            out.push_str("TOUCHED FILES:\n");
            for note in &self.touched_files {
                out.push_str(&format!(
                    "  - {} — {}\n",
                    one_line(&note.path),
                    one_line(&note.summary)
                ));
            }
        }
        if !self.failed_attempts.is_empty() {
            out.push_str("FAILED ATTEMPTS (DO NOT REPEAT):\n");
            for attempt in &self.failed_attempts {
                let record = format!(
                    "  - step {}: {} | error: {}",
                    attempt.step,
                    one_line(&attempt.summary),
                    one_line(&attempt.error_tail),
                );
                out.push_str(&truncate_chars(&record, self.limits.failed_record_chars));
                out.push('\n');
            }
        }
        if !self.chronology.is_empty() {
            out.push_str("CHRONOLOGY:\n");
            for entry in &self.chronology {
                out.push_str("  - ");
                out.push_str(&one_line(entry));
                out.push('\n');
            }
        }
        out.push_str("VERIFY: ");
        out.push_str(self.verification_status.as_str());
        if let Some(command) = self
            .verification_command
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
        {
            out.push_str(" (`");
            out.push_str(command);
            out.push_str("`) — do not rerun it unless a file changed");
        }
        out
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_syncs_from_todos_and_hides_cancelled() {
        let mut ledger = StateLedger::new("t", "goal");
        let todos = vec![
            crate::core::types::TodoItem {
                content: "patch bug".into(),
                status: "in_progress".into(),
            },
            crate::core::types::TodoItem {
                content: "verify build".into(),
                status: "pending".into(),
            },
            crate::core::types::TodoItem {
                content: "old step".into(),
                status: "cancelled".into(),
            },
        ];
        ledger.set_plan_from_todos(&todos);
        assert_eq!(ledger.plan.len(), 2, "cancelled dropped");
        assert_eq!(ledger.plan[0].status, PlanStatus::Active);
        assert_eq!(ledger.plan[1].status, PlanStatus::Pending);
        let rendered = ledger.render_compact();
        assert!(rendered.contains("PLAN:"));
        assert!(rendered.contains("[>] 1. patch bug"));
        assert!(!rendered.contains("old step"));
    }

    #[test]
    fn failed_attempts_are_capped_and_tails_truncated() {
        let mut ledger = StateLedger::new("task-1", "fix bug");
        for step in 1..=12u32 {
            ledger.record_failed_attempt(step, format!("try {step}"), "x".repeat(400));
        }
        assert_eq!(ledger.failed_attempts.len(), MAX_FAILED_ATTEMPTS);
        assert_eq!(ledger.failed_attempts.first().unwrap().step, 5);
        assert_eq!(ledger.failed_attempts.last().unwrap().step, 12);
        for attempt in &ledger.failed_attempts {
            assert_eq!(attempt.error_tail.chars().count(), ERROR_TAIL_CHARS);
        }
    }

    #[test]
    fn touched_files_are_unique_by_path() {
        let mut ledger = StateLedger::new("t", "g");
        ledger.record_touched_file("src/lib.rs", "first edit");
        ledger.record_touched_file("src/lib.rs", "second edit");
        assert_eq!(ledger.touched_files.len(), 1);
        assert_eq!(ledger.touched_files[0].summary, "second edit");
    }

    #[test]
    fn compact_render_highlights_failed_attempts() {
        let mut ledger = StateLedger::new("t", "fix typo");
        ledger.constraints.push("no new deps".to_string());
        ledger.plan.push(PlanItem {
            step: 1,
            description: "read foo.txt".to_string(),
            status: PlanStatus::Done,
        });
        ledger.record_confirmed_fact("foo.txt:1 holds the typo");
        ledger.record_touched_file("foo.txt", "replaced typo");
        ledger.record_failed_attempt(2, "edited wrong line", "E0425: cannot find value");
        ledger.set_verification_status(VerifyStatus::Passed);

        let text = ledger.render_compact();
        assert!(text.contains("TASK: fix typo"));
        assert!(text.contains("[x] 1. read foo.txt"));
        assert!(text.contains("CONFIRMED FACTS:"));
        assert!(text.contains("TOUCHED FILES:"));
        assert!(text.contains("FAILED ATTEMPTS (DO NOT REPEAT):"));
        assert!(text.contains("step 2: edited wrong line"));
        assert!(text.contains("VERIFY: passed"));
        assert!(!text.contains('{'), "render must stay human-readable");
    }

    #[test]
    fn failed_attempts_render_as_one_short_line() {
        let mut ledger = StateLedger::new("t", "goal with\nnewline");
        let tail = (0..40).map(|i| format!("lsrow{i}\n")).collect::<String>();
        ledger.record_failed_attempt(1, "`ls` failed", &tail);

        let rendered = ledger.render_compact();
        assert_eq!(rendered.lines().next().unwrap(), "TASK: goal with newline");
        let failed_line = rendered
            .lines()
            .find(|line| line.contains("step 1:"))
            .expect("failed record present");
        assert!(
            failed_line.chars().count() <= FAILED_RECORD_CHARS + 1,
            "{failed_line}"
        );
        assert!(failed_line.ends_with('…'), "{failed_line}");
        assert!(
            !rendered.contains("lsrow20"),
            "record truncated: {rendered}"
        );
    }

    #[test]
    fn ledger_roundtrips_through_json() {
        let mut ledger = StateLedger::new("t", "g");
        ledger.record_failed_attempt(1, "s", "e");
        let back: StateLedger =
            serde_json::from_str(&serde_json::to_string(&ledger).unwrap()).unwrap();
        assert_eq!(back, ledger);
    }
}
