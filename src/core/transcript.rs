//! JSONL session transcript and replay, backed by `core`.
//!
//! The on-disk format, parsing, truncation and replay budget live in
//! `core/src/transcript.rs`; this module keeps trine's public API and
//! converts entries into `Message`/`Usage`.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::core::types::{ContentBlock, Message, Role, Usage};

pub const REPLAY_BUDGET_CHARS: usize = 8_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranscriptEntry {
    pub ts: i64,
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

fn to_lts_usage(usage: &Usage) -> trine_core::types::Usage {
    trine_core::types::Usage {
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        output_tokens: usage.output_tokens,
        thinking_tokens: usage.thinking_tokens,
    }
}

fn from_lts_usage(usage: trine_core::types::Usage) -> Usage {
    Usage {
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        output_tokens: usage.output_tokens,
        thinking_tokens: usage.thinking_tokens,
    }
}

pub struct TranscriptLogger {
    inner: trine_core::transcript::TranscriptLogger,
}

pub type JsonlTranscript = TranscriptLogger;

impl TranscriptLogger {
    pub fn new(session_id: &str, dir: &Path) -> Result<Self, std::io::Error> {
        let inner = trine_core::transcript::TranscriptLogger::new(session_id, dir)?;
        Ok(Self { inner })
    }

    pub fn path(&self) -> &Path {
        self.inner.path()
    }

    pub fn read_entries(&self) -> Vec<TranscriptEntry> {
        self.inner
            .read_entries()
            .into_iter()
            .map(|entry| TranscriptEntry {
                ts: entry.ts,
                role: entry.role,
                content: entry.content,
                usage: entry.usage.map(from_lts_usage),
            })
            .collect()
    }

    pub fn log(
        &mut self,
        role: &str,
        content: &str,
        usage: Option<Usage>,
    ) -> Result<(), std::io::Error> {
        self.inner
            .log(role, content, usage.as_ref().map(to_lts_usage))
    }
}

pub fn truncate_before_last_user(path: &Path) -> std::io::Result<usize> {
    trine_core::transcript::truncate_before_last_user(path)
}

pub fn replay_history(path: &Path, max_chars: usize) -> Vec<Message> {
    trine_core::transcript::replay_history(path, max_chars)
        .into_iter()
        .map(|message| Message {
            role: if message.role == "user" {
                Role::User
            } else {
                Role::Assistant
            },
            content: vec![ContentBlock::Text {
                text: message.content,
            }],
            tool_calls: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_before_last_user_drops_last_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rewind.jsonl");
        let mut log = TranscriptLogger::new("rewind", dir.path()).unwrap();
        log.log("user", "first", None).unwrap();
        log.log("assistant", "did first", None).unwrap();
        log.log("user", "second", None).unwrap();
        log.log("assistant", "did second", None).unwrap();
        log.log("tool_result", "{\"ok\":true}", None).unwrap();
        let removed = super::truncate_before_last_user(&path).unwrap();
        assert_eq!(removed, 3, "second user + assistant + tool_result");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "first turn kept");
        assert!(text.contains("first"));
        assert!(!text.contains("second"));
    }

    #[test]
    fn replay_history_keeps_user_assistant_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.jsonl");
        let write = |role: &str, content: &str| {
            let entry = TranscriptEntry {
                ts: 0,
                role: role.into(),
                content: content.into(),
                usage: None,
            };
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, "{}", serde_json::to_string(&entry).unwrap()).unwrap();
        };
        write("user", "turn one");
        write("assistant", "did one");
        write("tool_result", "{\"ok\":true}");
        write("user", "turn two");
        write("assistant", "did two");
        write("final", "did two again");
        write("error", "boom");
        write("user", "turn three");

        let messages = replay_history(&path, 8_000);
        assert_eq!(
            messages.len(),
            5,
            "user/assistant pairs only, no final/error"
        );
        assert!(matches!(messages[0].role, Role::User));
        assert!(matches!(messages[1].role, Role::Assistant));
        assert!(matches!(messages[4].role, Role::User));
    }

    #[test]
    fn replay_history_budget_keeps_recent_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.jsonl");
        let write = |content: &str| {
            let entry = TranscriptEntry {
                ts: 0,
                role: "user".into(),
                content: content.into(),
                usage: None,
            };
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, "{}", serde_json::to_string(&entry).unwrap()).unwrap();
        };
        write("old-big-");
        write(&"x".repeat(500));
        write(&"y".repeat(500));
        let messages = replay_history(&path, 900);
        assert_eq!(messages.len(), 1, "only the recent entry fits the budget");
        assert!(messages[0].content.iter().any(|b| matches!(
            b,
            ContentBlock::Text { text } if text.starts_with('y')
        )));
    }

    #[test]
    fn writes_one_json_line_per_event() {
        let dir = tempfile::tempdir().unwrap();
        let unique = format!("sess1-{}", std::process::id());
        let mut log = TranscriptLogger::new(&unique, dir.path()).unwrap();
        log.log("user", "hello", None).unwrap();
        log.log(
            "assistant",
            "hi",
            Some(Usage {
                input_tokens: 3,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: 1,
                thinking_tokens: 0,
            }),
        )
        .unwrap();
        assert!(log.path().ends_with(format!("{unique}.jsonl")));
        let text = std::fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: TranscriptEntry = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first.role, "user");
        assert!(first.usage.is_none());
        let second: TranscriptEntry = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second.usage.unwrap().input_tokens, 3);
        let entries = log.read_entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].usage.as_ref().unwrap().output_tokens, 1);
    }
}
