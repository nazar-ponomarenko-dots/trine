//! Budget-aware pruning of tool results before they reach the model.
//!
//! Large tool outputs are the main driver of context growth in long agent
//! sessions. Instead of waiting for a full compaction cliff, this module
//! replaces the middle of old results with a deterministic head/tail
//! skeleton, keeps the first error line, and preserves an existing spill
//! artifact pointer so the model can still fetch the full log when needed.
//!
//! Pruning is batched: a rewrite is only applied when the selected batch
//! reclaims at least [MinimumReclaim] tokens, which avoids churning many
//! small results for a negligible gain.

use crate::core::context::{ContextSlice, estimate_tokens};
use crate::core::types::{ContentBlock, Message, Role};

pub const DEFAULT_HEAD_LINES: usize = 2;
pub const DEFAULT_TAIL_LINES: usize = 10;
pub const DEFAULT_MIN_CHARS: usize = 400;
/// The newest N tool-result messages always stay intact.
pub const DEFAULT_KEEP_RECENT: usize = 2;
/// Pruning starts once the current tape reaches this share of the budget.
pub const DEFAULT_START_PERCENT: usize = 70;
pub const DEFAULT_MIN_RECLAIM_TOKENS: usize = 128;
pub const PRUNE_MARKER: &str = "pruned to fit context";

/// Batch policy: only apply a pruning batch when it reclaims at least this
/// many estimated tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MinimumReclaim {
    pub min_tokens: usize,
}

impl MinimumReclaim {
    pub const fn tokens(min_tokens: usize) -> Self {
        Self { min_tokens }
    }
}

