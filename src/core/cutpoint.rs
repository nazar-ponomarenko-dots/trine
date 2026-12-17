//! Safe cut points for context compaction and history splitting.
//!
//! A cut may land on a user-turn boundary (preferred) or, when a single turn
//! is too large, on an assistant boundary that starts a new exchange. It
//! never lands inside an assistant tool-call ⇄ tool-result pair.

use std::collections::HashSet;

use crate::core::types::{ContentBlock, Message, Role};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PairError {
    #[error("tool call `{0}` has no matching tool result")]
    MissingResult(String),
    #[error("tool result `{0}` has no matching tool call")]
    OrphanResult(String),
    #[error("assistant tool calls are pending before the next `{0}` message")]
    PendingBeforeMessage(&'static str),
}

fn assistant_call_ids(message: &Message) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    let mut push = |id: &str| {
        if !id.is_empty() && seen.insert(id.to_string()) {
            ids.push(id.to_string());
        }
    };
    if let Some(calls) = &message.tool_calls {
        for call in calls {
            push(&call.id);
        }
    }
    for block in &message.content {
        if let ContentBlock::ToolCall { id, .. } = block {
            push(id);
        }
    }
    ids
}

fn tool_result_ids(message: &Message) -> Vec<String> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect()
}

fn role_label(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// Verify every assistant tool call has a result immediately following it
/// (before the next user/assistant turn) and every tool result belongs to a
/// pending call.
pub fn validate_tool_pairs(messages: &[Message]) -> Result<(), PairError> {
    let mut pending: Vec<String> = Vec::new();
    for message in messages {
        match message.role {
            Role::Assistant => {
                if let Some(first) = pending.first() {
                    return Err(PairError::MissingResult(first.clone()));
                }
                pending = assistant_call_ids(message);
            }
            Role::Tool => {
                if pending.is_empty() {
                    if let Some(block) = message.content.iter().find_map(|b| match b {
                        ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id),
                        _ => None,
                    }) {
                        return Err(PairError::OrphanResult(block.clone()));
                    }
                    continue;
                }
                for id in tool_result_ids(message) {
                    if let Some(index) = pending.iter().position(|pending_id| *pending_id == id) {
                        pending.remove(index);
                    } else {
                        return Err(PairError::OrphanResult(id));
                    }
                }
            }
            Role::User | Role::System => {
                if !pending.is_empty() {
                    return Err(PairError::PendingBeforeMessage(role_label(message.role)));
                }
            }
        }
    }
    if let Some(first) = pending.first() {
        return Err(PairError::MissingResult(first.clone()));
    }
    Ok(())
}

fn pending_after_prefix(messages: &[Message], boundary: usize) -> usize {
    let mut pending: HashSet<String> = HashSet::new();
    for message in &messages[..boundary] {
        match message.role {
            Role::Assistant => {
                pending.clear();
                for id in assistant_call_ids(message) {
                    pending.insert(id);
                }
            }
            Role::Tool => {
                for id in tool_result_ids(message) {
                    pending.remove(&id);
                }
            }
            Role::User | Role::System => pending.clear(),
        }
    }
    pending.len()
}

