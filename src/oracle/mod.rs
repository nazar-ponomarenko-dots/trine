use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const MAX_WAIT_STEP_SECS: u64 = 45;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OracleTaskKind {
    #[default]
    Plan,
    Debug,
    DiffReview,
}

impl OracleTaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OracleTaskKind::Plan => "plan",
            OracleTaskKind::Debug => "debug",
            OracleTaskKind::DiffReview => "diff_review",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "plan" => Some(OracleTaskKind::Plan),
            "debug" => Some(OracleTaskKind::Debug),
            "diff_review" | "diff-review" | "diffreview" => Some(OracleTaskKind::DiffReview),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleBrief {
    pub mode: OracleTaskKind,
    pub goal: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub relevant_code: String,
    #[serde(default)]
    pub exact_error: Option<String>,
    #[serde(default)]
    pub already_tried: Vec<String>,
}

impl OracleBrief {
    pub fn new(mode: OracleTaskKind, goal: impl Into<String>) -> Self {
        Self {
            mode,
            goal: goal.into(),
            constraints: Vec::new(),
            relevant_code: String::new(),
            exact_error: None,
            already_tried: Vec::new(),
        }
    }

    pub fn with_constraints(mut self, constraints: Vec<String>) -> Self {
        self.constraints = constraints;
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.relevant_code = code.into();
        self
    }

    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.exact_error = Some(error.into());
        self
    }

    pub fn with_tried(mut self, tried: Vec<String>) -> Self {
        self.already_tried = tried;
        self
    }

    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("ORACLE TASK: {}\n\n", self.mode.as_str()));
        out.push_str(&format!("GOAL:\n{}\n", self.goal.trim()));
        if !self.constraints.is_empty() {
            out.push_str("\nCONSTRAINTS:\n");
            for constraint in &self.constraints {
                out.push_str(&format!("- {}\n", constraint.trim()));
            }
        }
        if let Some(error) = self.exact_error.as_deref().map(str::trim)
            && !error.is_empty()
        {
            out.push_str("\nEXACT ERROR:\n```\n");
            out.push_str(error);
            out.push_str("\n```\n");
        }
        if !self.already_tried.is_empty() {
            out.push_str("\nALREADY TRIED (DO NOT REPEAT):\n");
            for attempt in &self.already_tried {
                out.push_str(&format!("- {}\n", attempt.trim()));
            }
        }
        if !self.relevant_code.trim().is_empty() {
            out.push_str("\nRELEVANT CODE / DIFF:\n```\n");
            out.push_str(self.relevant_code.trim_end());
            out.push_str("\n```\n");
        }
        out.push_str(
            "\nReply with the single next concrete action (file, exact change, why). \
             Be short and specific.",
        );
        out
    }
}

pub fn render_brief_markdown(job_id: &str, brief: &OracleBrief) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Oracle job `{job_id}` — {}\n\n",
        brief.mode.as_str()
    ));
    out.push_str(&format!("## Goal\n\n{}\n\n", brief.goal.trim()));
    if !brief.constraints.is_empty() {
        out.push_str("## Constraints\n\n");
        for constraint in &brief.constraints {
            out.push_str(&format!("- {}\n", constraint.trim()));
        }
        out.push('\n');
    }
    if let Some(error) = brief.exact_error.as_deref().map(str::trim)
        && !error.is_empty()
    {
        out.push_str("## Exact error\n\n```\n");
        out.push_str(error);
        out.push_str("\n```\n\n");
    }
    if !brief.already_tried.is_empty() {
        out.push_str("## Already tried (do not repeat)\n\n");
        for attempt in &brief.already_tried {
            out.push_str(&format!("- {}\n", attempt.trim()));
        }
        out.push('\n');
    }
    if !brief.relevant_code.trim().is_empty() {
        out.push_str("## Relevant code / diff\n\n```\n");
        out.push_str(brief.relevant_code.trim_end());
        out.push_str("\n```\n\n");
    }
    out.push_str(&format!(
        "---\n\nSave the answer to `.trine/oracle/{job_id}.reply.md` (or `trine oracle reply {job_id} < text`).\n"
    ));
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeFormat {
    #[default]
    AnthropicMessages,
    OpenAiChat,
}