impl Default for MinimumReclaim {
    fn default() -> Self {
        Self {
            min_tokens: DEFAULT_MIN_RECLAIM_TOKENS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrunePolicy {
    pub head_lines: usize,
    pub tail_lines: usize,
    pub min_chars: usize,
    pub keep_recent: usize,
    pub start_percent: usize,
    pub minimum_reclaim: MinimumReclaim,
    /// Keep the first line mentioning an error even when it is not in the
    /// head lines, so debugging information survives pruning.
    pub preserve_first_error_line: bool,
}

impl Default for PrunePolicy {
    fn default() -> Self {
        Self {
            head_lines: DEFAULT_HEAD_LINES,
            tail_lines: DEFAULT_TAIL_LINES,
            min_chars: DEFAULT_MIN_CHARS,
            keep_recent: DEFAULT_KEEP_RECENT,
            start_percent: DEFAULT_START_PERCENT,
            minimum_reclaim: MinimumReclaim::default(),
            preserve_first_error_line: true,
        }
    }
}

impl PrunePolicy {
    pub fn with_minimum_reclaim(mut self, minimum_reclaim: MinimumReclaim) -> Self {
        self.minimum_reclaim = minimum_reclaim;
        self
    }

    pub fn with_keep_recent(mut self, keep_recent: usize) -> Self {
        self.keep_recent = keep_recent;
        self
    }

    pub fn with_start_percent(mut self, start_percent: usize) -> Self {
        self.start_percent = start_percent.clamp(1, 100);
        self
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneStats {
    pub pruned_blocks: usize,
    pub reclaimed_tokens: u64,
    pub reclaimed_chars: u64,
}

impl PruneStats {
    pub fn is_empty(&self) -> bool {
        self.pruned_blocks == 0
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SkeletonOptions<'a> {
    pub head_lines: usize,
    pub tail_lines: usize,
    pub marker: &'a str,
    pub preserve_first_error_line: bool,
    pub is_error: bool,
}

impl<'a> SkeletonOptions<'a> {
    pub fn new(head_lines: usize, tail_lines: usize, marker: &'a str) -> Self {
        Self {
            head_lines,
            tail_lines,
            marker,
            preserve_first_error_line: true,
            is_error: false,
        }
    }

    pub fn with_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }
}

/// First line that looks like an error, if any.
pub fn first_error_line(content: &str) -> Option<&str> {
    const NEEDLES: [&str; 8] = [
        "error",
        "panicked",
        "failed",
        "exception",
        "traceback",
        "fatal",
        "exit code",
        "exit status",
    ];
    content.lines().find(|line| {
        let lower = line.to_ascii_lowercase();
        NEEDLES.iter().any(|needle| lower.contains(needle))
    })
}

/// Pull an existing spill artifact pointer out of tool output. Supports the
/// bash JSON envelope and human-readable `[full log: ...]` markers.
pub fn extract_spill_pointer(content: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(content)
        && let Some(path) = value.get("artifact_path").and_then(|v| v.as_str())
        && !path.trim().is_empty()
    {
        return Some(path.to_string());
    }
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("[full log:")
            .or_else(|| trimmed.strip_prefix("[full output:"))
        {
            let path = rest.trim_end_matches(']').trim();
            if !path.is_empty() {
                return Some(path.to_string());
            }
        }
    }
    None
}

/// Replace the middle of a long output with a deterministic head/tail
/// skeleton. Returns the input unchanged when there are too few lines.
pub fn skeletonize(content: &str, options: &SkeletonOptions<'_>) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let keep = options.head_lines + options.tail_lines;
    if lines.len() <= keep.saturating_add(1) {
        return content.to_string();
    }
    let head_end = options.head_lines.min(lines.len());
    let tail_start = lines.len().saturating_sub(options.tail_lines).max(head_end);
    let head = &lines[..head_end];
    let tail = &lines[tail_start..];
    let dropped_lines = tail_start.saturating_sub(head_end);
    let kept_chars: usize = head
        .iter()
        .chain(tail.iter())
        .map(|line| line.chars().count() + 1)
        .sum();
    let dropped_chars = content.chars().count().saturating_sub(kept_chars);
    let mut out = String::new();
    for line in head {
        out.push_str(line);
        out.push('\n');
    }
    if options.preserve_first_error_line {
        let error_line = if options.is_error {
            lines
                .iter()
                .copied()
                .find(|line| !line.trim().is_empty())
                .or_else(|| first_error_line(content))
        } else {
            first_error_line(content)
        };
        if let Some(error_line) = error_line
            && !head.contains(&error_line)
        {
            out.push_str("[first error] ");
            out.push_str(error_line.trim_end());
            out.push('\n');
        }
    }
    out.push_str(&format!(
        "… [{dropped_lines} lines {marker}; {dropped_chars} chars dropped]\n",
        marker = options.marker
    ));
    for (index, line) in tail.iter().enumerate() {
        out.push_str(line);
        if index + 1 < tail.len() {
            out.push('\n');
        }
    }
    if let Some(pointer) = extract_spill_pointer(content) {
        out.push_str(&format!("\n[full output: {pointer}]"));
    }
    out
}

/// Skeletonize one tool result with the given policy, preserving its spill
/// pointer and first error line.
pub fn prune_tool_content(content: &str, policy: &PrunePolicy, is_error: bool) -> String {
    let options = SkeletonOptions {
        head_lines: policy.head_lines,
        tail_lines: policy.tail_lines,
        marker: PRUNE_MARKER,
        preserve_first_error_line: policy.preserve_first_error_line,
        is_error,
    };
    // Tool results are often JSON envelopes with one-line escaped strings
    // (bash stdout/stderr, read body, grep hits). Skeletonize those long
    // string fields in place while keeping the envelope valid JSON and the
    // spill pointer intact.
    if let Ok(serde_json::Value::Object(mut object)) =
        serde_json::from_str::<serde_json::Value>(content)
    {
        let mut changed = false;
        for key in [
            "stdout", "stderr", "content", "body", "text", "patch", "tail", "output",
        ] {
            if let Some(serde_json::Value::String(text)) = object.get(key)
                && text.chars().count() > policy.min_chars
            {
                let pruned = skeletonize(text, &options);
                if pruned.len() < text.len() {
                    object.insert(key.to_string(), serde_json::Value::String(pruned));
                    changed = true;
                }
            }
        }
        // Large arrays of strings (e.g. grep hits, file lists) are reduced
        // to head/tail entries with a marker object.
        for (key, value) in object.clone() {
            if let serde_json::Value::Array(items) = value
                && items.len() > policy.head_lines + policy.tail_lines + 1
                && serde_json::to_string(&items)
                    .map(|s| s.chars().count() > policy.min_chars)
                    .unwrap_or(false)
            {
                let head = items.iter().take(policy.head_lines);
                let tail = items
                    .iter()
                    .skip(items.len().saturating_sub(policy.tail_lines));
                let mut kept: Vec<serde_json::Value> = head.cloned().collect();
                kept.push(serde_json::json!(format!(
                    "… [{} items {PRUNE_MARKER}]",
                    items.len()
                )));
                kept.extend(tail.cloned());
                object.insert(key, serde_json::Value::Array(kept));
                changed = true;
            }
        }
        if changed {
            if let Some(pointer) = extract_spill_pointer(content) {
                object.insert(
                    "pruned".to_string(),
                    serde_json::Value::String(format!(
                        "… [{PRUNE_MARKER}; full output: {pointer}]"
                    )),
                );
            } else {
                object.insert(
                    "pruned".to_string(),
                    serde_json::Value::String(format!("… [{PRUNE_MARKER}]")),
                );
            }
            let serialized = serde_json::Value::Object(object).to_string();
            if serialized.len() < content.len() {
                return serialized;
            }
        }
        return content.to_string();
    }
    skeletonize(content, &options)
}

pub fn estimate_block_tokens(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text { text } | ContentBlock::Thinking { text, .. } => estimate_tokens(text),
        ContentBlock::ToolCall {
            name, arguments, ..
        } => estimate_tokens(name) + estimate_tokens(&arguments.to_string()),
        ContentBlock::ToolResult { name, content, .. } => {
            estimate_tokens(name) + estimate_tokens(content)
        }
    }
}

pub fn estimate_messages_tokens(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|message| {
            let content: usize = message
                .content
                .iter()
                .map(estimate_block_tokens)
                .sum::<usize>();
            let calls = if message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
            {
                0
            } else {
                message
                    .tool_calls
                    .iter()
                    .flatten()
                    .map(|call| {
                        estimate_tokens(&call.name) + estimate_tokens(&call.arguments.to_string())
                    })
                    .sum::<usize>()
            };
            content + calls
        })
        .sum()
}

/// Prune old tool-result blocks in place. The newest `policy.keep_recent`
/// tool messages are protected, as are blocks below `policy.min_chars`.
/// The whole batch is only applied when it reclaims at least
/// `policy.minimum_reclaim.min_tokens`.
pub fn prune_tool_messages(
    messages: &mut [Message],
    policy: &PrunePolicy,
    threshold_tokens: usize,
) -> PruneStats {
    if threshold_tokens == 0 {
        return PruneStats::default();
    }
    let total_before = estimate_messages_tokens(messages);
    let start_tokens = threshold_tokens.saturating_mul(policy.start_percent) / 100;
    if total_before < start_tokens {
        return PruneStats::default();
    }
    let tool_message_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == Role::Tool)
        .map(|(index, _)| index)
        .collect();
    if tool_message_indices.len() <= policy.keep_recent {
        return PruneStats::default();
    }
    let protected_from = tool_message_indices[tool_message_indices.len() - policy.keep_recent];
    let excess = total_before.saturating_sub(start_tokens) as u64;

    let mut selected: Vec<(usize, usize, String, u64)> = Vec::new();
    let mut reclaimed = 0u64;
    'outer: for (msg_index, message) in messages.iter().enumerate() {
        if message.role != Role::Tool || msg_index >= protected_from {
            continue;
        }
        for (block_index, block) in message.content.iter().enumerate() {
            let ContentBlock::ToolResult {
                content, is_error, ..
            } = block
            else {
                continue;
            };
            if content.chars().count() <= policy.min_chars {
                continue;
            }
            let pruned = prune_tool_content(content, policy, *is_error);
            if pruned.len() >= content.len() {
                continue;
            }
            let before = estimate_tokens(content);
            let after = estimate_tokens(&pruned);
            let gain = before.saturating_sub(after) as u64;
            if gain == 0 {
                continue;
            }
            reclaimed += gain;
            selected.push((msg_index, block_index, pruned, gain));
            if reclaimed >= excess && reclaimed >= policy.minimum_reclaim.min_tokens as u64 {
                break 'outer;
            }
        }
    }
    if selected.is_empty() || reclaimed < policy.minimum_reclaim.min_tokens as u64 {
        return PruneStats::default();
    }
    let mut stats = PruneStats {
        pruned_blocks: 0,
        reclaimed_tokens: 0,
        reclaimed_chars: 0,
    };
    for (msg_index, block_index, pruned, gain) in selected {
        if let Some(ContentBlock::ToolResult { content, .. }) =
            messages[msg_index].content.get_mut(block_index)
        {
            let old_chars = content.chars().count() as u64;
            let new_chars = pruned.chars().count() as u64;
            *content = pruned;
            stats.pruned_blocks += 1;
            stats.reclaimed_tokens += gain;
            stats.reclaimed_chars += old_chars.saturating_sub(new_chars);
        }
    }
    stats
}