fn starts_with_tool_result(message: &Message) -> bool {
    message.role == Role::Tool
        || message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

/// A boundary is safe when every tool call in the prefix already has its
/// result and the suffix does not start with a tool result whose call lives
/// in the prefix.
pub fn is_safe_boundary(messages: &[Message], boundary: usize) -> bool {
    if boundary > messages.len() {
        return false;
    }
    if pending_after_prefix(messages, boundary) != 0 {
        return false;
    }
    boundary == messages.len() || !starts_with_tool_result(&messages[boundary])
}

fn is_turn_boundary(messages: &[Message], boundary: usize) -> bool {
    boundary < messages.len() && messages[boundary].role == Role::User
}

fn is_assistant_boundary(messages: &[Message], boundary: usize) -> bool {
    boundary < messages.len() && messages[boundary].role == Role::Assistant
}

/// Choose the closest safe boundary to `desired`. User-turn boundaries are
/// preferred; splitting a turn is only allowed on a safe assistant boundary.
pub fn safe_cut_index(messages: &[Message], desired: usize) -> usize {
    if messages.is_empty() {
        return 0;
    }
    let desired = desired.min(messages.len());
    if is_safe_boundary(messages, desired) {
        return desired;
    }
    // Find the closest safe boundary, preferring the backward side on
    // ties so the newer suffix starts at a whole assistant exchange.
    for distance in 1..=messages.len() {
        if distance <= desired {
            let index = desired - distance;
            if is_safe_boundary(messages, index)
                && (is_turn_boundary(messages, index) || is_assistant_boundary(messages, index))
            {
                return index;
            }
        }
        let index = desired + distance;
        if index <= messages.len()
            && is_safe_boundary(messages, index)
            && (is_turn_boundary(messages, index) || is_assistant_boundary(messages, index))
        {
            return index;
        }
    }
    if is_safe_boundary(messages, 0) {
        0
    } else {
        messages.len()
    }
}

/// Split a message history at the closest safe boundary, never breaking an
/// assistant tool-call/result pair.
pub fn split_preserving_pairs(
    messages: &[Message],
    desired: usize,
) -> (Vec<Message>, Vec<Message>) {
    let cut = safe_cut_index(messages, desired);
    (messages[..cut].to_vec(), messages[cut..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::ToolCall;

    fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            tool_calls: None,
        }
    }

    fn assistant_call(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: id.to_string(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                raw_arguments: None,
                thought_signature: None,
            }],
            tool_calls: Some(vec![ToolCall {
                id: id.to_string(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                raw_arguments: None,
                thought_signature: None,
            }]),
        }
    }

    fn tool_result(ids: &[&str]) -> Message {
        Message {
            role: Role::Tool,
            content: ids
                .iter()
                .map(|id| ContentBlock::ToolResult {
                    tool_call_id: id.to_string(),
                    name: "read".into(),
                    content: "ok".into(),
                    is_error: false,
                })
                .collect(),
            tool_calls: None,
        }
    }

    fn assistant_text(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            tool_calls: None,
        }
    }

    #[test]
    fn split_never_breaks_a_tool_pair() {
        let messages = vec![
            user("turn 1"),
            assistant_call("c1"),
            tool_result(&["c1"]),
            assistant_text("done 1"),
            user("turn 2"),
            assistant_call("c2"),
            tool_result(&["c2"]),
            assistant_text("done 2"),
        ];
        validate_tool_pairs(&messages).unwrap();
        // Cutting between call and result snaps back to before the call or
        // forward past the result; never inside.
        for desired in 0..=messages.len() {
            let (left, right) = split_preserving_pairs(&messages, desired);
            validate_tool_pairs(&left).unwrap();
            validate_tool_pairs(&right).unwrap();
        }
        // Cutting right between c1 and its result must keep them together.
        let cut = safe_cut_index(&messages, 2);
        assert!(cut == 1 || cut == 3, "cut was {cut}");
        assert_ne!(cut, 2);
    }

    #[test]
    fn user_boundary_is_preferred_over_assistant_split() {
        let messages = vec![
            user("turn 1"),
            assistant_call("c1"),
            tool_result(&["c1"]),
            assistant_text("done 1"),
            user("turn 2"),
            assistant_call("c2"),
            tool_result(&["c2"]),
        ];
        // Desired boundary is inside turn 1 between the tool call and its
        // result: snap back to the safe boundary before the call instead of
        // breaking the pair.
        assert_eq!(safe_cut_index(&messages, 2), 1);
        assert_eq!(safe_cut_index(&messages, 4), 4);
        // Split-turn is still allowed when the only safe boundary inside a
        // huge single turn is an assistant boundary.
        let single = vec![
            user("one huge turn"),
            assistant_call("c1"),
            tool_result(&["c1"]),
            assistant_text("next exchange"),
            assistant_call("c2"),
            tool_result(&["c2"]),
        ];
        assert_eq!(safe_cut_index(&single, 3), 3);
        assert_eq!(safe_cut_index(&single, 4), 4);
    }

    #[test]
    fn validator_flags_missing_orphan_and_pending() {
        let missing = vec![user("x"), assistant_call("c1")];
        assert!(matches!(
            validate_tool_pairs(&missing),
            Err(PairError::MissingResult(_))
        ));
        let orphan = vec![user("x"), tool_result(&["c1"])];
        assert!(matches!(
            validate_tool_pairs(&orphan),
            Err(PairError::OrphanResult(_))
        ));
        let pending = vec![user("x"), assistant_call("c1"), user("next")];
        assert!(matches!(
            validate_tool_pairs(&pending),
            Err(PairError::PendingBeforeMessage(_))
        ));
        let ok = vec![user("x"), assistant_call("c1"), tool_result(&["c1"])];
        validate_tool_pairs(&ok).unwrap();
    }

    #[test]
    fn fuzz_random_histories_never_split_tool_pairs() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..300 {
            let mut messages = Vec::new();
            let turns = 1 + (next(&mut seed) % 6) as usize;
            let mut call_id = 0usize;
            for turn in 0..turns {
                messages.push(user(&format!("turn {turn}")));
                let exchanges = 1 + (next(&mut seed) % 3) as usize;
                for _ in 0..exchanges {
                    let calls = 1 + (next(&mut seed) % 3) as usize;
                    let ids: Vec<String> = (0..calls)
                        .map(|_| {
                            call_id += 1;
                            format!("c{call_id}")
                        })
                        .collect();
                    let mut assistant = assistant_call(&ids[0]);
                    for id in &ids[1..] {
                        assistant.tool_calls.as_mut().unwrap().push(ToolCall {
                            id: id.clone(),
                            name: "read".into(),
                            arguments: serde_json::json!({}),
                            raw_arguments: None,
                            thought_signature: None,
                        });
                        assistant.content.push(ContentBlock::ToolCall {
                            id: id.clone(),
                            name: "read".into(),
                            arguments: serde_json::json!({}),
                            raw_arguments: None,
                            thought_signature: None,
                        });
                    }
                    messages.push(assistant);
                    if next(&mut seed).is_multiple_of(5) {
                        // Two tool messages for the same exchange.
                        messages.push(tool_result(&[&ids[0]]));
                        let rest: Vec<&str> = ids[1..].iter().map(String::as_str).collect();
                        if !rest.is_empty() {
                            messages.push(tool_result(&rest));
                        }
                    } else {
                        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
                        messages.push(tool_result(&refs));
                    }
                    if next(&mut seed).is_multiple_of(2) {
                        messages.push(assistant_text("note"));
                    }
                }
            }
            // Sanity: generator produces paired histories.
            validate_tool_pairs(&messages).unwrap();
            let desired = (next(&mut seed) as usize) % (messages.len() + 1);
            let cut = safe_cut_index(&messages, desired);
            assert!(is_safe_boundary(&messages, cut));
            let (left, right) = split_preserving_pairs(&messages, desired);
            assert_eq!(left.len(), cut);
            assert_eq!(left.len() + right.len(), messages.len());
            validate_tool_pairs(&left).unwrap();
            validate_tool_pairs(&right).unwrap();
        }
    }

    fn next(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *seed >> 33
    }
}
