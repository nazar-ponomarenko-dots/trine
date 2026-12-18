//! Shared step plumbing for the streaming modes.
//!
//! `hybrid` and `stateless` run the same provider stream, tool execution and
//! tool-result bookkeeping. Keeping one copy means a fix (such as the
//! completion gate) lands in every mode at once instead of drifting.

use futures_util::StreamExt;

use crate::core::events::{AgentEvent, EventSink};
use crate::core::transcript::JsonlTranscript;
use crate::core::types::{Message, ProviderError, ProviderErrorKind, StopReason, ToolCall, Usage};
use crate::modes::loop_basic::{prepare_arguments, summarize};
use crate::providers::{LlmProvider, ProviderRequest, StreamEvent};
use crate::tools::dispatcher::{ToolOutcome, ToolRegistry};

pub(crate) struct StepReply {
    pub message: Message,
    pub text: String,
    pub usage: Usage,
    pub stop_reason: StopReason,
}

/// Drive one provider stream to its terminal event, apply the completion gate
/// (so a truncated trailing tool call is dropped, never executed) and return
/// the assembled reply.
pub(crate) async fn stream_step(
    provider: &dyn LlmProvider,
    sink: &dyn EventSink,
    request: ProviderRequest,
) -> Result<StepReply, ProviderError> {
    let mut stream = provider.stream(request).await?;
    let mut usage = Usage::default();
    let mut text = String::new();
    let mut terminal: Option<(StopReason, Message)> = None;

    while let Some(event) = stream.next().await {
        match event {
            StreamEvent::TextDelta(delta) => {
                text.push_str(&delta);
                sink.emit(AgentEvent::TextDelta(delta));
            }
            StreamEvent::ThinkingDelta(delta) => sink.emit(AgentEvent::ThinkingDelta(delta)),
            StreamEvent::ToolCallDelta { .. } => {}
            StreamEvent::Usage(step_usage) => usage = step_usage,
            StreamEvent::Done {
                stop_reason,
                message,
            } => {
                terminal = Some((stop_reason, message));
                break;
            }
            StreamEvent::Error(error) => return Err(error),
        }
    }

    let Some((stop_reason, mut message)) = terminal else {
        return Err(ProviderError::new(
            ProviderErrorKind::TransportBroken,
            "provider stream ended without a terminal event",
        ));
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
    let final_text = if text.trim().is_empty() {
        message.text()
    } else {
        text
    };
    Ok(StepReply {
        message,
        text: final_text,
        usage,
        stop_reason,
    })
}

/// Prepare arguments, ask for approval when required, execute one tool call
/// and record its outcome.
pub(crate) async fn execute_tool(
    sink: &dyn EventSink,
    transcript: &mut JsonlTranscript,
    registry: &ToolRegistry,
    call: &ToolCall,
) -> ToolOutcome {
    let args = match prepare_arguments(call) {
        Ok(args) => args,
        Err(message) => {
            let outcome = ToolOutcome {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                content: serde_json::json!({ "error": message }).to_string(),
                is_error: true,
                file_diff: None,
            };
            finish_tool(sink, transcript, &outcome);
            return outcome;
        }
    };
    sink.emit(AgentEvent::ToolStarted {
        call_id: call.id.clone(),
        name: call.name.clone(),
        summary: summarize(&call.name, &args),
    });
    if registry.approvals_enabled() && matches!(call.name.as_str(), "bash" | "write" | "edit") {
        let allowed = crate::modes::request_tool_approval(sink, registry, &call.name, &args).await;
        if !allowed {
            let denied = ToolOutcome {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                content: serde_json::json!({ "error": "denied by user" }).to_string(),
                is_error: true,
                file_diff: None,
            };
            finish_tool(sink, transcript, &denied);
            return denied;
        }
    }
    let outcome = registry.call(&call.id, &call.name, &args).await;
    finish_tool(sink, transcript, &outcome);
    outcome
}

pub(crate) fn finish_tool(
    sink: &dyn EventSink,
    transcript: &mut JsonlTranscript,
    outcome: &ToolOutcome,
) {
    let _ = transcript.log("tool_result", &outcome.content, None);
    sink.emit(AgentEvent::ToolFinished {
        call_id: outcome.tool_call_id.clone(),
        name: outcome.name.clone(),
        is_error: outcome.is_error,
        preview: crate::modes::loop_basic::tool_preview(&outcome.name, &outcome.content),
        detail: crate::modes::loop_basic::tool_detail(&outcome.name, &outcome.content),
    });
    crate::tools::dispatcher::emit_outcome_extras(sink, outcome);
}
