//! Loop guards shared by agent loops:
//! - `ToolRepeatGuard`: note on 3 identical consecutive calls, block/stop at
//!   20 (thresholds follow the openclaw tool-repeat guard).
//! - `is_repetition_dominated`: detects assistant replies dominated by one
//!   repeated line or a repeated short window, so a degenerate loop is
//!   abandoned instead of accepted as a final answer.

use std::collections::HashMap;

use serde_json::Value;

use crate::core::types::ToolCall;

pub const TOOL_REPEAT_NOTE_AT: usize = 3;
pub const TOOL_REPEAT_STOP_AT: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepeatAction {
    None,
    Note { name: String, count: usize },
    Stop { name: String, count: usize },
}

#[derive(Debug, Clone, Default)]
pub struct ToolRepeatGuard {
    key: Option<String>,
    count: usize,
}

impl ToolRepeatGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.key = None;
        self.count = 0;
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn observe(&mut self, call: &ToolCall) -> RepeatAction {
        let key = call_key(call);
        if self.key.as_deref() == Some(key.as_str()) {
            self.count += 1;
        } else {
            self.key = Some(key);
            self.count = 1;
        }
        if self.count >= TOOL_REPEAT_STOP_AT {
            RepeatAction::Stop {
                name: call.name.clone(),
                count: self.count,
            }
        } else if self.count == TOOL_REPEAT_NOTE_AT {
            RepeatAction::Note {
                name: call.name.clone(),
                count: self.count,
            }
        } else {
            RepeatAction::None
        }
    }
}

fn call_key(call: &ToolCall) -> String {
    let args = if call.arguments.is_null() {
        call.raw_arguments
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    } else {
        canonical_json(&call.arguments)
    };
    format!("{}\0{args}", call.name)
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&map[key]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

pub fn repeat_note(name: &str, count: usize) -> String {
    format!(
        "[System note: you called `{name}` with the same arguments {count} times in a row.          Repeating it is unlikely to help. Change the approach: use different arguments or          another tool, ask the user, or answer with what you have.]"
    )
}

pub fn repeat_stop_reason(name: &str, count: usize) -> String {
    format!(
        "tool repeat limit: `{name}` was called with identical arguments {count} times in a row"
    )
}

const WINDOW_CHARS: usize = 60;
const MIN_REPEATS: usize = 5;
const MAX_SCAN_CHARS: usize = 64_000;

/// Detect a reply dominated by repeated lines or repeated >=60-char windows.
/// Mirrors the openclaw/Hermes repetition guard heuristics: a degenerate
/// output must not be accepted as a final answer.
pub fn is_repetition_dominated(text: &str) -> bool {
    let chars: Vec<char> = text.chars().take(MAX_SCAN_CHARS).collect();
    if chars.is_empty() {
        return false;
    }
    let total_chars = chars.len();
    // Line-based dominance.
    let mut line_counts: HashMap<&str, usize> = HashMap::new();
    let mut line_count = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            *line_counts.entry(trimmed).or_insert(0) += 1;
            line_count += 1;
        }
    }
    if line_count >= MIN_REPEATS && line_counts.len() > line_count / 2 {
        // Many distinct lines: not line-dominated; still let the window
        // detector catch a single repeated long phrase inside prose.
    } else {
        let dominant_chars = total_chars / 2;
        let mut repeated_line_chars = 0usize;
        for (line, count) in &line_counts {
            if *count >= MIN_REPEATS {
                repeated_line_chars = repeated_line_chars.max(line.chars().count() * *count);
            }
        }
        if repeated_line_chars >= dominant_chars && repeated_line_chars > 0 {
            return true;
        }
    }
    if total_chars < WINDOW_CHARS + MIN_REPEATS {
        return false;
    }
    // Window-based dominance: repeated 60-char windows covering at least half
    // the text, at least 5 times.
    let needed = MIN_REPEATS.max((total_chars / 2).div_ceil(WINDOW_CHARS));
    let mut windows: HashMap<&[char], (usize, usize)> = HashMap::new();
    let mut start = 0usize;
    while start + WINDOW_CHARS <= total_chars {
        let window = &chars[start..start + WINDOW_CHARS];
        if let Some((count, end)) = windows.get_mut(window) {
            if start < *end {
                start += 1;
                continue;
            }
            *count += 1;
            *end = start + WINDOW_CHARS;
            if *count >= needed {
                return true;
            }
        } else {
            windows.insert(window, (1, start + WINDOW_CHARS));
        }
        start += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str, name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
            raw_arguments: None,
            thought_signature: None,
        }
    }

    #[test]
    fn tool_repeat_guard_notes_at_three_and_stops_at_twenty() {
        let mut guard = ToolRepeatGuard::new();
        let c = call("1", "read", json!({"path": "a.rs", "limit": 10}));
        assert_eq!(guard.observe(&c), RepeatAction::None);
        assert_eq!(guard.observe(&c), RepeatAction::None);
        assert_eq!(
            guard.observe(&c),
            RepeatAction::Note {
                name: "read".into(),
                count: 3
            }
        );
        for _ in 4..TOOL_REPEAT_STOP_AT {
            assert_eq!(guard.observe(&c), RepeatAction::None);
        }
        let stopped = guard.observe(&c);
        assert_eq!(
            stopped,
            RepeatAction::Stop {
                name: "read".into(),
                count: TOOL_REPEAT_STOP_AT
            }
        );
    }

    #[test]
    fn tool_repeat_guard_resets_on_different_arguments() {
        let mut guard = ToolRepeatGuard::new();
        for _ in 0..5 {
            guard.observe(&call("1", "read", json!({"path": "a.rs"})));
        }
        let action = guard.observe(&call("2", "read", json!({"path": "b.rs"})));
        assert_eq!(action, RepeatAction::None);
        assert_eq!(guard.count(), 1);
    }

    #[test]
    fn detects_repeated_lines() {
        let text = "I will check again.\n".repeat(20);
        assert!(is_repetition_dominated(&text));
        assert!(!is_repetition_dominated(
            "normal answer with several lines\nthat are all distinct\nthanks"
        ));
        assert!(!is_repetition_dominated(""));
    }

    #[test]
    fn detects_repeated_window_in_one_line() {
        let phrase = "the same very long sentence keeps repeating over and over again. ";
        let text = phrase.repeat(15);
        assert!(is_repetition_dominated(&text));
    }
}
