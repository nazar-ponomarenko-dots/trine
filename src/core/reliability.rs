//! Protocol-hardening helpers shared by every agent loop:
//! - tool-argument repair (fenced / malformed / trailing-comma JSON)
//! - tool-call ⇄ tool-result pairing sanitizer
//! - completion gate that salvages complete leading tool calls from a
//!   length-truncated reply and names the dropped incomplete tail
//! - `did you mean` suggestions for misspelled tool names

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::core::types::{ContentBlock, Message, Role, StopReason, ToolCall};

pub const SYNTHETIC_MISSING_RESULT_MARKER: &str = "synthetic missing tool result";

fn invalid_arguments_error(call: &ToolCall, raw: &str) -> String {
    let preview: String = raw.chars().take(400).collect();
    let ellipsis = if raw.chars().count() > 400 { "…" } else { "" };
    format!(
        "tool `{}` received invalid JSON arguments. Raw input: {preview}{ellipsis}",
        call.name
    )
}

fn type_error(call: &ToolCall, value: &Value) -> String {
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    format!(
        "tool `{}` arguments must be a JSON object, got {kind}",
        call.name
    )
}

fn strip_code_fence(raw: &str) -> &str {
    let mut text = raw.trim().trim_start_matches('\u{FEFF}');
    if let Some(rest) = text.strip_prefix("```") {
        text = match rest.find('\n') {
            Some(newline) => &rest[newline + 1..],
            None => "",
        };
        text = text.trim_end();
        if let Some(stripped) = text.strip_suffix("```") {
            text = stripped.trim_end();
        }
    }
    text
}

/// Escape raw control characters that appear inside JSON string literals.
/// Models that emit multi-line file content in an argument often put literal
/// newlines/tabs inside a string; those make the document invalid JSON even
/// though the intended string value is unambiguous.
fn escape_control_in_strings(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 16);
    let mut in_string = false;
    let mut escape = false;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            if escape {
                out.push(c);
                escape = false;
            } else if c == '\\' {
                out.push(c);
                escape = true;
            } else if c == '"' {
                out.push(c);
                in_string = false;
            } else if c == '\n' || c == '\r' {
                if c == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                    i += 1;
                }
                out.push_str("\\n");
            } else if c == '\t' {
                out.push_str("\\t");
            } else if (c as u32) < 0x20 {
                out.push_str(&format!("\\u{:04x}", c as u32));
            } else {
                out.push(c);
            }
        } else {
            out.push(c);
            if c == '"' {
                in_string = true;
            }
        }
        i += 1;
    }
    out
}