/// Same budget-aware batch policy for stateless packet slices. The newest
/// `keep_recent` slices stay intact; large file bodies, command tails and
/// notes are reduced to head/tail skeletons.
pub fn prune_slices(
    slices: &mut [ContextSlice],
    policy: &PrunePolicy,
    threshold_tokens: usize,
) -> PruneStats {
    if threshold_tokens == 0 || slices.is_empty() {
        return PruneStats::default();
    }
    let total_before: usize = slices
        .iter()
        .map(|slice| estimate_tokens(&slice.render()))
        .sum();
    let start_tokens = threshold_tokens.saturating_mul(policy.start_percent) / 100;
    if total_before < start_tokens {
        return PruneStats::default();
    }
    let excess = total_before.saturating_sub(start_tokens) as u64;
    let protected_from = slices.len().saturating_sub(policy.keep_recent);
    let mut selected: Vec<(usize, ContextSlice, u64)> = Vec::new();
    let mut reclaimed = 0u64;
    'outer: for (index, slice) in slices.iter().enumerate() {
        if index >= protected_from {
            continue;
        }
        let before_render = slice.render();
        let before_tokens = estimate_tokens(&before_render);
        let options = SkeletonOptions {
            head_lines: policy.head_lines,
            tail_lines: policy.tail_lines,
            marker: PRUNE_MARKER,
            preserve_first_error_line: policy.preserve_first_error_line,
            is_error: matches!(
                slice,
                ContextSlice::CommandTail { exit_code, .. } if *exit_code != 0
            ),
        };
        let pruned = match slice {
            ContextSlice::FileLines {
                hashlined_body,
                pinned,
                ..
            } if !*pinned && hashlined_body.chars().count() > policy.min_chars => {
                let body = skeletonize(hashlined_body, &options);
                if body.len() >= hashlined_body.len() {
                    continue;
                }
                let mut copy = slice.clone();
                if let ContextSlice::FileLines { hashlined_body, .. } = &mut copy {
                    *hashlined_body = body;
                }
                Some(copy)
            }
            ContextSlice::CommandTail { tail, .. } if tail.chars().count() > policy.min_chars => {
                let new_tail = skeletonize(tail, &options);
                if new_tail.len() >= tail.len() {
                    continue;
                }
                let mut copy = slice.clone();
                if let ContextSlice::CommandTail { tail, .. } = &mut copy {
                    *tail = new_tail;
                }
                Some(copy)
            }
            ContextSlice::RagNote { text, .. } if text.chars().count() > policy.min_chars => {
                let new_text = skeletonize(text, &options);
                if new_text.len() >= text.len() {
                    continue;
                }
                let mut copy = slice.clone();
                if let ContextSlice::RagNote { text, .. } = &mut copy {
                    *text = new_text;
                }
                Some(copy)
            }
            _ => None,
        };
        let Some(pruned) = pruned else {
            continue;
        };
        let after_tokens = estimate_tokens(&pruned.render());
        let gain = before_tokens.saturating_sub(after_tokens) as u64;
        if gain == 0 {
            continue;
        }
        reclaimed += gain;
        selected.push((index, pruned, gain));
        if reclaimed >= excess && reclaimed >= policy.minimum_reclaim.min_tokens as u64 {
            break 'outer;
        }
    }
    if selected.is_empty() || reclaimed < policy.minimum_reclaim.min_tokens as u64 {
        return PruneStats::default();
    }
    let mut stats = PruneStats::default();
    for (index, pruned, gain) in selected {
        let old_chars = slices[index].render().chars().count() as u64;
        let new_chars = pruned.render().chars().count() as u64;
        slices[index] = pruned;
        stats.pruned_blocks += 1;
        stats.reclaimed_tokens += gain;
        stats.reclaimed_chars += old_chars.saturating_sub(new_chars);
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::ContentBlock;

    fn tool_msg(name: &str, content: &str, is_error: bool) -> Message {
        Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: format!("call-{name}"),
                name: name.to_string(),
                content: content.to_string(),
                is_error,
            }],
            tool_calls: None,
        }
    }

    fn heavy(lines: usize) -> String {
        (0..lines)
            .map(|line| format!("line {line:03}: {}", "x".repeat(60)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn skeleton_keeps_head_tail_and_first_error_line() {
        let mut content = heavy(120);
        content = content.replacen(
            "line 060:",
            "error[E0425]: cannot find value foo\nline 060:",
            1,
        );
        let policy = PrunePolicy::default();
        let pruned = prune_tool_content(&content, &policy, false);
        assert!(pruned.contains("line 000:"), "{pruned}");
        assert!(pruned.contains("line 001:"), "{pruned}");
        assert!(pruned.contains("line 119:"), "{pruned}");
        assert!(pruned.contains("[first error] error[E0425]"), "{pruned}");
        assert!(pruned.contains(PRUNE_MARKER), "{pruned}");
        assert!(pruned.lines().count() < 30, "{}", pruned.lines().count());
    }

    #[test]
    fn skeleton_preserves_spill_pointer() {
        let content = serde_json::json!({
            "command": "seq 1 500",
            "exit_code": 0,
            "stdout": heavy(60),
            "stderr": heavy(60),
            "artifact_path": ".trine/artifacts/tool_bash.log"
        })
        .to_string();
        let pruned = prune_tool_content(&content, &PrunePolicy::default(), false);
        assert!(
            pruned.contains("full output: .trine/artifacts/tool_bash.log"),
            "{pruned}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&pruned).unwrap();
        assert_eq!(parsed["artifact_path"], ".trine/artifacts/tool_bash.log");
        assert_eq!(
            extract_spill_pointer(&content).as_deref(),
            Some(".trine/artifacts/tool_bash.log")
        );
    }

    #[test]
    fn batch_policy_skips_when_reclaim_is_below_minimum() {
        let mut messages = vec![
            tool_msg("read", &heavy(30), false),
            tool_msg("read", &heavy(30), false),
            tool_msg("read", &heavy(30), false),
        ];
        let len_before: usize = messages
            .iter()
            .map(|m| estimate_messages_tokens(std::slice::from_ref(m)))
            .sum();
        let policy = PrunePolicy::default().with_minimum_reclaim(MinimumReclaim::tokens(100_000));
        let stats = prune_tool_messages(&mut messages, &policy, len_before / 2);
        assert!(stats.is_empty(), "{stats:?}");
        assert_eq!(
            estimate_messages_tokens(&messages),
            len_before,
            "no message may be rewritten when the batch misses MinimumReclaim"
        );
    }

    #[test]
    fn recent_results_are_protected_and_batch_is_applied() {
        let mut messages = vec![
            tool_msg("read", &heavy(200), false),
            tool_msg("bash", &heavy(200), true),
            tool_msg("read", &heavy(200), false),
            tool_msg("read", &heavy(200), false),
        ];
        let before = estimate_messages_tokens(&messages);
        let policy = PrunePolicy::default().with_minimum_reclaim(MinimumReclaim::tokens(10));
        let stats = prune_tool_messages(&mut messages, &policy, before / 2);
        assert_eq!(stats.pruned_blocks, 2, "{stats:?}");
        let after = estimate_messages_tokens(&messages);
        assert!(after < before, "{before} -> {after}");
        // The newest two tool results stay intact.
        for message in &messages[2..] {
            if let ContentBlock::ToolResult { content, .. } = &message.content[0] {
                assert!(content.lines().count() > 100);
            }
        }
    }

    #[test]
    fn slices_prune_respects_threshold() {
        let body = (0..200)
            .map(|i| format!("{i}#AB:{}", "y".repeat(80)))
            .collect::<Vec<_>>()
            .join("\n");
        let mut slices = vec![ContextSlice::FileLines {
            path: "old.rs".into(),
            start_line: 1,
            end_line: 200,
            hashlined_body: body.clone(),
            pinned: false,
        }];
        let baseline: usize = slices.iter().map(|s| estimate_tokens(&s.render())).sum();
        // Below start threshold: untouched.
        let untouched = prune_slices(&mut slices, &PrunePolicy::default(), baseline * 10);
        assert!(untouched.is_empty());
        assert!(matches!(
            &slices[0],
            ContextSlice::FileLines { hashlined_body, .. } if hashlined_body == &body
        ));
    }

    #[test]
    fn fuzz_prune_never_grows_content() {
        let policy = PrunePolicy::default();
        let mut seed = 0x1234_5678_u64;
        for _ in 0..200 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let lines = (seed % 300) as usize;
            let content = (0..lines)
                .map(|line| format!("l{line} {}", "z".repeat(((seed >> 8) % 120) as usize)))
                .collect::<Vec<_>>()
                .join("\n");
            let pruned = prune_tool_content(&content, &policy, false);
            assert!(pruned.len() <= content.len() || content.len() < policy.min_chars);
            if lines > policy.head_lines + policy.tail_lines + 1 && content.len() > 1000 {
                assert!(pruned.len() < content.len(), "seed {seed} lines {lines}");
            }
        }
    }
}
