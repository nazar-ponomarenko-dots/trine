use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde_json::Value;

use crate::core::events::{AgentEvent, EventSink};
use crate::core::transcript::JsonlTranscript;
use crate::core::types::{ContentBlock, Message, ProviderError, Role, StopReason, ToolCall, Usage};
use crate::providers::{LlmProvider, ProviderRequest, StreamEvent};
use crate::tools::dispatcher::{ToolOutcome, ToolRegistry};

pub const DEFAULT_MAX_STEPS: usize = crate::modes::UNLIMITED_STEPS;
const PREVIEW_CHARS: usize = 200;

#[derive(Debug, Clone)]
pub struct BasicLoopConfig {
    pub model: String,
    pub workspace_root: PathBuf,
    pub max_steps: usize,
    pub system_prompt: Option<String>,
    pub temperature: Option<f32>,
    pub num_ctx: Option<u32>,
}

impl BasicLoopConfig {
    pub fn new(model: impl Into<String>, workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            model: model.into(),
            workspace_root: workspace_root.into(),
            max_steps: DEFAULT_MAX_STEPS,
            system_prompt: None,
            temperature: None,
            num_ctx: None,
        }
    }

    pub fn with_max_steps(mut self, max_steps: usize) -> Self {
        self.max_steps = max_steps.max(1);
        self
    }
}

pub fn default_system_prompt(workspace_root: &Path) -> String {
    default_system_prompt_with(workspace_root, false)
}

pub fn default_system_prompt_with(workspace_root: &Path, hashline_legacy: bool) -> String {
    let (edit_tool, first_rule) = if hashline_legacy {
        (
            "- edit: apply hashline edits to a file you already read. Copy start/end/target anchors exactly \
             from read output; hashes change after every edit, so re-read before editing again. \
             Ops: replace, insert_after, insert_before, delete.\n\
             ",
            "1. Never guess file contents, paths, line numbers or hash anchors. Call read first.",
        )
    } else {
        (
            "- edit: apply line edits to a file you already read. Address lines by their number \
             from read (`\"12\"`); an anchor (`\"12#NY\"`) also works but the hash is optional. \
             Ops: replace, insert_after, insert_before, delete; every op uses `start` \
             (`target`/`line` are accepted aliases). A replace inherits the original \
             indentation when your content is flush-left (no leading spaces).\n\
             ",
            "1. Never guess file contents or line numbers. Call read first; line numbers after an \
             edit shift, and the edit result shows the fresh ones.",
        )
    };
    let mut prompt = format!(
        "You are trine, a precise coding agent. Workspace root: {}.\n\n\
         Tools:\n\
         - read: read a file; returns lines as LINE#HASH:content. Use start_line/limit for long files.\n\
         {edit_tool}\
         - write: create a new file (an existing non-empty file needs overwrite: true).\n\
         - glob: find files by glob pattern, e.g. **/*.rs.\n\
         - grep: regex search; returns path:line:text.\n\
         - bash: run a shell command in the workspace.\n\n\
         Rules:\n\
         {first_rule}\n\
         2. Make the smallest change that solves the task; do not refactor unrelated code.\n\
         3. Verify with bash (build/test/lint) when the project has a check for it.\n\
         4. Paths are relative to the workspace root. Stay inside the workspace.\n\
         5. One tool call at a time; wait for its result before deciding the next step.\n\
         6. When the task is done, reply briefly with what changed and do not call more tools.\n\
         7. If the user message is a greeting, chat, or general question that does not ask to \
         inspect or change repository files, answer briefly in plain text without calling any \
         tools or creating plans.",
        workspace_root.display()
    );
    prompt.push_str(&crate::modes::instructions::env_block(workspace_root));
    prompt.push_str(&crate::skills::SkillCatalog::discover(workspace_root).catalog_block());
    if let Some(instructions) =
        crate::modes::instructions::load_project_instructions(workspace_root)
    {
        prompt.push_str(&instructions);
    }
    prompt
}