impl BridgeFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "anthropic" | "anthropic_messages" | "anthropic-messages" | "messages" => {
                Some(BridgeFormat::AnthropicMessages)
            }
            "openai" | "openai_chat" | "openai-chat" | "chat" | "chat_completions" => {
                Some(BridgeFormat::OpenAiChat)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeConfig {
    pub url: String,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub format: BridgeFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayConfig {
    pub dir: PathBuf,
    pub max_wait_sec: u64,
    pub poll_interval_ms: u64,
    #[serde(default = "system_hooks_by_default")]
    pub enable_system_hooks: bool,
}

fn system_hooks_by_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum OracleBackend {
    Bridge(BridgeConfig),
    Relay(RelayConfig),
}

impl OracleBackend {
    pub fn mode_str(&self) -> &'static str {
        match self {
            OracleBackend::Bridge(_) => "bridge",
            OracleBackend::Relay(_) => "relay",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleJob {
    pub job_id: String,
    pub mode: String,
    pub brief_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OracleStatus {
    Pending,
    Done,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleAnswer {
    pub status: OracleStatus,
    pub answer: Option<String>,
}

impl OracleAnswer {
    pub fn pending() -> Self {
        Self {
            status: OracleStatus::Pending,
            answer: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            status: OracleStatus::Error,
            answer: Some(message.into()),
        }
    }

    pub fn is_done(&self) -> bool {
        self.status == OracleStatus::Done
    }
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum OracleError {
    #[error("oracle relay io ({path}): {message}")]
    Io { path: String, message: String },
    #[error("oracle bridge request failed: {0}")]
    Transport(String),
    #[error("oracle bridge returned HTTP {status}: {message}")]
    Http { status: u16, message: String },
    #[error("oracle answer could not be parsed: {0}")]
    Protocol(String),
    #[error("oracle job `{0}` is not active (submit it first)")]
    UnknownJob(String),
}

impl OracleError {
    fn io(path: &Path, error: impl std::fmt::Display) -> Self {
        OracleError::Io {
            path: path.display().to_string(),
            message: error.to_string(),
        }
    }
}

#[derive(Debug)]
enum InFlight {
    Bridge(BridgeHandler),
    Relay(RelayJob),
}

#[derive(Debug)]
struct BridgeHandler {
    brief: OracleBrief,
    format: BridgeFormat,
}

#[derive(Debug)]
struct RelayJob {
    brief_path: PathBuf,
    reply_path: PathBuf,
    max_wait: Duration,
    poll: Duration,
    started: std::time::Instant,
    system_hooks: bool,
}

impl RelayJob {
    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn remaining(&self) -> Duration {
        self.max_wait.saturating_sub(self.elapsed())
    }

    async fn wait(&mut self, timeout: Duration) -> OracleAnswer {
        let deadline = tokio::time::Instant::now() + timeout.min(self.remaining());
        loop {
            if self.reply_path.is_file()
                && let Ok(text) = tokio::fs::read_to_string(&self.reply_path).await
                && !text.trim().is_empty()
            {
                let _ = tokio::fs::remove_file(&self.reply_path).await;
                return OracleAnswer {
                    status: OracleStatus::Done,
                    answer: Some(text.trim().to_string()),
                };
            }
            if tokio::time::Instant::now() >= deadline {
                return if self.elapsed() >= self.max_wait {
                    OracleAnswer::error(format!(
                        "relay timed out after {}s waiting for {}",
                        self.max_wait.as_secs(),
                        self.reply_path.display()
                    ))
                } else {
                    OracleAnswer::pending()
                };
            }
            tokio::time::sleep(self.poll).await;
        }
    }
}

#[derive(Debug)]
pub struct OracleClient {
    backend: OracleBackend,
    jobs: Mutex<HashMap<String, InFlight>>,
    finished: Mutex<HashMap<String, OracleAnswer>>,
    http: reqwest::Client,
    /// Runtime override for the bridge model (`/oracle-model`), so the
    /// oracle model can differ from both the main model and config.toml.
    model_override: Mutex<Option<String>>,
}

impl OracleClient {
    pub fn new(backend: OracleBackend) -> Self {
        let build = || {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(600))
                .build()
                .unwrap_or_default()
        };
        let http = if tokio::runtime::Handle::try_current().is_ok() {
            build()
        } else {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map(|rt| rt.block_on(async { build() }))
                .unwrap_or_default()
        };
        Self {
            backend,
            jobs: Mutex::new(HashMap::new()),
            finished: Mutex::new(HashMap::new()),
            http,
            model_override: Mutex::new(None),
        }
    }

    /// Change the model used for bridge requests at runtime.
    pub fn set_model(&self, model: Option<String>) {
        if let Ok(mut slot) = self.model_override.lock() {
            *slot = model;
        }
    }

    /// Effective oracle model: the runtime override, else the configured one.
    pub fn model(&self) -> Option<String> {
        if let Ok(slot) = self.model_override.lock()
            && let Some(model) = slot.as_ref()
        {
            return Some(model.clone());
        }
        match &self.backend {
            OracleBackend::Bridge(config) => config.model.clone(),
            OracleBackend::Relay(_) => None,
        }
    }

    pub fn bridge(url: impl Into<String>, format: BridgeFormat) -> Self {
        Self::new(OracleBackend::Bridge(BridgeConfig {
            url: url.into(),
            model: None,
            api_key_env: None,
            format,
        }))
    }

    pub fn relay(workspace_root: impl AsRef<Path>) -> Self {
        Self::new(OracleBackend::Relay(default_relay_config(workspace_root)))
    }

    pub fn backend(&self) -> &OracleBackend {
        &self.backend
    }

    pub fn mode_str(&self) -> &'static str {
        self.backend.mode_str()
    }

    pub async fn submit(&self, brief: &OracleBrief) -> Result<OracleJob, OracleError> {
        self.prune_expired();
        let job_id = self.new_job_id();
        match &self.backend {
            OracleBackend::Bridge(config) => {
                self.jobs.lock().expect("oracle jobs poisoned").insert(
                    job_id.clone(),
                    InFlight::Bridge(BridgeHandler {
                        brief: brief.clone(),
                        format: config.format,
                    }),
                );
                Ok(OracleJob {
                    job_id,
                    mode: "bridge".to_string(),
                    brief_path: None,
                })
            }
            OracleBackend::Relay(config) => {
                let brief_path = config.dir.join(format!("{job_id}.prompt.md"));
                let reply_path = config.dir.join(format!("{job_id}.reply.md"));
                tokio::fs::create_dir_all(&config.dir)
                    .await
                    .map_err(|e| OracleError::io(&config.dir, e))?;
                tokio::fs::write(&brief_path, render_brief_markdown(&job_id, brief))
                    .await
                    .map_err(|e| OracleError::io(&brief_path, e))?;
                let job = RelayJob {
                    brief_path: brief_path.clone(),
                    reply_path,
                    max_wait: Duration::from_secs(config.max_wait_sec.max(1)),
                    poll: Duration::from_millis(config.poll_interval_ms.max(10)),
                    started: std::time::Instant::now(),
                    system_hooks: config.enable_system_hooks,
                };
                job.publish();
                self.jobs
                    .lock()
                    .expect("oracle jobs poisoned")
                    .insert(job_id.clone(), InFlight::Relay(job));
                Ok(OracleJob {
                    job_id,
                    mode: "relay".to_string(),
                    brief_path: Some(brief_path),
                })
            }
        }
    }

    pub async fn wait(&self, job_id: &str, timeout_sec: u64) -> OracleAnswer {
        let timeout = Duration::from_secs(timeout_sec.clamp(1, MAX_WAIT_STEP_SECS));
        if let Some(answer) = self
            .finished
            .lock()
            .expect("oracle finished poisoned")
            .get(job_id)
        {
            return answer.clone();
        }

        enum Step {
            Missing,
            Bridge(BridgeHandler),
            Relay(RelayJob),
        }
        let step = {
            let mut jobs = self.jobs.lock().expect("oracle jobs poisoned");
            match jobs.get_mut(job_id) {
                None => Step::Missing,
                Some(InFlight::Bridge(handler)) => Step::Bridge(BridgeHandler {
                    brief: handler.brief.clone(),
                    format: handler.format,
                }),
                Some(InFlight::Relay(_)) => match jobs.remove(job_id) {
                    Some(InFlight::Relay(job)) => Step::Relay(job),
                    other => {
                        if let Some(other) = other {
                            jobs.insert(job_id.to_string(), other);
                        }
                        Step::Missing
                    }
                },
            }
        };

        let bridge = match step {
            Step::Missing => {
                return OracleAnswer::error(format!("unknown oracle job `{job_id}`"));
            }
            Step::Relay(mut job) => {
                let answer = job.wait(timeout).await;
                if answer.status == OracleStatus::Done {
                    self.remember(job_id, &answer);
                } else if answer.status == OracleStatus::Pending {
                    self.jobs
                        .lock()
                        .expect("oracle jobs poisoned")
                        .insert(job_id.to_string(), InFlight::Relay(job));
                }
                return answer;
            }
            Step::Bridge(handler) => Some(handler),
        };

        if let Some(handler) = bridge {
            let answer = match self.request_bridge(&handler).await {
                Ok(text) => OracleAnswer {
                    status: OracleStatus::Done,
                    answer: Some(text),
                },
                Err(error) => OracleAnswer::error(error.to_string()),
            };
            self.jobs
                .lock()
                .expect("oracle jobs poisoned")
                .remove(job_id);
            self.remember(job_id, &answer);
            return answer;
        }
        OracleAnswer::pending()
    }

    pub async fn ask_blocking(&self, brief: &OracleBrief) -> Result<String, OracleError> {
        let job = self.submit(brief).await?;
        let limit = match &self.backend {
            OracleBackend::Bridge(_) => None,
            OracleBackend::Relay(config) => Some(config.max_wait_sec.max(1)),
        };
        let started = std::time::Instant::now();
        loop {
            let answer = self.wait(&job.job_id, MAX_WAIT_STEP_SECS).await;
            match answer.status {
                OracleStatus::Done => {
                    return Ok(answer.answer.unwrap_or_default());
                }
                OracleStatus::Error => {
                    return Err(OracleError::Protocol(
                        answer
                            .answer
                            .unwrap_or_else(|| "oracle answered with an error".to_string()),
                    ));
                }
                OracleStatus::Pending => {
                    if let Some(limit) = limit
                        && started.elapsed() >= Duration::from_secs(limit)
                    {
                        return Err(OracleError::Protocol(format!(
                            "relay timed out after {}s waiting for the reply",
                            limit
                        )));
                    }
                }
            }
        }
    }

    async fn request_bridge(&self, handler: &BridgeHandler) -> Result<String, OracleError> {
        let OracleBackend::Bridge(config) = &self.backend else {
            return Err(OracleError::Protocol("client is not a bridge".to_string()));
        };
        let brief = &handler.brief;
        let system = "You are an external senior engineer consulted by a coding agent that is stuck. \
                      Answer with the single best next action. No tools are available.";
        let user = brief.render_text();
        let model = self.model();
        let body = match handler.format {
            BridgeFormat::AnthropicMessages => {
                let mut body = Map::new();
                if let Some(model) = model.as_deref() {
                    body.insert("model".to_string(), json!(model));
                }
                body.insert("max_tokens".to_string(), json!(2_048));
                body.insert("stream".to_string(), json!(false));
                body.insert("system".to_string(), json!(system));
                body.insert(
                    "messages".to_string(),
                    json!([{"role": "user", "content": user}]),
                );
                Value::Object(body)
            }
            BridgeFormat::OpenAiChat => {
                let mut body = Map::new();
                if let Some(model) = model.as_deref() {
                    body.insert("model".to_string(), json!(model));
                }
                body.insert("stream".to_string(), json!(false));
                body.insert(
                    "messages".to_string(),
                    json!([
                        {"role": "system", "content": system},
                        {"role": "user", "content": user}
                    ]),
                );
                Value::Object(body)
            }
        };

        let mut request = self
            .http
            .post(&config.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&body);
        if let Some(env) = config.api_key_env.as_deref()
            && let Ok(key) = std::env::var(env)
            && !key.is_empty()
        {
            request = match handler.format {
                BridgeFormat::AnthropicMessages => request.header("x-api-key", key).header(
                    "anthropic-version",
                    crate::providers::anthropic::DEFAULT_API_VERSION,
                ),
                BridgeFormat::OpenAiChat => request.bearer_auth(key),
            };
        }
        let response = request.send().await.map_err(|e| {
            OracleError::Transport(format!("request to {} failed: {e}", config.url))
        })?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(OracleError::Http {
                status: status.as_u16(),
                message: text.chars().take(500).collect(),
            });
        }
        let value: Value = serde_json::from_str(&text).map_err(|e| {
            OracleError::Protocol(format!(
                "bridge body is not JSON ({e}): {}",
                text.chars().take(200).collect::<String>()
            ))
        })?;
        extract_bridge_text(handler.format, &value)
            .filter(|answer| !answer.trim().is_empty())
            .ok_or_else(|| OracleError::Protocol("bridge answer has no text".to_string()))
    }

    fn remember(&self, job_id: &str, answer: &OracleAnswer) {
        self.finished
            .lock()
            .expect("oracle finished poisoned")
            .insert(job_id.to_string(), answer.clone());
    }

    fn prune_expired(&self) {
        let mut finished = self.finished.lock().expect("oracle finished poisoned");
        if finished.len() > 64 {
            finished.clear();
        }
    }

    fn new_job_id(&self) -> String {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!(
            "oracle-{millis}-{pid}-{seq}",
            pid = std::process::id(),
            seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }
}

pub fn extract_bridge_text(format: BridgeFormat, value: &Value) -> Option<String> {
    match format {
        BridgeFormat::AnthropicMessages => {
            let parts: Vec<&str> = value
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|block| block.get("text").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            Some(parts.join("\n"))
        }
        BridgeFormat::OpenAiChat => {
            let content = value.pointer("/choices/0/message/content")?;
            if let Some(text) = content.as_str() {
                return Some(text.to_string());
            }
            let parts: Vec<&str> = content
                .as_array()?
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect();
            Some(parts.join("\n"))
        }
    }
}

pub fn default_relay_config(workspace_root: impl AsRef<Path>) -> RelayConfig {
    RelayConfig {
        dir: workspace_root.as_ref().join(".trine/oracle"),
        max_wait_sec: 300,
        poll_interval_ms: 500,
        enable_system_hooks: cfg!(not(test)),
    }
}

impl RelayJob {
    fn publish(&self) {
        if !self.system_hooks {
            return;
        }
        if let Ok(text) = std::fs::read_to_string(&self.brief_path) {
            copy_to_clipboard(&text);
            notify(&format!(
                "trine oracle: brief is ready — save the answer to {}",
                self.reply_path.display()
            ));
        }
    }
}

pub fn copy_to_clipboard(text: &str) -> bool {
    let candidates: [(&str, &[&str]); 4] = [
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
        ("pbcopy", &[]),
    ];
    for (program, args) in candidates {
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let ok = child.stdin.take().is_some_and(|mut stdin| {
            std::io::Write::write_all(&mut stdin, text.as_bytes()).is_ok()
        });
        if ok && child.wait().is_ok_and(|status| status.success()) {
            return true;
        }
    }
    false
}

/// Read the system clipboard, for pasting into TUI forms (ctrl+shift+v).
pub fn read_clipboard() -> Option<String> {
    let candidates: [(&str, &[&str]); 4] = [
        ("wl-paste", &["--no-newline"]),
        ("xclip", &["-selection", "clipboard", "-o"]),
        ("xsel", &["--clipboard", "--output"]),
        ("pbpaste", &[]),
    ];
    for (program, args) in candidates {
        let Ok(output) = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout).to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

pub fn notify(message: &str) -> bool {
    if Command::new("notify-send")
        .arg("trine")
        .arg(message)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        return true;
    }
    Command::new("osascript")
        .arg("-e")
        .arg(format!(
            "display notification \"{}\" with title \"trine\"",
            message.replace('"', "'")
        ))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn write_reply(
    workspace_root: impl AsRef<Path>,
    job_id: &str,
    answer: &str,
) -> Result<PathBuf, OracleError> {
    let dir = workspace_root.as_ref().join(".trine/oracle");
    std::fs::create_dir_all(&dir).map_err(|e| OracleError::io(&dir, e))?;
    let path = dir.join(format!("{job_id}.reply.md"));
    std::fs::write(&path, answer).map_err(|e| OracleError::io(&path, e))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn brief() -> OracleBrief {
        OracleBrief::new(OracleTaskKind::Debug, "fix E0521 in src/net.rs")
            .with_constraints(vec!["no new deps".to_string()])
            .with_error("E0521 borrowed data escapes")
            .with_tried(vec!["changed lifetime to 'static".to_string()])
            .with_code("src/net.rs:42 impl Client { fn parse(&self) {} }")
    }

    async fn mock_http(status: u16, body: String) -> (SocketAddr, ArcRequests) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: ArcRequests = std::sync::Arc::default();
        let slot = captured.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut tmp = [0u8; 4096];
                let (headers, first_body) = loop {
                    let n = socket.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break (String::new(), Vec::new());
                    }
                    head.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                        let rest = head[pos + 4..].to_vec();
                        break (String::from_utf8_lossy(&head[..pos]).to_string(), rest);
                    }
                };
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                let mut body_bytes = first_body;
                while body_bytes.len() < length {
                    let n = socket.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body_bytes.extend_from_slice(&tmp[..n]);
                }
                slot.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body_bytes).to_string());
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (addr, captured)
    }

    type ArcRequests = std::sync::Arc<Mutex<Vec<String>>>;

    fn relay_client(dir: &Path, max_wait_sec: u64) -> OracleClient {
        OracleClient::new(OracleBackend::Relay(RelayConfig {
            dir: dir.join(".trine/oracle"),
            max_wait_sec,
            poll_interval_ms: 20,
            enable_system_hooks: false,
        }))
    }

    #[tokio::test]
    async fn relay_writes_prompt_reads_reply() {
        let dir = tempfile::tempdir().unwrap();
        let client = relay_client(dir.path(), 5);
        let job = client.submit(&brief()).await.expect("relay submit");

        let prompt = dir
            .path()
            .join(format!(".trine/oracle/{}.prompt.md", job.job_id));
        let text = std::fs::read_to_string(&prompt).expect("prompt.md exists");
        assert!(text.contains("fix E0521"), "{text}");
        assert!(text.contains("## Already tried"), "{text}");

        let first = client.wait(&job.job_id, 1).await;
        assert_eq!(first.status, OracleStatus::Pending, "{first:?}");

        std::fs::write(
            dir.path()
                .join(format!(".trine/oracle/{}.reply.md", job.job_id)),
            "Take &self by value and clone the Arc before spawn.\n",
        )
        .unwrap();
        let answer = client.wait(&job.job_id, 5).await;
        assert_eq!(answer.status, OracleStatus::Done, "{answer:?}");
        assert!(answer.answer.as_deref().unwrap().contains("clone the Arc"));
        assert!(client.wait(&job.job_id, 45).await.is_done());
    }

    #[tokio::test]
    async fn relay_times_out_when_reply_never_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let client = relay_client(dir.path(), 1);
        let started = std::time::Instant::now();
        let error = client
            .ask_blocking(&brief())
            .await
            .expect_err("no reply must be a timeout error");
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn relay_missing_helpers_do_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let client = relay_client(dir.path(), 1);
        let job = client.submit(&brief()).await.expect("relay submit");
        assert!(job.brief_path.unwrap().is_file());
    }

    #[tokio::test]
    async fn bridge_anthropic_sends_no_tools_and_returns_text() {
        let (addr, requests) = mock_http(
            200,
            json!({"content": [{"type": "thinking", "thinking": "x"}, {"type": "text", "text": "Set the lifetime to 'a."}], "stop_reason": "end_turn"})
                .to_string(),
        )
        .await;
        let client = OracleClient::bridge(
            format!("http://{addr}/v1/messages"),
            BridgeFormat::AnthropicMessages,
        );
        let answer = client.ask_blocking(&brief()).await.expect("bridge answer");
        assert_eq!(answer, "Set the lifetime to 'a.");

        let sent = requests.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        let body: Value = serde_json::from_str(&sent[0]).unwrap();
        assert!(body.get("tools").is_none(), "bridge must not send tools");
        assert_eq!(body["stream"], json!(false));
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("E0521")
        );
    }

    #[tokio::test]
    async fn bridge_model_override_wins_over_configured_model() {
        let (addr, requests) = mock_http(
            200,
            json!({"content": [{"type": "text", "text": "ok"}]}).to_string(),
        )
        .await;
        let client = OracleClient::new(OracleBackend::Bridge(BridgeConfig {
            url: format!("http://{addr}/v1/messages"),
            model: Some("configured-model".into()),
            api_key_env: None,
            format: BridgeFormat::AnthropicMessages,
        }));
        client.set_model(Some("oracle-model-x".into()));
        assert_eq!(client.model().as_deref(), Some("oracle-model-x"));
        client.ask_blocking(&brief()).await.expect("bridge answer");
        let sent = requests.lock().unwrap().clone();
        let body: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(body["model"], json!("oracle-model-x"));

        client.set_model(None);
        client.ask_blocking(&brief()).await.expect("bridge answer");
        let sent = requests.lock().unwrap().clone();
        let body: Value = serde_json::from_str(&sent[1]).unwrap();
        assert_eq!(body["model"], json!("configured-model"));
    }

    #[tokio::test]
    async fn bridge_openai_chat_parses_choices() {
        let (addr, requests) = mock_http(
            200,
            json!({"choices": [{"message": {"role": "assistant", "content": "Use Arc::clone."}}]})
                .to_string(),
        )
        .await;
        let client = OracleClient::bridge(
            format!("http://{addr}/v1/chat/completions"),
            BridgeFormat::OpenAiChat,
        );
        let answer = client.ask_blocking(&brief()).await.expect("bridge answer");
        assert_eq!(answer, "Use Arc::clone.");
        let sent = requests.lock().unwrap().clone();
        let body: Value = serde_json::from_str(&sent[0]).unwrap();
        assert!(body.get("tools").is_none());
        assert_eq!(body["messages"][0]["role"], json!("system"));
    }

    #[tokio::test]
    async fn bridge_http_error_is_surfaced() {
        let (addr, _) = mock_http(500, "{\"error\":\"boom\"}".to_string()).await;
        let client = OracleClient::bridge(
            format!("http://{addr}/v1/messages"),
            BridgeFormat::AnthropicMessages,
        );
        let error = client
            .ask_blocking(&brief())
            .await
            .expect_err("500 must be an error");
        assert!(error.to_string().contains("500"), "{error}");
    }

    #[test]
    fn brief_renders_markdown_and_plain_text() {
        let md = render_brief_markdown("job-1", &brief());
        assert!(md.contains("# Oracle job `job-1`"));
        assert!(md.contains("reply.md"));
        let text = brief().render_text();
        assert!(text.contains("ORACLE TASK: debug"));
        assert!(text.contains("ALREADY TRIED"));
    }
}