fn remove_trailing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escape = false;
    for (i, &c) in chars.iter().enumerate() {
        if in_string {
            out.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            continue;
        }
        if c == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// First balanced JSON object/array span in `text` (ignores trailing prose).
fn extract_json_span(text: &str) -> Option<&str> {
    let start = text.find(['{', '['])?;
    let mut stack: Vec<char> = Vec::new();
    let mut in_string = false;
    let mut escape = false;
    for (offset, c) in text[start..].char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' | '[' => stack.push(c),
            '}' | ']' => {
                let expected = if c == '}' { '{' } else { '[' };
                if stack.pop() != Some(expected) {
                    return None;
                }
                if stack.is_empty() {
                    let end = start + offset + c.len_utf8();
                    return Some(&text[start..end]);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_json_lenient(raw: &str) -> Option<Value> {
    let cleaned = strip_code_fence(raw);
    if cleaned.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(cleaned) {
        return Some(value);
    }
    let escaped = escape_control_in_strings(cleaned);
    if let Ok(value) = serde_json::from_str::<Value>(&escaped) {
        return Some(value);
    }
    let mut search = 0usize;
    while let Some(offset) = escaped[search..].find(['{', '[']) {
        let start = search + offset;
        if let Some(span) = extract_json_span(&escaped[start..]) {
            let fixed = remove_trailing_commas(span);
            if let Ok(value) = serde_json::from_str::<Value>(&fixed) {
                return Some(value);
            }
        }
        search = start + 1;
    }
    None
}

fn decode_value(call: &ToolCall, value: Value, allow_string_wrap: bool) -> Result<Value, String> {
    match value {
        Value::Null => Ok(Value::Object(Map::new())),
        Value::Object(_) | Value::Array(_) => Ok(value),
        Value::String(ref inner) if allow_string_wrap => match parse_json_lenient(inner) {
            Some(parsed @ (Value::Object(_) | Value::Array(_))) => Ok(parsed),
            Some(Value::Null) => Ok(Value::Object(Map::new())),
            _ => Err(type_error(call, &value)),
        },
        other => Err(type_error(call, &other)),
    }
}

/// Parse and repair a model tool call's arguments. Accepts already-parsed
/// objects/arrays, fenced JSON, literal newlines inside strings, trailing
/// commas, a double-encoded JSON string, and empty/null arguments as `{}`.
/// Structural truncation is deliberately NOT auto-closed.
pub fn repair_tool_arguments(call: &ToolCall) -> Result<Value, String> {
    let raw = call.raw_arguments.as_deref().map(str::trim).unwrap_or("");
    match &call.arguments {
        Value::Object(_) | Value::Array(_) => Ok(call.arguments.clone()),
        Value::String(inner) => {
            if let Some(parsed) = parse_json_lenient(inner)
                && let Ok(value) = decode_value(call, parsed, false)
            {
                return Ok(value);
            }
            if !raw.is_empty() {
                if let Some(parsed) = parse_json_lenient(raw) {
                    return decode_value(call, parsed, true);
                }
                return Err(invalid_arguments_error(call, raw));
            }
            Err(type_error(call, &call.arguments))
        }
        Value::Null if raw.is_empty() => Ok(Value::Object(Map::new())),
        Value::Null => match parse_json_lenient(raw) {
            Some(parsed) => decode_value(call, parsed, true),
            None => Err(invalid_arguments_error(call, raw)),
        },
        other => {
            if !raw.is_empty()
                && let Some(parsed) = parse_json_lenient(raw)
                && let Ok(value) = decode_value(call, parsed, true)
            {
                return Ok(value);
            }
            Err(type_error(call, other))
        }
    }
}

/// True when a tool call looks structurally complete (name present and its
/// arguments parse/repair to a JSON object/array). Used by the completion gate
/// to decide which calls can be salvaged from a truncated reply.
pub fn is_complete_tool_call(call: &ToolCall) -> bool {
    if call.name.trim().is_empty() {
        return false;
    }
    let raw = call.raw_arguments.as_deref().map(str::trim).unwrap_or("");
    if raw.is_empty() {
        return matches!(call.arguments, Value::Object(_) | Value::Array(_));
    }
    matches!(
        parse_json_lenient(raw),
        Some(Value::Object(_)) | Some(Value::Array(_)) | Some(Value::Null)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionGate {
    pub stop_reason: StopReason,
    pub dropped: Vec<String>,
}

/// Completion gate: when a reply was cut off by the output limit, keep the
/// leading complete tool calls, drop the incomplete trailing block(s), and
/// report their names. Complete salvaged calls are re-classified as
/// `ToolCalls` so the harness can execute them instead of discarding the turn.
pub fn completion_gate(message: &mut Message, stop_reason: StopReason) -> CompletionGate {
    if stop_reason != StopReason::MaxTokens {
        return CompletionGate {
            stop_reason,
            dropped: Vec::new(),
        };
    }
    let calls: Vec<ToolCall> = if let Some(calls) = &message.tool_calls {
        calls.clone()
    } else {
        message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    raw_arguments,
                    thought_signature,
                } => Some(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    raw_arguments: raw_arguments.clone(),
                    thought_signature: thought_signature.clone(),
                }),
                _ => None,
            })
            .collect()
    };
    if calls.is_empty() {
        return CompletionGate {
            stop_reason,
            dropped: Vec::new(),
        };
    }
    let complete = calls
        .iter()
        .take_while(|call| is_complete_tool_call(call))
        .count();
    let dropped: Vec<String> = calls[complete..]
        .iter()
        .map(|call| {
            if call.name.trim().is_empty() {
                "<unnamed tool>".to_string()
            } else {
                call.name.clone()
            }
        })
        .collect();
    let kept: Vec<ToolCall> = calls.into_iter().take(complete).collect();
    let new_reason = if kept.is_empty() {
        StopReason::MaxTokens
    } else {
        StopReason::ToolCalls
    };
    if dropped.is_empty() && complete > 0 {
        // All calls were complete; still re-classify so they execute.
        return CompletionGate {
            stop_reason: new_reason,
            dropped,
        };
    }
    message
        .content
        .retain(|block| !matches!(block, ContentBlock::ToolCall { .. }));
    for call in &kept {
        message.content.push(ContentBlock::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            raw_arguments: call.raw_arguments.clone(),
            thought_signature: call.thought_signature.clone(),
        });
    }
    message.tool_calls = if kept.is_empty() { None } else { Some(kept) };
    CompletionGate {
        stop_reason: new_reason,
        dropped,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PairingReport {
    pub inserted_missing: usize,
    pub dropped_orphans: usize,
    pub merged_tool_messages: usize,
}

impl PairingReport {
    pub fn is_clean(&self) -> bool {
        self.inserted_missing == 0 && self.dropped_orphans == 0 && self.merged_tool_messages == 0
    }
}

fn assistant_calls(message: &Message) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |id: &str, name: &str| {
        if !id.is_empty() && seen.insert(id.to_string()) {
            out.push((id.to_string(), name.to_string()));
        }
    };
    if let Some(calls) = &message.tool_calls {
        for call in calls {
            push(&call.id, &call.name);
        }
    }
    for block in &message.content {
        if let ContentBlock::ToolCall { id, name, .. } = block {
            push(id, name);
        }
    }
    out
}

/// Make every assistant tool call have exactly one tool result immediately
/// after it, and drop orphan tool results. Consecutive tool messages are
/// merged into one (Anthropic requires all `tool_result` blocks in a single
/// user message). Safe to call before every provider request and idempotent.
pub fn sanitize_tool_messages(messages: &mut Vec<Message>) -> PairingReport {
    let mut report = PairingReport::default();
    let original = std::mem::take(messages);
    let mut out: Vec<Message> = Vec::with_capacity(original.len());
    let mut index = 0usize;
    while index < original.len() {
        let message = &original[index];
        if message.role == Role::Assistant {
            let calls = assistant_calls(message);
            if !calls.is_empty() {
                let mut j = index + 1;
                while j < original.len() && original[j].role == Role::Tool {
                    j += 1;
                }
                let tool_messages = j.saturating_sub(index + 1);
                if tool_messages > 1 {
                    report.merged_tool_messages += 1;
                }
                let mut existing: HashMap<&str, &ContentBlock> = HashMap::new();
                let call_ids: HashSet<&str> = calls.iter().map(|(id, _)| id.as_str()).collect();
                for tool_message in &original[index + 1..j] {
                    for block in &tool_message.content {
                        if let ContentBlock::ToolResult { tool_call_id, .. } = block {
                            if call_ids.contains(tool_call_id.as_str()) {
                                existing.entry(tool_call_id.as_str()).or_insert(block);
                            } else {
                                report.dropped_orphans += 1;
                            }
                        }
                    }
                }
                let mut results: Vec<ContentBlock> = Vec::with_capacity(calls.len());
                for (id, name) in calls {
                    if let Some(block) = existing.remove(id.as_str()) {
                        results.push((*block).clone());
                    } else {
                        report.inserted_missing += 1;
                        let content = json!({
                            "error": "tool result was missing (the call was interrupted or its result was dropped before completion)",
                            "synthetic": true,
                            "marker": SYNTHETIC_MISSING_RESULT_MARKER,
                        })
                        .to_string();
                        results.push(ContentBlock::ToolResult {
                            tool_call_id: id,
                            name,
                            content,
                            is_error: true,
                        });
                    }
                }
                out.push(message.clone());
                out.push(Message {
                    role: Role::Tool,
                    content: results,
                    tool_calls: None,
                });
                index = j;
                continue;
            }
            out.push(message.clone());
            index += 1;
            continue;
        }
        if message.role == Role::Tool {
            // Orphan: a tool result that does not immediately follow an
            // assistant message with tool calls.
            report.dropped_orphans += message
                .content
                .iter()
                .filter(|block| matches!(block, ContentBlock::ToolResult { .. }))
                .count();
            index += 1;
            continue;
        }
        out.push(message.clone());
        index += 1;
    }
    *messages = out;
    report
}

pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut row = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            row[j + 1] = (prev[j + 1] + 1).min(row[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut row);
    }
    prev[b.len()]
}

/// Closest known tool name for a misspelled call, used to make unknown-tool
/// errors actionable.
pub fn closest_name<'a>(input: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    let lowered = input.to_ascii_lowercase();
    let mut best: Option<(usize, &'a str)> = None;
    for candidate in candidates {
        let distance = levenshtein(&lowered, &candidate.to_ascii_lowercase());
        let max_allowed = if input.chars().count() <= 3 { 1 } else { 2 };
        if distance <= max_allowed
            && distance < input.chars().count().max(candidate.chars().count())
            && best.map(|(d, _)| distance < d).unwrap_or(true)
        {
            best = Some((distance, candidate));
        }
    }
    best.map(|(_, candidate)| candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, arguments: Value, raw: Option<&str>) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: name.into(),
            arguments,
            raw_arguments: raw.map(str::to_string),
            thought_signature: None,
        }
    }

    #[test]
    fn repairs_trailing_commas_and_fences() {
        let call = call(
            "write",
            Value::Null,
            Some("```json\n{\"path\":\"a.rs\",\"content\":\"x\",}\n```"),
        );
        let args = repair_tool_arguments(&call).unwrap();
        assert_eq!(args["path"], "a.rs");
        assert_eq!(args["content"], "x");
    }

    #[test]
    fn repairs_literal_newlines_inside_strings() {
        let call = call(
            "write",
            Value::Null,
            Some("{\"path\":\"a.txt\",\"content\":\"one\ntwo\"}"),
        );
        let args = repair_tool_arguments(&call).unwrap();
        assert_eq!(args["content"], "one\ntwo");
    }

    #[test]
    fn ignores_prose_around_json() {
        let call = call(
            "read",
            Value::Null,
            Some("Sure, arguments: {\"path\": \"a.rs\"} thanks"),
        );
        assert_eq!(repair_tool_arguments(&call).unwrap()["path"], "a.rs");
    }

    #[test]
    fn skips_non_json_brackets_in_leading_prose() {
        let call = call(
            "read",
            Value::Null,
            Some("Note [see below]: arguments are {\"path\": \"a.rs\"}"),
        );
        assert_eq!(repair_tool_arguments(&call).unwrap()["path"], "a.rs");
    }

    #[test]
    fn empty_or_null_arguments_become_empty_object() {
        assert_eq!(
            repair_tool_arguments(&call("todo", Value::Null, None)).unwrap(),
            json!({})
        );
        assert_eq!(
            repair_tool_arguments(&call("todo", Value::Null, Some("null"))).unwrap(),
            json!({})
        );
    }

    #[test]
    fn rejects_truncated_json_instead_of_closing_it() {
        let call = call(
            "write",
            Value::Null,
            Some("{\"path\":\"a.txt\",\"content\":\"half"),
        );
        let err = repair_tool_arguments(&call).unwrap_err();
        assert!(err.contains("invalid JSON arguments"), "{err}");
    }

    #[test]
    fn completion_gate_drops_incomplete_tail_and_keeps_complete_prefix() {
        let complete = call("read", json!({"path": "a.rs"}), Some("{\"path\":\"a.rs\"}"));
        let incomplete = call(
            "write",
            Value::Null,
            Some("{\"path\":\"b.rs\",\"content\":\"hal"),
        );
        let mut message = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "working".into(),
            }],
            tool_calls: Some(vec![complete.clone(), incomplete]),
        };
        let gate = completion_gate(&mut message, StopReason::MaxTokens);
        assert_eq!(gate.stop_reason, StopReason::ToolCalls);
        assert_eq!(gate.dropped, vec!["write".to_string()]);
        let calls = message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read");
        assert!(
            message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { .. }))
        );
        assert!(
            message
                .content
                .iter()
                .filter(|b| matches!(b, ContentBlock::ToolCall { .. }))
                .count()
                == 1
        );
    }

    #[test]
    fn completion_gate_with_only_incomplete_call_stays_max_tokens() {
        let incomplete = call("write", Value::Null, Some("{\"path\":\"b.rs\""));
        let mut message = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: incomplete.id.clone(),
                name: incomplete.name.clone(),
                arguments: incomplete.arguments.clone(),
                raw_arguments: incomplete.raw_arguments.clone(),
                thought_signature: None,
            }],
            tool_calls: Some(vec![incomplete]),
        };
        let gate = completion_gate(&mut message, StopReason::MaxTokens);
        assert_eq!(gate.stop_reason, StopReason::MaxTokens);
        assert_eq!(gate.dropped, vec!["write".to_string()]);
        assert!(message.tool_calls.is_none());
        assert!(
            !message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolCall { .. }))
        );
    }

    #[test]
    fn completion_gate_does_not_touch_non_truncated_replies() {
        let incomplete = call("write", Value::Null, Some("{bad"));
        let mut message = Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: Some(vec![incomplete]),
        };
        let gate = completion_gate(&mut message, StopReason::ToolCalls);
        assert_eq!(gate.stop_reason, StopReason::ToolCalls);
        assert!(gate.dropped.is_empty());
        assert_eq!(message.tool_calls.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn pairing_inserts_missing_results_in_call_order() {
        let mut messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text: "go".into() }],
                tool_calls: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![],
                tool_calls: Some(vec![
                    call("read", json!({"path": "a"}), None),
                    ToolCall {
                        id: "call_2".into(),
                        name: "read".into(),
                        arguments: json!({"path": "b"}),
                        raw_arguments: None,
                        thought_signature: None,
                    },
                ]),
            },
            Message {
                role: Role::Tool,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "call_2".into(),
                    name: "read".into(),
                    content: "second".into(),
                    is_error: false,
                }],
                tool_calls: None,
            },
        ];
        let report = sanitize_tool_messages(&mut messages);
        assert_eq!(report.inserted_missing, 1);
        assert_eq!(report.dropped_orphans, 0);
        assert_eq!(messages.len(), 3);
        let results = &messages[2].content;
        assert_eq!(results.len(), 2);
        match &results[0] {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error,
                content,
                ..
            } => {
                assert_eq!(tool_call_id, "call_1");
                assert!(is_error);
                assert!(content.contains("missing"));
            }
            other => panic!("unexpected {other:?}"),
        }
        match &results[1] {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                assert_eq!(tool_call_id, "call_2");
                assert_eq!(content, "second");
            }
            other => panic!("unexpected {other:?}"),
        }
        let second = sanitize_tool_messages(&mut messages);
        assert!(second.is_clean());
    }

    #[test]
    fn pairing_merges_tool_messages_and_drops_orphans_and_duplicates() {
        let mut messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text: "go".into() }],
                tool_calls: None,
            },
            Message {
                role: Role::Tool,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "stale".into(),
                    name: "read".into(),
                    content: "stale".into(),
                    is_error: false,
                }],
                tool_calls: None,
            },
            Message {
                role: Role::Assistant,
                content: vec![],
                tool_calls: Some(vec![
                    call("read", json!({"path": "a"}), None),
                    ToolCall {
                        id: "call_2".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "ls"}),
                        raw_arguments: None,
                        thought_signature: None,
                    },
                ]),
            },
            Message {
                role: Role::Tool,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "call_1".into(),
                    name: "read".into(),
                    content: "one".into(),
                    is_error: false,
                }],
                tool_calls: None,
            },
            Message {
                role: Role::Tool,
                content: vec![
                    ContentBlock::ToolResult {
                        tool_call_id: "call_2".into(),
                        name: "bash".into(),
                        content: "two".into(),
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        tool_call_id: "bogus".into(),
                        name: "bash".into(),
                        content: "bogus".into(),
                        is_error: false,
                    },
                ],
                tool_calls: None,
            },
        ];
        let report = sanitize_tool_messages(&mut messages);
        assert_eq!(report.merged_tool_messages, 1);
        assert_eq!(report.dropped_orphans, 2);
        assert_eq!(report.inserted_missing, 0);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].content.len(), 2);
    }

    #[test]
    fn closest_name_suggests_near_miss_tools() {
        let names = ["read", "edit", "write", "bash", "glob", "grep", "todo"];
        assert_eq!(closest_name("red", &names), Some("read"));
        assert_eq!(closest_name("edti", &names), Some("edit"));
        assert_eq!(closest_name("bashh", &names), Some("bash"));
        assert_eq!(closest_name("completely_different", &names), None);
        assert_eq!(closest_name("", &names), None);
    }
}