pub async fn run_basic_loop(
    provider: &dyn LlmProvider,
    registry: &ToolRegistry,
    sink: &dyn EventSink,
    transcript: &mut JsonlTranscript,
    config: &BasicLoopConfig,
    prompt: &str,
) -> Result<crate::modes::outcome::RunOutcome, ProviderError> {
    let session_id = format!("sess-{}-{}", now_millis(), std::process::id());
    sink.emit(AgentEvent::SessionStarted {
        session_id: session_id.clone(),
        mode: "basic".to_string(),
        model: config.model.clone(),
    });
    let history = crate::core::transcript::replay_history(
        transcript.path(),
        crate::core::transcript::REPLAY_BUDGET_CHARS,
    );
    let _ = transcript.log("user", prompt, None);

    sink.emit(AgentEvent::LedgerUpdated(Box::new(
        crate::core::ledger::StateLedger::new(session_id.clone(), prompt),
    )));

    let system_prompt = config
        .system_prompt
        .clone()
        .unwrap_or_else(|| default_system_prompt(&config.workspace_root));
    let tools = registry.definitions();
    let mut messages = history;
    messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: prompt.to_string(),
        }],
        tool_calls: None,
    });
    let mut total = Usage::default();
    let mut cancelled = false;
    let mut continuations = 0usize;
    let mut repeat_guard = crate::core::loop_guard::ToolRepeatGuard::new();

    for _step in 0..config.max_steps {
        crate::core::reliability::sanitize_tool_messages(&mut messages);
        let request = ProviderRequest {
            model: config.model.clone(),
            system_prompt: system_prompt.clone(),
            messages: messages.clone(),
            tools: tools.clone(),
            temperature: config.temperature,
            max_tokens: None,
            num_ctx: config.num_ctx,
            allow_failover_replay: true,
            prompt_cache: true,
            native_compaction: false,
            prompt_cache_key: Some(crate::core::prompt_cache::prompt_cache_key(&session_id)),
        };
        let mut stream = match provider.stream(request).await {
            Ok(stream) => stream,
            Err(error) => {
                sink.emit(AgentEvent::StepError {
                    message: error.to_string(),
                });
                sink.emit(AgentEvent::TurnFinished);
                return Err(error);
            }
        };

        let mut step_usage = Usage::default();
        let mut terminal: Option<(StopReason, Message)> = None;
        loop {
            let next = tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    cancelled = true;
                    None
                }
                item = stream.next() => item,
            };
            let Some(event) = next else {
                break;
            };
            match event {
                StreamEvent::TextDelta(text) => sink.emit(AgentEvent::TextDelta(text)),
                StreamEvent::ThinkingDelta(text) => sink.emit(AgentEvent::ThinkingDelta(text)),
                StreamEvent::ToolCallDelta { .. } => {}
                StreamEvent::Usage(usage) => step_usage = usage,
                StreamEvent::Done {
                    stop_reason,
                    message,
                } => {
                    terminal = Some((stop_reason, message));
                    break;
                }
                StreamEvent::Error(error) => {
                    sink.emit(AgentEvent::StepError {
                        message: error.to_string(),
                    });
                    let _ = transcript.log("error", &error.to_string(), None);
                    sink.emit(AgentEvent::TurnFinished);
                    return Err(error);
                }
            }
        }

        if cancelled {
            break;
        }
        let Some((stop_reason, mut message)) = terminal else {
            sink.emit(AgentEvent::StepError {
                message: "provider stream ended without a terminal event".to_string(),
            });
            break;
        };
        let gate = crate::core::reliability::completion_gate(&mut message, stop_reason);
        let stop_reason = gate.stop_reason;
        if !gate.dropped.is_empty() {
            sink.emit(AgentEvent::StepError {
                message: format!(
                    "output limit reached; dropped incomplete trailing tool call(s): {}",
                    gate.dropped.join(", ")
                ),
            });
        }

        accumulate(&mut total, &step_usage);
        let text = message_text(&message);
        let usage = if step_usage == Usage::default() {
            None
        } else {
            Some(step_usage.clone())
        };
        let _ = transcript.log("assistant", &text, usage);
        sink.emit(AgentEvent::StepCompleted);
        // Per-step deltas: the TUI and bench add these up themselves.
        // Emitting the cumulative total here made their counters grow
        // quadratically across steps.
        sink.emit(AgentEvent::UsageUpdated {
            uncached_in: step_usage.uncached_input_tokens(),
            cached_in: step_usage.cached_input_tokens,
            cache_write_in: step_usage.cache_write_tokens,
            output: step_usage.output_tokens,
        });
        messages.push(message.clone());
        if stop_reason == StopReason::ToolCalls {
            let mut ledger = crate::core::ledger::StateLedger::new(session_id.clone(), prompt);
            ledger.set_phase(format!("step_{}", messages.len()));
            ledger.record_confirmed_fact(format!("{} messages in context", messages.len()));
            sink.emit(AgentEvent::LedgerUpdated(Box::new(ledger)));
        }

        match stop_reason {
            StopReason::ToolCalls => {
                let calls = collect_calls(&message);
                if calls.is_empty() {
                    break;
                }
                let mut repeat_notes: Vec<String> = Vec::new();
                let mut repeat_abort: Option<String> = None;
                for call in calls {
                    if repeat_abort.is_some() {
                        let outcome = ToolOutcome {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: json_error(
                                "tool call skipped: turn aborted after repeated identical calls",
                            ),
                            is_error: true,
                            file_diff: None,
                        };
                        record_tool_outcome(sink, transcript, &mut messages, outcome);
                        continue;
                    }
                    match repeat_guard.observe(&call) {
                        crate::core::loop_guard::RepeatAction::Stop { name, count } => {
                            let reason = crate::core::loop_guard::repeat_stop_reason(&name, count);
                            sink.emit(AgentEvent::StepError {
                                message: format!("{reason}; stopping the turn"),
                            });
                            repeat_abort = Some(reason);
                            let outcome = ToolOutcome {
                                tool_call_id: call.id.clone(),
                                name: call.name.clone(),
                                content: json_error(
                                    "blocked: identical arguments were repeated too many times",
                                ),
                                is_error: true,
                                file_diff: None,
                            };
                            record_tool_outcome(sink, transcript, &mut messages, outcome);
                            continue;
                        }
                        crate::core::loop_guard::RepeatAction::Note { name, count } => {
                            repeat_notes.push(crate::core::loop_guard::repeat_note(&name, count));
                        }
                        crate::core::loop_guard::RepeatAction::None => {}
                    }
                    let args = match prepare_arguments(&call) {
                        Ok(args) => args,
                        Err(message) => {
                            let outcome = ToolOutcome {
                                tool_call_id: call.id.clone(),
                                name: call.name.clone(),
                                content: json_error(&message),
                                is_error: true,
                                file_diff: None,
                            };
                            record_tool_outcome(sink, transcript, &mut messages, outcome);
                            continue;
                        }
                    };
                    let summary = summarize(&call.name, &args);
                    sink.emit(AgentEvent::ToolStarted {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        summary,
                    });
                    if registry.approvals_enabled()
                        && matches!(call.name.as_str(), "bash" | "write" | "edit")
                    {
                        let allowed =
                            crate::modes::request_tool_approval(sink, registry, &call.name, &args)
                                .await;
                        if !allowed {
                            record_tool_outcome(
                                sink,
                                transcript,
                                &mut messages,
                                ToolOutcome {
                                    tool_call_id: call.id.clone(),
                                    name: call.name.clone(),
                                    content: serde_json::json!({ "error": "denied by user" })
                                        .to_string(),
                                    is_error: true,
                                    file_diff: None,
                                },
                            );
                            continue;
                        }
                    }
                    let outcome = tokio::select! {
                        _ = tokio::signal::ctrl_c() => {
                            cancelled = true;
                            break;
                        }
                        outcome = registry.call(&call.id, &call.name, &args) => outcome,
                    };
                    record_tool_outcome(sink, transcript, &mut messages, outcome);
                }
                if let Some(reason) = repeat_abort {
                    sink.emit(AgentEvent::TurnFinished);
                    return Ok(crate::modes::outcome::RunOutcome::Aborted { reason });
                }
                if !repeat_notes.is_empty() {
                    messages.push(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text {
                            text: repeat_notes.join("\n"),
                        }],
                        tool_calls: None,
                    });
                }
                if cancelled {
                    break;
                }
                continuations = 0;
            }
            StopReason::MaxTokens => {
                if continuations < crate::modes::MAX_CONTINUATIONS {
                    continuations += 1;
                    messages.push(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text {
                            text: crate::modes::continuation_hint(
                                stop_reason,
                                &text,
                                continuations,
                            ),
                        }],
                        tool_calls: None,
                    });
                    sink.emit(AgentEvent::StepError {
                        message: format!(
                            "model reply was truncated; asking it to continue \
                             ({continuations}/{})",
                            crate::modes::MAX_CONTINUATIONS
                        ),
                    });
                    continue;
                }
                sink.emit(AgentEvent::StepError {
                    message: "model kept hitting the output limit; abandoning the turn".to_string(),
                });
                sink.emit(AgentEvent::TurnFinished);
                return Ok(crate::modes::outcome::RunOutcome::Aborted {
                    reason: "the model reply stayed truncated after continuation attempts"
                        .to_string(),
                });
            }
            StopReason::EndTurn => {
                if crate::core::loop_guard::is_repetition_dominated(&text) {
                    sink.emit(AgentEvent::StepError {
                        message: "assistant reply degenerated into repetition; abandoning the turn"
                            .to_string(),
                    });
                    sink.emit(AgentEvent::TurnFinished);
                    return Ok(crate::modes::outcome::RunOutcome::Aborted {
                        reason: "assistant reply was repetition-dominated".to_string(),
                    });
                }
                if text.trim().is_empty() && continuations < crate::modes::MAX_CONTINUATIONS {
                    continuations += 1;
                    messages.push(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text {
                            text: crate::modes::continuation_hint(
                                stop_reason,
                                &text,
                                continuations,
                            ),
                        }],
                        tool_calls: None,
                    });
                    sink.emit(AgentEvent::StepError {
                        message: "model returned an empty reply; asking it to continue".to_string(),
                    });
                    continue;
                }
                break;
            }
            StopReason::Cancelled => break,
        }
    }

    sink.emit(AgentEvent::TurnFinished);
    if cancelled {
        Ok(crate::modes::outcome::RunOutcome::Aborted {
            reason: "cancelled by user".to_string(),
        })
    } else {
        Ok(crate::modes::outcome::RunOutcome::Completed)
    }
}

