use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_HARD_TIMEOUT: Duration = Duration::from_secs(180);
pub const SPILL_THRESHOLD_BYTES: usize = 12 * 1024;
pub const SPILL_FIRST_LINES: usize = 30;
pub const SPILL_LAST_LINES: usize = 80;
static SPILL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("command timed out after {duration:?}")]
    TimedOut { duration: Duration },
    #[error("failed to spawn bash: {source}")]
    Spawn { source: std::io::Error },
    #[error("failed to reap bash process: {source}")]
    Wait { source: std::io::Error },
    #[error("failed to write artifact {}: {source}", path.display())]
    Artifact {
        path: PathBuf,
        source: std::io::Error,
    },
}

#[derive(Debug, Clone)]
pub struct ExecOptions {
    pub idle_timeout: Duration,
    pub hard_timeout: Duration,
    pub artifact_dir: PathBuf,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            hard_timeout: DEFAULT_HARD_TIMEOUT,
            artifact_dir: PathBuf::from(".trine/artifacts"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub artifact_path: Option<String>,
}

impl ExecOutput {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "command": self.command,
            "exit_code": self.exit_code,
            "timed_out": self.timed_out,
            "duration_ms": self.duration_ms,
            "stdout": self.stdout,
            "stderr": self.stderr,
            "artifact_path": self.artifact_path,
        })
    }
}

/// Run a shell command through the shared C core (`colo-core`): isolated
/// process group, idle/hard timeouts, tree kill, output capture and spill.
pub async fn run(command: &str, opts: &ExecOptions) -> Result<ExecOutput, ExecError> {
    #[cfg(feature = "lts")]
    {
        let options = lts_core::exec::ExecOptions {
            idle_timeout: opts.idle_timeout,
            hard_timeout: opts.hard_timeout,
            artifact_dir: opts.artifact_dir.clone(),
        };
        let out = lts_core::exec::run(command, &options)
            .await
            .map_err(|error| ExecError::Spawn {
                source: std::io::Error::other(error.to_string()),
            })?;
        Ok(ExecOutput {
            command: out.command,
            exit_code: out.exit_code,
            timed_out: out.timed_out,
            duration_ms: out.duration_ms,
            stdout: out.stdout,
            stderr: out.stderr,
            artifact_path: out.artifact_path,
        })
    }
    #[cfg(not(feature = "lts"))]
    {
        let command = command.to_string();
        let options = colo_core_sys::RawExecOptions {
            idle_timeout_ms: opts.idle_timeout.as_millis().min(u32::MAX as u128) as u32,
            hard_timeout_ms: opts.hard_timeout.as_millis().min(u32::MAX as u128) as u32,
            artifact_dir: Some(opts.artifact_dir.to_string_lossy().into_owned()),
        };
        let raw = tokio::task::spawn_blocking(move || colo_core_sys::exec_run(&command, &options))
            .await
            .map_err(|error| ExecError::Spawn {
                source: std::io::Error::other(error),
            })?
            .map_err(|source| ExecError::Spawn { source })?;
        Ok(ExecOutput {
            command: raw.command,
            exit_code: raw.exit_code,
            timed_out: raw.timed_out,
            duration_ms: raw.duration_ms,
            stdout: raw.stdout,
            stderr: raw.stderr,
            artifact_path: raw.artifact_path,
        })
    }
}

/// Remove ANSI CSI escapes (implemented in the C core).
pub fn strip_ansi(text: &str) -> String {
    #[cfg(feature = "lts")]
    {
        lts_core::exec::strip_ansi(text)
    }
    #[cfg(not(feature = "lts"))]
    {
        colo_core_sys::strip_ansi(text)
    }
}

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
            idle_timeout: Duration::from_secs(60),
            hard_timeout: Duration::from_secs(60),
            artifact_dir: dir.to_path_buf(),
        }
    }

    #[tokio::test]
    async fn exec_captures_stdout_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let out = run("echo hello; echo err >&2", &opts(dir.path()))
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
        assert!(out.stdout.contains("hello"));
        assert!(out.stderr.contains("err"));
        assert_eq!(out.artifact_path, None);
    }

    #[tokio::test]
    async fn exec_long_output_spills_to_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let out = run("seq 1 300", &opts(dir.path())).await.unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
        let artifact = out.artifact_path.expect("spill artifact path");
        let artifact_path = std::path::PathBuf::from(&artifact);
        assert!(artifact_path.exists());
        let full = std::fs::read_to_string(&artifact_path).unwrap();
        assert_eq!(full.lines().count(), 300);

        let out_lines: Vec<&str> = out.stdout.lines().collect();
        assert!(out_lines.len() <= 30);
        assert_eq!(out_lines.first().copied(), Some("1"));
        assert_eq!(out_lines.last().copied(), Some("30"));
        assert!(!out_lines.contains(&"31"));
        assert!(!out_lines.contains(&"150"));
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

    #[tokio::test]
    async fn hard_timeout_kills_process_tree() {
        let dir = tempfile::tempdir().unwrap();
        let out = ExecOptions {
            idle_timeout: Duration::from_millis(200),
            hard_timeout: Duration::from_millis(300),
            artifact_dir: dir.path().to_path_buf(),
        };
        let started = std::time::Instant::now();
        let result = run("sleep 30 & sleep 30", &out).await.unwrap();
        assert!(result.timed_out, "a stuck command must time out");
        assert!(started.elapsed() < Duration::from_secs(10));
        // The process group is gone: no sleep survives.
        let survivors = std::process::Command::new("pgrep")
            .args(["-f", "sleep 30"])
            .output()
            .map(|output| output.stdout.iter().filter(|b| **b == b'\n').count())
            .unwrap_or(0);
        assert_eq!(survivors, 0, "the whole process group must be killed");
    }

    #[tokio::test]
    async fn nonzero_exit_is_reported_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let out = run("exit 7", &opts(dir.path())).await.unwrap();
        assert_eq!(out.exit_code, Some(7));
        assert!(!out.timed_out);
    }

    #[test]
    fn strip_ansi_removes_csi_sequences() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m plain"), "red plain");
        assert_eq!(strip_ansi("no escapes"), "no escapes");
        assert_eq!(strip_ansi("\x1b[1;38;5;208mwarn\x1b[0m"), "warn");
        // A lone ESC is not a CSI sequence and is left alone.
        assert_eq!(strip_ansi("bad \x1b unterminated"), "bad \x1b unterminated");
    }
}
