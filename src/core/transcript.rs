use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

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

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub struct TranscriptLogger {
    path: PathBuf,
    writer: BufWriter<std::fs::File>,
}

pub type JsonlTranscript = TranscriptLogger;

impl TranscriptLogger {
    pub fn new(session_id: &str, dir: &Path) -> Result<Self, std::io::Error> {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
        let path = dir.join(format!("{}.jsonl", session_id));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        Ok(Self {
            path,
            writer: BufWriter::new(file),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_entries(&self) -> Vec<TranscriptEntry> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    pub fn log(
        &mut self,
        role: &str,
        content: &str,
        usage: Option<Usage>,
    ) -> Result<(), std::io::Error> {
        let entry = TranscriptEntry {
            ts: unix_now_secs(),
            role: role.to_string(),
            content: content.to_string(),
            usage,
        };
        let mut line = serde_json::to_string(&entry)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()?;
        Ok(())
    }
}

pub fn truncate_before_last_user(path: &Path) -> std::io::Result<usize> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(0);
    };
    let lines: Vec<&str> = text.lines().collect();
    let Some(keep) = lines.iter().rposition(|line| {
        serde_json::from_str::<TranscriptEntry>(line)
            .map(|entry| entry.role == "user")
            .unwrap_or(false)
    }) else {
        return Ok(0);
    };
    let removed = lines.len() - keep;
    let mut out = String::new();
    for line in &lines[..keep] {
        out.push_str(line);
        out.push('\n');
    }
    std::fs::write(path, out)?;
    Ok(removed)
}

pub fn replay_history(path: &Path, max_chars: usize) -> Vec<Message> {
    let entries: Vec<TranscriptEntry> = match std::fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect(),
        Err(_) => Vec::new(),
    };
    let mut picked: Vec<TranscriptEntry> = Vec::new();
    let mut budget = max_chars;
    for entry in entries.iter().rev() {
        let role = entry.role.as_str();
        if (role == "user" || role == "assistant") && !entry.content.trim().is_empty() {
            let chars = entry.content.chars().count();
            if chars > budget {
                break;
            }
            budget -= chars;
            picked.push(entry.clone());
        }
    }
    picked.reverse();
    while picked
        .first()
        .map(|e| e.role.as_str() != "user")
        .unwrap_or(false)
    {
        picked.remove(0);
    }
    picked
        .into_iter()
        .map(|entry| Message {
            role: if entry.role == "user" {
                Role::User
            } else {
                Role::Assistant
            },
            content: vec![ContentBlock::Text {
                text: entry.content,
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
    }
}
