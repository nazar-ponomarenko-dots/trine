use crate::core::events::EventSink;

pub mod hybrid;
pub mod instructions;
pub mod loop_basic;
pub mod outcome;
pub mod stateless;

pub use hybrid::{HybridConfig, run_hybrid_loop};
pub use outcome::RunOutcome;

pub async fn request_tool_approval(
    sink: &dyn EventSink,
    tool: &str,
    args: &serde_json::Value,
) -> bool {
    let id = format!(
        "appr-{}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
        std::process::id()
    );
    let detail = match tool {
        "bash" => args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .chars()
            .take(60)
            .collect::<String>(),
        "write" | "edit" => args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    let command = if detail.is_empty() {
        tool.to_string()
    } else {
        format!("{tool} {detail}")
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    sink.emit(crate::core::events::AgentEvent::ApprovalRequired {
        id,
        command,
        reply: tx,
    });
    rx.await.unwrap_or(false)
}
