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
    registry: &crate::tools::dispatcher::ToolRegistry,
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
    let workspace_root = registry.workspace_root().clone();
    // `command` is the one-line summary; `detail` is the preview body shown
    // in the dialog (unified diff for write, op list for edit).
    let (summary, detail) = match tool {
        "bash" => (
            format!(
                "bash {}",
                args.get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(60)
                    .collect::<String>()
            ),
            None,
        ),
        "write" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (
                format!("write {path}"),
                Some(write_preview(&workspace_root, path, args)),
            )
        }
        "edit" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            (
                format!("edit {path}"),
                Some(edit_preview(args)),
            )
        }
        _ => (tool.to_string(), None),
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    sink.emit(crate::core::events::AgentEvent::ApprovalRequired {
        id,
        command: summary,
        detail: detail.filter(|preview| !preview.is_empty()),
        reply: tx,
    });
    rx.await.unwrap_or(false)
}

/// Unified diff of the file a `write` call is about to (re)write.
fn write_preview(workspace_root: &std::path::Path, path: &str, args: &serde_json::Value) -> String {
    let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let pre = std::fs::read_to_string(workspace_root.join(path)).unwrap_or_default();
    crate::tools::diff::unified(&pre, content, path).patch
}

/// Human-readable list of the hashline ops an `edit` call wants to apply.
fn edit_preview(args: &serde_json::Value) -> String {
    let mut lines = Vec::new();
    if let Some(ops) = args.get("ops").and_then(|v| v.as_array()) {
        for op in ops.iter().take(8) {
            let kind = op.get("op").and_then(|v| v.as_str()).unwrap_or("?");
            let start = op.get("start").and_then(|v| v.as_str()).unwrap_or("?");
            let end = op.get("end").and_then(|v| v.as_str()).unwrap_or(start);
            let content_lines = op
                .get("content")
                .and_then(|v| v.as_str())
                .map(|c| c.lines().count())
                .unwrap_or(0);
            lines.push(format!("  {kind} {start}..{end} → {content_lines} line(s)"));
        }
        if ops.len() > 8 {
            lines.push(format!("  … +{} more op(s)", ops.len() - 8));
        }
    }
    lines.join("\n")
}