fn record_tool_outcome(
    sink: &dyn EventSink,
    transcript: &mut JsonlTranscript,
    messages: &mut Vec<Message>,
    outcome: ToolOutcome,
) {
    let _ = transcript.log("tool_result", &outcome.content, None);
    sink.emit(AgentEvent::ToolFinished {
        call_id: outcome.tool_call_id.clone(),
        name: outcome.name.clone(),
        is_error: outcome.is_error,
        preview: tool_preview(&outcome.name, &outcome.content),
        detail: tool_detail(&outcome.name, &outcome.content),
    });
    crate::tools::dispatcher::emit_outcome_extras(sink, &outcome);
    messages.push(Message {
        role: Role::Tool,
        content: vec![outcome.to_block()],
        tool_calls: None,
    });
}

pub(crate) fn prepare_arguments(call: &ToolCall) -> Result<Value, String> {
    crate::core::reliability::repair_tool_arguments(call)
}

fn collect_calls(message: &Message) -> Vec<ToolCall> {
    if let Some(calls) = &message.tool_calls {
        return calls.clone();
    }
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
        .join("\n")
}

pub(crate) fn summarize(name: &str, args: &Value) -> String {
    if name == "read" {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .map(preview)
            .unwrap_or_default();
        let start = args.get("start_line").and_then(Value::as_u64);
        let limit = args.get("limit").and_then(Value::as_u64);
        return match (start, limit) {
            (None, None) => path,
            _ => format!(
                "{path} [start={} limit={}]",
                start.map_or_else(|| "1".to_string(), |v| v.to_string()),
                limit.map_or_else(|| "all".to_string(), |v| v.to_string())
            ),
        };
    }
    let field = match name {
        "write" | "edit" => Some("path"),
        "bash" => Some("command"),
        "glob" => Some("pattern"),
        "grep" => Some("pattern"),
        _ => None,
    };
    field
        .and_then(|key| args.get(key).and_then(Value::as_str))
        .map(preview)
        .unwrap_or_default()
}

