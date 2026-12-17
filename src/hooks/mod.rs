//! Lifecycle hooks: user-configured shell commands that may observe or
//! intercept tool calls and compaction.
//!
//! A hook receives a JSON payload on stdin and may answer with a JSON object
//! on stdout: `{"decision":"allow|deny|ask","reason":"…","args":{…},
//! "context":"…"}`. A non-zero exit with code 2 denies with the printed text
//! as the reason. Every hook is bounded by a timeout and identical
//! invocations inside one step are deduplicated, so a hook can never wedge
//! the loop.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncWriteExt;

pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const MAX_CONTEXT_CHARS: usize = 4_000;
const DEDUPE_CAP: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    PreCompact,
    UserPromptSubmit,
    Stop,
}

impl HookEvent {
    pub const ALL: [HookEvent; 5] = [
        HookEvent::PreToolUse,
        HookEvent::PostToolUse,
        HookEvent::PreCompact,
        HookEvent::UserPromptSubmit,
        HookEvent::Stop,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::PreToolUse => "PreToolUse",
            HookEvent::PostToolUse => "PostToolUse",
            HookEvent::PreCompact => "PreCompact",
            HookEvent::UserPromptSubmit => "UserPromptSubmit",
            HookEvent::Stop => "Stop",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let normalized: String = raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        Self::ALL.into_iter().find(|event| {
            let candidate: String = event
                .as_str()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect();
            candidate == normalized
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookSpec {
    pub event: HookEvent,
    /// Tool matcher: empty/None = every tool, `/regex/`, or comma-separated
    /// globs such as `bash,edit*`.
    pub matcher: Option<String>,
    pub command: String,
    pub timeout: Duration,
}

impl HookSpec {
    pub fn new(event: &str, matcher: Option<String>, command: impl Into<String>) -> Option<Self> {
        Some(Self {
            event: HookEvent::parse(event)?,
            matcher,
            command: command.into(),
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        })
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        if timeout_ms > 0 {
            self.timeout = Duration::from_millis(timeout_ms);
        }
        self
    }

    pub fn matches_tool(&self, tool: &str) -> bool {
        let Some(matcher) = self.matcher.as_deref().map(str::trim) else {
            return true;
        };
        if matcher.is_empty() || matcher == "*" {
            return true;
        }
        if let Some(regex) = matcher
            .strip_prefix('/')
            .and_then(|rest| rest.strip_suffix('/'))
            && let Ok(regex) = regex::Regex::new(regex)
        {
            return regex.is_match(tool);
        }
        matcher
            .split(',')
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
            .any(|pattern| glob_match(pattern, tool))
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    crate::core::pattern::glob_match(pattern, text)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Allow,
    Deny(String),
    Ask(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookReport {
    pub decision: Option<HookDecision>,
    pub args_override: Option<Value>,
    pub context: Vec<String>,
    pub notes: Vec<String>,
}

impl HookReport {
    pub fn denied(&self) -> bool {
        matches!(self.decision, Some(HookDecision::Deny(_)))
    }

    pub fn deny_reason(&self) -> Option<&str> {
        match &self.decision {
            Some(HookDecision::Deny(reason)) => Some(reason),
            _ => None,
        }
    }

    pub fn ask_reason(&self) -> Option<&str> {
        match &self.decision {
            Some(HookDecision::Ask(reason)) => Some(reason),
            _ => None,
        }
    }

    pub fn merged(mut self, other: HookReport) -> HookReport {
        if self.decision.is_none() {
            self.decision = other.decision;
        }
        if other.args_override.is_some() {
            self.args_override = other.args_override;
        }
        self.context.extend(other.context);
        self.notes.extend(other.notes);
        self
    }
}

#[derive(Debug, Default)]
pub struct HookRegistry {
    specs: Vec<HookSpec>,
    seen: Mutex<HashSet<u64>>,
}

impl HookRegistry {
    pub fn new(specs: Vec<HookSpec>) -> Self {
        Self {
            specs,
            seen: Mutex::new(HashSet::new()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    pub fn specs(&self) -> &[HookSpec] {
        &self.specs
    }

    /// Forget dedupe keys at a turn boundary.
    pub fn reset_turn(&self) {
        if let Ok(mut seen) = self.seen.lock() {
            seen.clear();
        }
    }

    fn deduplicated(&self, key: u64) -> bool {
        let Ok(mut seen) = self.seen.lock() else {
            return false;
        };
        if seen.len() > DEDUPE_CAP {
            seen.clear();
        }
        !seen.insert(key)
    }

    /// Run every matching hook for the event. Sequential on purpose: a
    /// deny from an earlier hook stops the chain and the order is the
    /// configuration order.
    pub async fn run(&self, event: HookEvent, tool: &str, payload: Value) -> HookReport {
        let mut report = HookReport::default();
        for spec in &self.specs {
            if spec.event != event {
                continue;
            }
            if matches!(event, HookEvent::PreToolUse | HookEvent::PostToolUse)
                && !spec.matches_tool(tool)
            {
                continue;
            }
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            event.hash(&mut hasher);
            spec.command.hash(&mut hasher);
            payload.to_string().hash(&mut hasher);
            if self.deduplicated(hasher.finish()) {
                continue;
            }
            let outcome = run_one(spec, event, tool, &payload).await;
            let stop = outcome.denied();
            report = report.merged(outcome);
            if stop {
                break;
            }
        }
        report
    }

    pub async fn run_pre_tool(&self, tool: &str, args: &Value) -> HookReport {
        self.run(
            HookEvent::PreToolUse,
            tool,
            serde_json::json!({"event": HookEvent::PreToolUse.as_str(), "tool": tool, "args": args}),
        )
        .await
    }

    pub async fn run_post_tool(
        &self,
        tool: &str,
        args: &Value,
        result: &str,
        is_error: bool,
    ) -> HookReport {
        self.run(
            HookEvent::PostToolUse,
            tool,
            serde_json::json!({
                "event": HookEvent::PostToolUse.as_str(),
                "tool": tool,
                "args": args,
                "result": result,
                "is_error": is_error,
            }),
        )
        .await
    }

    pub async fn run_pre_compact(&self, reason: &str, tokens: usize) -> HookReport {
        self.run(
            HookEvent::PreCompact,
            "",
            serde_json::json!({
                "event": HookEvent::PreCompact.as_str(),
                "reason": reason,
                "tokens": tokens,
            }),
        )
        .await
    }
}

async fn run_one(spec: &HookSpec, event: HookEvent, tool: &str, payload: &Value) -> HookReport {
    use tokio::process::Command;
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(&spec.command)
        .env("TRINE_HOOK_EVENT", event.as_str())
        .env("TRINE_HOOK_TOOL", tool)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return HookReport {
                notes: vec![format!("hook `{}` failed to start: {error}", spec.command)],
                ..HookReport::default()
            };
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let body = payload.to_string();
        let _ = stdin.write_all(body.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let output = match tokio::time::timeout(spec.timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return HookReport {
                notes: vec![format!("hook `{}` failed: {error}", spec.command)],
                ..HookReport::default()
            };
        }
        Err(_) => {
            return HookReport {
                notes: vec![format!(
                    "hook `{}` timed out after {:?}; ignored",
                    spec.command, spec.timeout
                )],
                ..HookReport::default()
            };
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let mut report = HookReport::default();
    if let Some(json) = last_json_line(&stdout) {
        apply_json(&mut report, json);
    }
    let exit = output.status.code().unwrap_or(-1);
    if exit == 2 {
        let reason = if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        report.decision = Some(HookDecision::Deny(if reason.is_empty() {
            format!("hook `{}` blocked the call", spec.command)
        } else {
            reason
        }));
    } else if exit != 0 && !stderr.trim().is_empty() {
        report.notes.push(format!(
            "hook `{}` exited {exit}: {}",
            spec.clip_command(),
            stderr.trim()
        ));
    } else if report.context.is_empty()
        && !matches!(event, HookEvent::PreToolUse)
        && !stdout.trim().is_empty()
        && last_json_line(&stdout).is_none()
    {
        report.context.push(stdout.trim().to_string());
    }
    report
}

impl HookSpec {
    fn clip_command(&self) -> String {
        self.command.chars().take(80).collect()
    }
}

fn last_json_line(stdout: &str) -> Option<Value> {
    stdout
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find_map(|line| {
            line.starts_with('{')
                .then(|| serde_json::from_str::<Value>(line).ok())
                .flatten()
        })
}

fn apply_json(report: &mut HookReport, json: Value) {
    let reason = json
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("hook decision")
        .to_string();
    match json.get("decision").and_then(Value::as_str) {
        Some("allow") => report.decision = Some(HookDecision::Allow),
        Some("deny") | Some("block") => report.decision = Some(HookDecision::Deny(reason)),
        Some("ask") | Some("confirm") => report.decision = Some(HookDecision::Ask(reason)),
        _ => {}
    }
    if let Some(args) = json.get("args").or_else(|| json.get("rewritten_args")) {
        report.args_override = Some(args.clone());
    }
    match json.get("context") {
        Some(Value::String(text)) => push_context(report, text),
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    push_context(report, text);
                }
            }
        }
        _ => {}
    }
}

fn push_context(report: &mut HookReport, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let text: String = text.chars().take(MAX_CONTEXT_CHARS).collect();
    report.context.push(text);
}

/// Convenience for callers that only need the hook notices rendered.
pub fn render_notices(notes: &[String]) -> Option<String> {
    if notes.is_empty() {
        None
    } else {
        Some(notes.join("\n"))
    }
}

/// Expand `~` and environment variables in a configured hook path.
pub fn expand_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(dir: &std::path::Path, body: &str) -> String {
        let path = dir.join(format!("hook-{}.sh", body.len()));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().to_string()
    }

    #[tokio::test]
    async fn deny_blocks_and_context_is_collected() {
        let dir = tempfile::tempdir().unwrap();
        let deny = script(
            dir.path(),
            r#"read input; echo '{"decision":"deny","reason":"protected path"}'"#,
        );
        let context = script(
            dir.path(),
            r#"echo '{"context":"remember the style guide"}'"#,
        );
        let registry = HookRegistry::new(vec![
            HookSpec::new("PreToolUse", Some("edit".into()), deny).unwrap(),
            HookSpec::new("PreToolUse", None, context).unwrap(),
        ]);
        let report = registry
            .run_pre_tool("edit", &serde_json::json!({"path": "src/lib.rs"}))
            .await;
        assert!(report.denied());
        assert_eq!(report.deny_reason(), Some("protected path"));
        // The deny stops the chain: no later context hook runs.
        assert!(report.context.is_empty());

        let allowed = registry
            .run_pre_tool("read", &serde_json::json!({"path": "src/lib.rs"}))
            .await;
        assert!(!allowed.denied());
    }

    #[tokio::test]
    async fn args_rewrite_and_exit_code_two() {
        let dir = tempfile::tempdir().unwrap();
        let rewrite = script(
            dir.path(),
            r#"read input; echo '{"args":{"command":"echo safe"}}'"#,
        );
        let registry =
            HookRegistry::new(vec![HookSpec::new("pre_tool_use", None, rewrite).unwrap()]);
        let report = registry
            .run_pre_tool("bash", &serde_json::json!({"command": "rm -rf /"}))
            .await;
        assert_eq!(
            report.args_override,
            Some(serde_json::json!({"command": "echo safe"}))
        );

        let blocker = script(dir.path(), "read input; echo 'no way' >&2; exit 2");
        let registry = HookRegistry::new(vec![HookSpec::new("PreToolUse", None, blocker).unwrap()]);
        let report = registry.run_pre_tool("bash", &Value::Null).await;
        assert_eq!(report.deny_reason(), Some("no way"));
    }

    #[tokio::test]
    async fn payload_reaches_the_hook_and_identical_calls_run_once() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        let count = script(
            dir.path(),
            &format!(
                "cat >/dev/null; echo x >> {}; echo '{{}}'",
                counter.display()
            ),
        );
        let registry = HookRegistry::new(vec![HookSpec::new("PostToolUse", None, count).unwrap()]);
        registry
            .run_post_tool("read", &serde_json::json!({"path": "a"}), "ok", false)
            .await;
        registry
            .run_post_tool("read", &serde_json::json!({"path": "a"}), "ok", false)
            .await;
        let runs = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(runs, 1, "identical invocation must be deduplicated");
        registry
            .run_post_tool("read", &serde_json::json!({"path": "b"}), "ok", false)
            .await;
        let runs = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(runs, 2);
        registry.reset_turn();
        registry
            .run_post_tool("read", &serde_json::json!({"path": "a"}), "ok", false)
            .await;
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap().lines().count(),
            3
        );
    }

    #[tokio::test]
    async fn timeout_fails_open_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let slow = script(dir.path(), "sleep 5; echo done");
        let registry = HookRegistry::new(vec![
            HookSpec::new("PreToolUse", None, slow)
                .unwrap()
                .with_timeout_ms(50),
        ]);
        let started = std::time::Instant::now();
        let report = registry.run_pre_tool("read", &Value::Null).await;
        assert!(!report.denied(), "a timeout must not block the tool");
        assert!(report.notes.iter().any(|note| note.contains("timed out")));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn matchers_support_globs_and_regex() {
        let spec = HookSpec::new("PreToolUse", Some("bash,edit*".into()), "true")
            .unwrap()
            .with_timeout_ms(0);
        assert!(spec.matches_tool("bash"));
        assert!(spec.matches_tool("edit"));
        assert!(spec.matches_tool("edit_file"));
        assert!(!spec.matches_tool("read"));
        let regex = HookSpec::new("PreToolUse", Some("/^(read|grep)$/".into()), "true").unwrap();
        assert!(regex.matches_tool("read"));
        assert!(regex.matches_tool("grep"));
        assert!(!regex.matches_tool("bash"));
        let all = HookSpec::new("PreToolUse", None, "true").unwrap();
        assert!(all.matches_tool("anything"));
    }

    #[test]
    fn event_aliases_parse() {
        assert_eq!(
            HookEvent::parse("pre_tool_use"),
            Some(HookEvent::PreToolUse)
        );
        assert_eq!(HookEvent::parse("PreToolUse"), Some(HookEvent::PreToolUse));
        assert_eq!(
            HookEvent::parse("post-tool-use"),
            Some(HookEvent::PostToolUse)
        );
        assert_eq!(HookEvent::parse("precompact"), Some(HookEvent::PreCompact));
        assert_eq!(HookEvent::parse("nope"), None);
    }
}
