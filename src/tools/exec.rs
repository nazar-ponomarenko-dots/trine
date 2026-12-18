//! Shell-side exec facade: the core engine plus tool-result spilling.
//!
//! Process-group isolation, idle/hard timeouts, tree kill and output capture
//! live in `core/src/exec.rs`; this module re-exports them and adds the
//! artifact spill shared by every bulky tool result.

pub use trine_core::exec::{
    DEFAULT_HARD_TIMEOUT, DEFAULT_IDLE_TIMEOUT, ExecError, ExecOptions, ExecOutput,
    SPILL_FIRST_LINES, SPILL_LAST_LINES, SPILL_THRESHOLD_BYTES, run, strip_ansi,
};

static SPILL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Spill any bulky tool result to the artifact directory and return a
/// bounded replacement that keeps a head/tail skeleton and a pointer to the
/// full log. Small results pass through untouched. JSON envelopes stay
/// valid JSON and gain an `artifact_path` field.
pub fn spill_tool_result(content: String, opts: &ExecOptions, tool: &str) -> String {
    let line_count = content.lines().count();
    if content.len() <= SPILL_THRESHOLD_BYTES && line_count <= 150 {
        return content;
    }
    let seq = SPILL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let safe_tool: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let artifact_path = opts
        .artifact_dir
        .join(format!("tool_{safe_tool}_{}_{seq}.log", std::process::id()));
    if std::fs::create_dir_all(&opts.artifact_dir).is_err()
        || std::fs::write(&artifact_path, content.as_bytes()).is_err()
    {
        return content;
    }
    let pointer = artifact_path.to_string_lossy().to_string();
    if let Ok(serde_json::Value::Object(mut object)) =
        serde_json::from_str::<serde_json::Value>(&content)
    {
        object.insert(
            "artifact_path".to_string(),
            serde_json::Value::String(pointer.clone()),
        );
        let with_pointer = serde_json::Value::Object(object).to_string();
        let pruned = crate::core::prune::prune_tool_content(
            &with_pointer,
            &crate::core::prune::PrunePolicy::default(),
            false,
        );
        if pruned.len() < content.len() {
            return pruned;
        }
    }
    let lines: Vec<&str> = content.lines().collect();
    let head: Vec<&str> = lines.iter().take(SPILL_FIRST_LINES).copied().collect();
    let tail: Vec<&str> = lines
        .iter()
        .rev()
        .take(SPILL_LAST_LINES)
        .rev()
        .copied()
        .collect();
    let dropped = lines.len().saturating_sub(head.len() + tail.len());
    format!(
        "{}\n… [{dropped} lines spilled; full output: {pointer}]\n{}",
        head.join("\n"),
        tail.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(dir: &std::path::Path) -> ExecOptions {
        ExecOptions {
            idle_timeout: std::time::Duration::from_secs(60),
            hard_timeout: std::time::Duration::from_secs(60),
            artifact_dir: dir.to_path_buf(),
        }
    }

    #[test]
    fn spill_tool_result_keeps_json_valid_and_points_at_the_full_log() {
        let dir = tempfile::tempdir().unwrap();
        let content = serde_json::json!({
            "count": 500,
            "hits": (0..500).map(|i| format!("src/file{i}.rs:{i}:hit {i}")).collect::<Vec<_>>(),
        })
        .to_string();
        let spilled = spill_tool_result(content.clone(), &opts(dir.path()), "grep");
        assert!(spilled.len() < content.len());
        let parsed: serde_json::Value = serde_json::from_str(&spilled).unwrap();
        let pointer = parsed["artifact_path"].as_str().expect("artifact pointer");
        assert!(std::path::Path::new(pointer).exists());
        assert_eq!(parsed["count"], 500);
        let small = spill_tool_result("{\"ok\":true}".to_string(), &opts(dir.path()), "read");
        assert_eq!(small, "{\"ok\":true}");
    }
}