const DETAIL_CHARS: usize = 16_000;

/// Full output attached to `ToolFinished` for the TUI's expandable blocks.
/// For bash only stdout/stderr are shown, not the JSON envelope.
pub(crate) fn tool_detail(name: &str, content: &str) -> String {
    let text = if name == "bash" {
        match serde_json::from_str::<Value>(content) {
            Ok(value) => {
                let stdout = value.get("stdout").and_then(Value::as_str).unwrap_or("");
                let stderr = value.get("stderr").and_then(Value::as_str).unwrap_or("");
                if stderr.trim().is_empty() {
                    stdout.to_string()
                } else {
                    format!("{stdout}\n[stderr]\n{stderr}")
                }
            }
            Err(_) => content.to_string(),
        }
    } else {
        content.to_string()
    };
    let text = if text.trim().is_empty() {
        content
    } else {
        text.trim_end()
    };
    text.chars().take(DETAIL_CHARS).collect()
}

pub(crate) fn preview(text: &str) -> String {
    let one_line = text.replace(['\n', '\r'], " ");
    let trimmed = one_line.trim();
    if trimmed.chars().count() <= PREVIEW_CHARS {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(PREVIEW_CHARS).collect();
    format!("{head}…")
}

pub(crate) fn tool_preview(name: &str, content: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(content).ok();
    if let Some(error) = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_str)
    {
        return preview(&format!("error: {error}"));
    }
    match name {
        "read" => {
            let header = content.lines().next().unwrap_or("").trim();
            match header
                .strip_prefix("--- ")
                .and_then(|rest| rest.strip_suffix(" ---"))
            {
                Some(rest) => format!("read {rest}"),
                None => "read".to_string(),
            }
        }
        "write" => preview(content),
        "edit" => {
            let path = parsed
                .as_ref()
                .and_then(|value| value.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let applied = parsed
                .as_ref()
                .and_then(|value| value.get("applied_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("edit {path} · {applied} op(s)")
        }
        "glob" => {
            let count = parsed
                .as_ref()
                .and_then(|value| value.get("count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("glob · {count} files")
        }
        "grep" => {
            let count = parsed
                .as_ref()
                .and_then(|value| value.get("count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("grep · {count} matches")
        }
        "todo" => {
            let summary = parsed
                .as_ref()
                .and_then(|value| value.get("summary"))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("todo · {summary}")
        }
        "bash" => {
            let Some(value) = parsed else {
                return preview(content);
            };
            let exit_code = value.get("exit_code").and_then(Value::as_i64).unwrap_or(-1);
            let ms = value
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let timed_out = value
                .get("timed_out")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut out = if timed_out {
                format!("bash · timeout ({ms}ms)")
            } else {
                format!("bash · exit {exit_code} · {ms}ms")
            };
            if exit_code != 0 {
                let stdout = value.get("stdout").and_then(Value::as_str).unwrap_or("");
                let stderr = value.get("stderr").and_then(Value::as_str).unwrap_or("");
                let tail = if stderr.trim().is_empty() {
                    stdout
                } else {
                    stderr
                };
                out.push_str(" — ");
                out.push_str(&preview(tail));
            }
            out
        }
        "ask_oracle" => {
            let answer = parsed
                .as_ref()
                .and_then(|value| value.get("answer"))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("oracle · {}", preview(answer))
        }
        _ => preview(content),
    }
}

fn json_error(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

fn accumulate(total: &mut Usage, step: &Usage) {
    total.input_tokens += step.input_tokens;
    total.cached_input_tokens += step.cached_input_tokens;
    total.cache_write_tokens += step.cache_write_tokens;
    total.output_tokens += step.output_tokens;
    total.thinking_tokens += step.thinking_tokens;
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn read_summary_includes_the_requested_range() {
        let first = summarize(
            "read",
            &json!({"path": "src/lib.rs", "start_line": 1, "limit": 100}),
        );
        let second = summarize(
            "read",
            &json!({"path": "src/lib.rs", "start_line": 200, "limit": 100}),
        );
        assert_ne!(first, second, "different ranges must not look identical");
        assert!(first.contains("start=1") && second.contains("start=200"));
        assert_eq!(
            summarize("read", &json!({"path": "src/lib.rs"})),
            "src/lib.rs"
        );
    }

    #[test]
    fn tool_preview_is_human_readable() {
        let read_body = "--- src/a.rs (lines 1-3 of 3) ---\n1#AB:fn main() {}\n";
        assert_eq!(
            tool_preview("read", read_body),
            "read src/a.rs (lines 1-3 of 3)"
        );

        let outline_body = "--- src/big.rs (outline, 400 total lines) ---\nL1-300 fn f() {}\n";
        assert_eq!(
            tool_preview("read", outline_body),
            "read src/big.rs (outline, 400 total lines)"
        );

        assert_eq!(
            tool_preview("write", "Wrote src/x.rs (123 bytes)."),
            "Wrote src/x.rs (123 bytes)."
        );
        assert_eq!(
            tool_preview(
                "edit",
                &json!({"path": "a.rs", "applied_count": 2}).to_string()
            ),
            "edit a.rs · 2 op(s)"
        );
        assert_eq!(
            tool_preview("glob", &json!({"count": 12, "files": ["a"]}).to_string()),
            "glob · 12 files"
        );
        assert_eq!(
            tool_preview("grep", &json!({"count": 4, "hits": ["a:1:x"]}).to_string()),
            "grep · 4 matches"
        );
        assert_eq!(
            tool_preview(
                "todo",
                &json!({"summary": "2 todos: 1 completed, 1 in progress"}).to_string()
            ),
            "todo · 2 todos: 1 completed, 1 in progress"
        );
        assert_eq!(
            tool_preview(
                "bash",
                &json!({"command": "ls", "exit_code": 0, "duration_ms": 9, "stdout": "x\n"})
                    .to_string()
            ),
            "bash · exit 0 · 9ms"
        );
        let failed = tool_preview(
            "bash",
            &json!({
                "command": "ls", "exit_code": 2, "duration_ms": 213,
                "stdout": "", "stderr": "ls: no access\n"
            })
            .to_string(),
        );
        assert!(failed.starts_with("bash · exit 2 · 213ms — "), "{failed}");
        assert!(failed.contains("ls: no access"), "{failed}");
        assert_eq!(
            tool_preview(
                "bash",
                &json!({"timed_out": true, "duration_ms": 60000, "exit_code": 0}).to_string()
            ),
            "bash · timeout (60000ms)"
        );
        assert_eq!(
            tool_preview(
                "read",
                &json!({"error": "path escapes workspace root"}).to_string()
            ),
            "error: path escapes workspace root"
        );
    }
}
