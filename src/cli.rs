//! Classic CLI frontend: a plain line-oriented terminal REPL over the drive
//! engine.
//!
//! Deliberately minimal and classic: no alternate screen, no mouse handling,
//! no full-screen redraw. The model's thinking is never rendered; `<summary>`
//! blocks are shown by default (`--no-summary` or `/summary off` hides them).
//! Tools and approvals are one line each.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::drive::{DriveOptions, DriveSink, drive_loop};
use crate::providers::LlmProvider;

const LOGO: &str = r#"      /\
     /  \    trine
    /____\   agentic coding harness"#;

fn banner() -> String {
    let mut text = LOGO.to_string();
    text.push_str(&format!(
        "\n\nclassic CLI {} · /help for commands · ctrl+d to exit",
        env!("CARGO_PKG_VERSION")
    ));
    text
}

enum SummaryState {
    Normal,
    Inside(String),
}

/// Streams assistant text, keeping or dropping `<summary>` blocks.
struct SummaryFilter {
    show: bool,
    buffer: String,
    state: SummaryState,
}

impl SummaryFilter {
    fn new(show: bool) -> Self {
        Self {
            show,
            buffer: String::new(),
            state: SummaryState::Normal,
        }
    }

    fn reset(&mut self) {
        self.buffer.clear();
        self.state = SummaryState::Normal;
    }

    fn push(&mut self, text: &str) -> String {
        self.buffer.push_str(text);
        let mut out = String::new();
        loop {
            match &self.state {
                SummaryState::Normal => {
                    let open = ["<summary>", "<trine_summary>"]
                        .iter()
                        .filter_map(|tag| self.buffer.find(tag).map(|index| (index, *tag)))
                        .min_by_key(|(index, _)| *index);
                    let Some((index, tag)) = open else {
                        // Keep a possible split tag's prefix buffered.
                        let keep = self
                            .buffer
                            .len()
                            .saturating_sub(tag_prefix_len(&self.buffer));
                        out.push_str(&self.buffer[..keep]);
                        self.buffer.drain(..keep);
                        break;
                    };
                    out.push_str(&self.buffer[..index]);
                    self.buffer.drain(..index + tag.len());
                    self.state = SummaryState::Inside(
                        if tag == "<summary>" {
                            "</summary>"
                        } else {
                            "</trine_summary>"
                        }
                        .to_string(),
                    );
                }
                SummaryState::Inside(close) => {
                    let Some(index) = self.buffer.find(close.as_str()) else {
                        break;
                    };
                    let content = self.buffer[..index].trim().to_string();
                    self.buffer.drain(..index + close.len());
                    if self.show && !content.is_empty() {
                        out.push_str(&format!("[summary] {content}\n"));
                    }
                    self.state = SummaryState::Normal;
                }
            }
        }
        out
    }

    fn finish(&mut self) -> String {
        let mut out = String::new();
        match std::mem::replace(&mut self.state, SummaryState::Normal) {
            SummaryState::Normal => out.push_str(&self.buffer),
            SummaryState::Inside(_) => {
                if self.show && !self.buffer.trim().is_empty() {
                    out.push_str(&format!("[summary] {}\n", self.buffer.trim()));
                }
            }
        }
        self.buffer.clear();
        out
    }
}

/// Length of the longest suffix of `text` that could start an opening tag,
/// so `<sum` is not printed before `<summary>` arrives in the next chunk.
fn tag_prefix_len(text: &str) -> usize {
    const TAGS: [&str; 2] = ["<summary>", "<trine_summary>"];
    let mut best = 0usize;
    for tag in TAGS {
        for len in 1..tag.len() {
            if text.ends_with(&tag[..len]) {
                best = best.max(len);
            }
        }
    }
    best
}

fn print(text: &str) {
    use std::io::Write;
    print!("{text}");
    let _ = std::io::stdout().flush();
}

fn println_line(text: &str) {
    use std::io::Write;
    println!("{text}");
    let _ = std::io::stdout().flush();
}

/// Dim gray for commands and meta lines; plain text when stdout is not a TTY.
fn gray(text: &str) -> String {
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() {
        format!("[90m{text}[0m")
    } else {
        text.to_string()
    }
}

fn render_providers_text(event: &serde_json::Value) -> String {
    let current = event.get("current").and_then(|v| v.as_str()).unwrap_or("");
    let model = event.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let mut out = format!("providers (current: {current} · {model})");
    for item in event
        .get("items")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let kind = item.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let default_model = item.get("model").and_then(|v| v.as_str()).unwrap_or("");
        let marker = if name == current { "* " } else { "  " };
        out.push_str(&format!("\n{marker}{name} [{kind}] {default_model}"));
        let models: Vec<&str> = item
            .get("models")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|model| model.as_str())
            .collect();
        if !models.is_empty() {
            out.push_str(&format!("\n    models: {}", models.join(", ")));
        }
    }
    out.push_str("\n\nuse /model <name> or /model <provider>/<name>; /models <provider> discovers live models");
    out
}

/// Slash commands the drive engine parses itself from `{"type":"prompt"}`.
const FORWARDED_COMMANDS: &[&str] = &[
    "mode",
    "structured",
    "epoch",
    "handoff",
    "compact",
    "context",
    "oracle",
    "oracle-model",
    "class",
    "undo",
    "redo",
    "checkpoints",
    "plan",
    "init",
    "clear",
    "retry",
    "queue_remove",
    "queue_pop",
];

fn print_flush(text: &str) {
    use std::io::Write;
    print!("{text}");
    let _ = std::io::stdout().flush();
}

fn render_sessions(event: &serde_json::Value) -> String {
    let items = event
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return "sessions: none yet".to_string();
    }
    let mut out = String::from("sessions (use /resume <name>):");
    for item in items {
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let messages = item.get("messages").and_then(|v| v.as_u64()).unwrap_or(0);
        let age = item.get("age_sec").and_then(|v| v.as_u64()).unwrap_or(0);
        let label = if title.trim().is_empty() {
            name.to_string()
        } else {
            format!("{name} · {title}")
        };
        out.push_str(&format!("\n  {label}  [{messages} msg · {age}s ago]"));
    }
    out
}

fn render_history(event: &serde_json::Value) -> String {
    let name = event
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("session");
    let items = event
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = format!("history · {name}");
    for item in items {
        let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let content = item
            .get("content")
            .and_then(|v| v.as_str())
            .filter(|text| !text.trim().is_empty())
            .or_else(|| item.get("summary").and_then(|v| v.as_str()))
            .unwrap_or("");
        out.push_str(&format!("\n[{role}] {content}"));
    }
    out
}

fn render_context(event: &serde_json::Value) -> String {
    let lines: Vec<&str> = event
        .get("lines")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|line| line.as_str())
        .collect();
    let mut out = String::from("◆ context");
    for line in lines {
        out.push_str(&format!("\n  {line}"));
    }
    out
}

fn render_mcp_servers(servers: &[serde_json::Value]) -> String {
    if servers.is_empty() {
        return "mcp: no MCP servers configured".to_string();
    }
    let mut out = String::from("mcp:");
    for server in servers {
        let name = server.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let status = server.get("status").and_then(|v| v.as_str()).unwrap_or("?");
        let error = server.get("error").and_then(|v| v.as_str()).unwrap_or("");
        let count = |key: &str| {
            server
                .get(key)
                .and_then(|v| v.as_u64())
                .or_else(|| {
                    server
                        .get(key)
                        .and_then(|v| v.as_array())
                        .map(|items| items.len() as u64)
                })
                .unwrap_or(0)
        };
        out.push_str(&format!("\n  {name} {status}"));
        if !error.is_empty() {
            out.push_str(&format!(": {error}"));
        } else {
            out.push_str(&format!(
                " · tools={} resources={} prompts={}",
                count("tools"),
                count("resources"),
                count("prompts")
            ));
        }
    }
    out
}

fn parse_kv_args(arg: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for token in arg.split_whitespace() {
        if let Some((key, value)) = token.split_once('=') {
            let value = value.trim_matches(['"', '\'']);
            if !key.is_empty() {
                map.insert(key.to_ascii_lowercase(), value.to_string());
            }
        }
    }
    map
}

fn provider_command(update: bool, arg: &str) -> Result<serde_json::Value, String> {
    let fields = parse_kv_args(arg);
    let name = fields.get("name").cloned().unwrap_or_default();
    if name.trim().is_empty() {
        return Err(
            "usage: name=... base_url=... model=... [kind=openai-compat|gemini|anthropic]"
                .to_string(),
        );
    }
    if update {
        let mut command = json!({"type": "update_provider", "name": name});
        let mut touched = false;
        for key in ["base_url", "model", "api_key", "api_key_env"] {
            if let Some(value) = fields.get(key) {
                command[key] = json!(value);
                touched = true;
            }
        }
        if let Some(models) = fields.get("models") {
            let list: Vec<&str> = models
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .collect();
            if !list.is_empty() {
                command["models"] = json!(list);
                touched = true;
            }
        }
        if !touched {
            return Err(
                "provider-update needs one of base_url= model= models= api_key= api_key_env="
                    .to_string(),
            );
        }
        return Ok(command);
    }
    let base_url = fields.get("base_url").cloned().unwrap_or_default();
    let model = fields
        .get("model")
        .or_else(|| fields.get("models"))
        .cloned()
        .unwrap_or_default();
    if base_url.trim().is_empty() || model.trim().is_empty() {
        return Err(
            "provider-add needs name=... base_url=... model=... (or models=a,b)".to_string(),
        );
    }
    let mut command = json!({
        "type": "add_provider",
        "name": name,
        "kind": fields.get("kind").cloned().unwrap_or_else(|| "openai-compat".to_string()),
        "base_url": base_url,
        "model": model,
    });
    if let Some(models) = fields.get("models") {
        let list: Vec<&str> = models
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect();
        if !list.is_empty() {
            command["models"] = json!(list);
        }
    }
    if let Some(key) = fields.get("api_key") {
        command["api_key"] = json!(key);
    }
    if let Some(env) = fields.get("api_key_env") {
        command["api_key_env"] = json!(env);
    }
    Ok(command)
}

fn last_code_block(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let fences: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.trim_start().starts_with("```"))
        .map(|(index, _)| index)
        .collect();
    if fences.len() < 2 {
        return None;
    }
    let start = fences[fences.len() - 2];
    let end = fences[fences.len() - 1];
    if end <= start + 1 {
        return None;
    }
    let code = lines[start + 1..end].join("\n").trim().to_string();
    (!code.is_empty()).then_some(code)
}

fn chat_markdown(provider: &str, mode: &str, workspace: &str, chat: &str) -> String {
    let head = format!(
        "# trine chat export\n\nprovider: {provider} · mode: {mode} · workspace: {workspace}\n\n---\n\n"
    );
    crate::core::secrets::redact(&format!("{head}{chat}"))
}

fn render_provider_models(event: &serde_json::Value) -> String {
    let provider = event.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    let items: Vec<&str> = event
        .get("items")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.as_str()
                .or_else(|| item.get("id").and_then(|v| v.as_str()))
        })
        .collect();
    if items.is_empty() {
        format!("{provider}: no models reported")
    } else {
        format!("{provider}: {}", items.join(", "))
    }
}

/// Tracks whether the prompt line is currently on screen so log lines never
/// get glued to it.
#[derive(Default)]
struct ClassicUi {
    busy: bool,
    prompt_shown: bool,
}

impl ClassicUi {
    fn prompt(&mut self) {
        if !self.busy && !self.prompt_shown {
            print("\ntrine> ");
            self.prompt_shown = true;
        }
    }

    fn line(&mut self, text: &str) {
        if self.prompt_shown {
            self.prompt_shown = false;
            println_line("");
        }
        println_line(text);
    }

    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.prompt_shown {
            self.prompt_shown = false;
            print("\n");
        }
        print(text);
    }

    fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
        self.prompt_shown = false;
    }
}

/// Interactive classic CLI over the drive engine. Thinking is never
/// rendered; summaries are shown unless `show_summary` is off.
pub async fn run_classic_cli(
    options: DriveOptions,
    primary: Arc<dyn LlmProvider>,
    fallbacks: Vec<Arc<dyn LlmProvider>>,
    show_summary: bool,
) -> Result<(), String> {
    let workspace = options.workspace.display().to_string();
    let initial_provider = options.provider.clone();
    let initial_model = options.model.clone();
    let initial_mode = options.mode.as_str().to_string();
    let (sink, mut events) = DriveSink::channel();
    let (mut input, engine_input) = tokio::io::duplex(64 * 1024);
    let engine = tokio::spawn(async move {
        drive_loop(
            BufReader::new(engine_input),
            sink,
            options,
            primary,
            fallbacks,
        )
        .await
    });

    println_line(&banner());
    let mut current_provider = initial_provider;
    let mut current_model = initial_model;
    let mut current_mode = initial_mode;
    // The engine pushes the provider list on startup and after switches; only
    // echo it when the user asked (or a switch needs confirmation).
    let mut render_providers = false;
    let mut render_turbo = false;
    let mut show_summary = show_summary;
    let mut filter = SummaryFilter::new(show_summary);
    let mut ui = ClassicUi::default();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut chat = String::new();
    // (uncached in, cached in, cache write, output)
    let mut usage = (0u64, 0u64, 0u64, 0u64);
    let mut queue_items: Vec<String> = Vec::new();
    let mut mcp_servers: Vec<serde_json::Value> = Vec::new();

    loop {
        tokio::select! {
            event = events.recv() => {
                let Some(event) = event else { break };
                let kind = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match kind {
                    "text" => {
                        let text = event.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        let rendered = filter.push(text);
                        if !rendered.is_empty() {
                            chat.push_str(&rendered);
                            ui.text(&rendered);
                        }
                    }
                    // Thoughts are hidden entirely; only summaries may show.
                    "thinking" | "context_stats" | "ledger" | "profile" | "session"
                    | "todos" | "clipboard" | "url_test" => {}
                    "usage" => {
                        usage.0 += event.get("in").and_then(|v| v.as_u64()).unwrap_or(0);
                        usage.1 += event.get("cached").and_then(|v| v.as_u64()).unwrap_or(0);
                        usage.2 += event.get("cache_write").and_then(|v| v.as_u64()).unwrap_or(0);
                        usage.3 += event.get("out").and_then(|v| v.as_u64()).unwrap_or(0);
                    }
                    "turbo" => {
                        if render_turbo {
                            render_turbo = false;
                            let on = event.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                            ui.line(&gray(&format!(
                                "turbo {}",
                                if on { "on" } else { "off" }
                            )));
                            ui.prompt();
                        }
                    }
                    "welcome" => ui.prompt(),
                    "providers" => {
                        current_provider = event
                            .get("current")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        current_model = event
                            .get("model")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if render_providers {
                            render_providers = false;
                            ui.line(&render_providers_text(&event));
                            ui.prompt();
                        }
                    }
                    "provider_models" => {
                        ui.line(&render_provider_models(&event));
                        ui.prompt();
                    }
                    "model_class_prompt" => {
                        if let Some(provider) = event.get("provider").and_then(|v| v.as_str()) {
                            current_provider = provider.to_string();
                        }
                        if let Some(model) = event.get("model").and_then(|v| v.as_str()) {
                            current_model = model.to_string();
                        }
                        let current = event.get("current").and_then(|v| v.as_str());
                        ui.line(&format!(
                            "[class] {current_model}: {} (use /class weak|medium|strong|frontier)",
                            current.unwrap_or("unset"),
                        ));
                        ui.prompt();
                    }
                    "model_class" => {
                        let model = event.get("model").and_then(|v| v.as_str()).unwrap_or("");
                        let class = event.get("class").and_then(|v| v.as_str()).unwrap_or("unset");
                        ui.line(&format!("[class] {model} -> {class}"));
                        ui.prompt();
                    }
                    "mode_changed" => {
                        let mode = event.get("mode").and_then(|v| v.as_str()).unwrap_or("");
                        current_mode = mode.to_string();
                        ui.line(&format!("[mode] {mode}"));
                        ui.prompt();
                    }
                    "plan_changed" => {
                        let on = event.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                        ui.line(&format!("[plan] {}", if on { "on" } else { "off" }));
                        ui.prompt();
                    }
                    "provider" => {
                        let from = event.get("from").and_then(|v| v.as_str()).unwrap_or("");
                        let to = event.get("to").and_then(|v| v.as_str()).unwrap_or("");
                        let reason = event.get("reason").and_then(|v| v.as_str()).unwrap_or("");
                        ui.line(&format!("[provider] {from} -> {to} ({reason})"));
                    }
                    "file_changed" => {
                        let path = event.get("path").and_then(|v| v.as_str()).unwrap_or("");
                        let added = event.get("added").and_then(|v| v.as_u64()).unwrap_or(0);
                        let removed = event.get("removed").and_then(|v| v.as_u64()).unwrap_or(0);
                        ui.line(&gray(&format!("[file] {path} +{added} -{removed}")));
                    }
                    "context" => {
                        ui.line(&render_context(&event));
                        ui.prompt();
                    }
                    "sessions" => {
                        ui.line(&render_sessions(&event));
                        ui.prompt();
                    }
                    "history" => {
                        ui.line(&render_history(&event));
                        ui.prompt();
                    }
                    "mcp_status" => {
                        mcp_servers = event
                            .get("servers")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                    }
                    "queue_popped" => {
                        let text = event.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        ui.line(&format!("[queue] popped: {text}"));
                        ui.prompt();
                    }
                    "tool_started" => {
                        let name = event.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                        let summary = event.get("summary").and_then(|v| v.as_str()).unwrap_or("");
                        ui.line(&gray(&format!("[{name}] {summary}")));
                    }
                    "tool_finished" => {
                        let name = event.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                        let error = event.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
                        let preview = event.get("preview").and_then(|v| v.as_str()).unwrap_or("");
                        ui.line(&gray(&format!(
                            "[{name}] {} {preview}",
                            if error { "error" } else { "ok" }
                        )));
                    }
                    "approval" => {
                        let id = event.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let command = event.get("command").and_then(|v| v.as_str()).unwrap_or("");
                        let detail = event.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                        ui.line(&format!("[approval] {command}"));
                        if !detail.is_empty() {
                            for line in detail.lines().take(20) {
                                println_line(&format!("  {line}"));
                            }
                        }
                        print_flush("[y]es / [n]o / [a]lways: ");
                        let answer = lines.next_line().await.ok().flatten().unwrap_or_default();
                        let answer = answer.trim().to_ascii_lowercase();
                        let allow = matches!(answer.as_str(), "y" | "yes" | "a" | "always");
                        let command_json = json!({
                            "type": "approval",
                            "id": id,
                            "allow": allow,
                            "always": matches!(answer.as_str(), "a" | "always"),
                        });
                        let _ = input.write_all(format!("{command_json}\n").as_bytes()).await;
                        let _ = input.flush().await;
                    }
                    "turn_start" => {
                        ui.set_busy(true);
                        filter.reset();
                    }
                    "turn_done" => {
                        let rest = filter.finish();
                        if !rest.is_empty() {
                            chat.push_str(&rest);
                            ui.text(&rest);
                        }
                        chat.push('\n');
                        ui.set_busy(false);
                        ui.prompt();
                    }
                    "turn_result" => {
                        if let Some(reason) = event.get("reason").and_then(|v| v.as_str()) {
                            ui.line(&format!("[turn] {reason}"));
                        }
                        ui.prompt();
                    }
                    "step_error" => {
                        let message = event.get("message").and_then(|v| v.as_str()).unwrap_or("");
                        ui.line(&format!("[error] {message}"));
                        ui.prompt();
                    }
                    "notice" => {
                        let level = event.get("level").and_then(|v| v.as_str()).unwrap_or("info");
                        let text = event.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        // Startup chatter duplicates the banner and prompt; all
                        // other notices (command feedback, handoff, switches)
                        // must stay visible in the line-oriented CLI.
                        let startup_noise = level == "info"
                            && (text.starts_with("session cli-") || text.starts_with("ready — "));
                        if !startup_noise {
                            ui.line(&gray(&format!("[{level}] {text}")));
                            ui.prompt();
                        }
                    }
                    "epoch_compacted" => {
                        let epoch = event.get("epoch").and_then(|v| v.as_u64()).unwrap_or(0);
                        let reason = event.get("reason").and_then(|v| v.as_str()).unwrap_or("");
                        ui.line(&format!("[epoch {epoch}] compacted — {reason}"));
                        ui.prompt();
                    }
                    "queued" | "dequeued" => {
                        queue_items = event
                            .get("items")
                            .and_then(|v| v.as_array())
                            .into_iter()
                            .flatten()
                            .filter_map(|item| item.as_str().map(str::to_string))
                            .collect();
                        let count = event.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                        ui.line(&format!("[{kind}] {count} item(s)"));
                    }
                    "rolled_back" | "rewound_last" | "reverted_all" => {
                        let hash = event.get("hash").and_then(|v| v.as_str()).unwrap_or("");
                        if hash.is_empty() {
                            ui.line(&format!("[{kind}]"));
                        } else {
                            ui.line(&format!("[{kind}] {hash}"));
                        }
                        ui.prompt();
                    }
                    _ => {}
                }
            }
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                ui.prompt_shown = false;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    ui.prompt();
                    continue;
                }
                let command = if let Some(rest) = trimmed.strip_prefix('/') {
                    let (name, arg) = rest.split_once(' ').unwrap_or((rest, ""));
                    let arg = arg.trim();
                    match name {
                        "quit" | "exit" | "q" => json!({"type": "quit"}),
                        "cancel" | "esc" => json!({"type": "cancel"}),
                        "turbo" => {
                            let on = match arg {
                                "on" | "1" | "true" | "yes" => Some(true),
                                "off" | "0" | "false" | "no" => Some(false),
                                _ => None,
                            };
                            render_turbo = true;
                            json!({"type": "turbo", "on": on})
                        }
                        "models" | "providers" => {
                            if name == "providers" || arg.is_empty() {
                                render_providers = true;
                                json!({"type": "providers_list"})
                            } else {
                                json!({"type": "discover_models", "name": arg})
                            }
                        }
                        "model" => {
                            if arg.is_empty() {
                                ui.line(&format!(
                                    "model: {} · provider: {}",
                                    if current_model.is_empty() { "?" } else { &current_model },
                                    if current_provider.is_empty() { "?" } else { &current_provider },
                                ));
                                ui.prompt();
                                continue;
                            }
                            render_providers = true;
                            match arg.split_once('/') {
                                Some((provider, model)) => {
                                    json!({"type": "select_model", "provider": provider, "model": model})
                                }
                                None => json!({"type": "select_model", "model": arg}),
                            }
                        }
                        "provider" => {
                            if arg.is_empty() {
                                ui.line(&format!("provider: {current_provider}"));
                                ui.prompt();
                                continue;
                            }
                            render_providers = true;
                            json!({"type": "select_provider", "name": arg})
                        }
                        "provider-add" => match provider_command(false, arg) {
                            Ok(command) => {
                                render_providers = true;
                                command
                            }
                            Err(message) => {
                                ui.line(&format!("[error] {message}"));
                                ui.prompt();
                                continue;
                            }
                        },
                        "provider-update" => match provider_command(true, arg) {
                            Ok(command) => {
                                render_providers = true;
                                command
                            }
                            Err(message) => {
                                ui.line(&format!("[error] {message}"));
                                ui.prompt();
                                continue;
                            }
                        },
                        "sessions" => json!({"type": "list_sessions"}),
                        "resume" => {
                            if arg.is_empty() {
                                ui.line("usage: /resume <name> (see /sessions)");
                                ui.prompt();
                                continue;
                            }
                            json!({"type": "resume", "name": arg})
                        }
                        "reload" => json!({"type": "reload_config"}),
                        "new" | "clear" => {
                            chat.clear();
                            usage = (0, 0, 0, 0);
                            json!({"type": "prompt", "text": "/clear"})
                        }
                        "copy" => {
                            if arg == "code" {
                                match last_code_block(&chat) {
                                    Some(code) => json!({"type": "copy_text", "text": code}),
                                    None => {
                                        ui.line("[error] no code block in the chat yet");
                                        ui.prompt();
                                        continue;
                                    }
                                }
                            } else {
                                json!({"type": "copy"})
                            }
                        }
                        "stats" => {
                            ui.line(&format!(
                                "usage: in={} cached={} write={} out={}",
                                usage.0, usage.1, usage.2, usage.3
                            ));
                            ui.prompt();
                            continue;
                        }
                        "mcp" => {
                            ui.line(&render_mcp_servers(&mcp_servers));
                            ui.prompt();
                            continue;
                        }
                        "queue" => {
                            if queue_items.is_empty() {
                                ui.line("queue is empty");
                            } else {
                                ui.line("queued prompts:");
                                for (index, text) in queue_items.iter().enumerate() {
                                    ui.line(&format!("  {index}. {text}"));
                                }
                                ui.line("use /queue_remove <index> (or -1 for all) or /queue_pop");
                            }
                            ui.prompt();
                            continue;
                        }
                        "export" => {
                            let path = std::path::Path::new(&workspace)
                                .join(".trine")
                                .join("chat-export.md");
                            let body = chat_markdown(
                                &current_provider,
                                &current_mode,
                                &workspace,
                                &chat,
                            );
                            match std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")))
                                .and_then(|_| std::fs::write(&path, body))
                            {
                                Ok(()) => ui.line(&format!("[ui] chat exported -> {}", path.display())),
                                Err(error) => ui.line(&format!("[error] export: {error}")),
                            }
                            ui.prompt();
                            continue;
                        }
                        "summary" => {
                            show_summary = match arg {
                                "on" => true,
                                "off" => false,
                                _ => !show_summary,
                            };
                            filter.show = show_summary;
                            ui.line(&format!(
                                "[summary] {}",
                                if show_summary { "shown" } else { "hidden" }
                            ));
                            ui.prompt();
                            continue;
                        }
                        "help" | "h" | "?" => {
                            ui.line("commands:");
                            ui.line("  /models [/models <provider>]  providers & model discovery");
                            ui.line("  /providers                    list providers");
                            ui.line("  /model [<provider>/]<name>    show or switch model");
                            ui.line("  /provider [<name>]            show or switch provider");
                            ui.line("  /provider-add name=... base_url=... model=... [kind=...] [models=a,b] [api_key=...] [api_key_env=...]");
                            ui.line("  /provider-update name=... [base_url=...] [model=...] [models=a,b] [api_key=...] [api_key_env=...]");
                            ui.line("  /reload                       re-read config.toml providers");
                            ui.line("  /mode <stateless|auto>        execution mode");
                            ui.line("  /structured                   toggle structured plan/verify gate");
                            ui.line("  /epoch <n>                    auto epoch reset threshold percent");
                            ui.line("  /turbo [on|off]               toggle approvals off/on");
                            ui.line("  /plan                         toggle read-only plan mode");
                            ui.line("  /class [weak|medium|strong|frontier]  model capability class");
                            ui.line("  /oracle  /oracle-model [<name>]       oracle status / model");
                            ui.line("  /context                      context breakdown and usage");
                            ui.line("  /stats                        usage totals for this session");
                            ui.line("  /handoff  /compact            close the epoch / compact");
                            ui.line("  /undo  /redo  /checkpoints    git rollback and checkpoints");
                            ui.line("  /init                         create or refresh AGENTS.md");
                            ui.line("  /retry                        retry the last failed turn");
                            ui.line("  /queue  /queue_remove <i>  /queue_pop  manage queued prompts");
                            ui.line("  /sessions  /resume <name>     list and resume session transcripts");
                            ui.line("  /summary [on|off]             show or hide <summary> blocks");
                            ui.line("  /copy [code]  /export         clipboard / export .trine/chat-export.md");
                            ui.line("  /mcp                          MCP servers and their tools");
                            ui.line("  /new  /clear                  fresh session");
                            ui.line("  /cancel                       interrupts the running turn and rolls back");
                            ui.line("  /quit                         leave trine (ctrl+d also exits)");
                            ui.line("anything else is sent to the agent");
                            ui.prompt();
                            continue;
                        }
                        other if FORWARDED_COMMANDS.contains(&other) => {
                            json!({"type": "prompt", "text": trimmed})
                        }
                        _ => {
                            ui.line(&format!("unknown command /{name}; try /help"));
                            ui.prompt();
                            continue;
                        }
                    }
                } else {
                    chat.push_str(&format!("\n### user\n\n{line}\n\n"));
                    json!({"type": "prompt", "text": line})
                };
                if command["type"] == "quit" {
                    let _ = input.write_all(b"{\"type\":\"quit\"}\n").await;
                    break;
                }
                let _ = input.write_all(format!("{command}\n").as_bytes()).await;
                let _ = input.flush().await;
            }
        }
    }
    engine.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_filter_hides_or_shows_summary_blocks() {
        let mut hidden = SummaryFilter::new(false);
        assert_eq!(hidden.push("before <summary>secret"), "before ");
        assert_eq!(hidden.push(" text</summary> after"), " after");
        assert_eq!(hidden.finish(), "");

        let mut shown = SummaryFilter::new(true);
        let first = shown.push("before <summary>visible");
        assert_eq!(first, "before ");
        let second = shown.push(" summary</summary> after");
        assert!(second.contains("[summary] visible summary"), "{second:?}");
        assert!(second.contains(" after"), "{second:?}");

        // A tag split across chunks is buffered, not printed.
        let mut split = SummaryFilter::new(false);
        assert_eq!(split.push("a <sum"), "a ");
        assert_eq!(split.push("mary>b"), "");
        assert_eq!(split.push("c</summary>d"), "d");
        // An unclosed summary at the end is dropped (or shown when enabled).
        let mut open = SummaryFilter::new(false);
        assert_eq!(open.push("x <summary>tail"), "x ");
        assert_eq!(open.finish(), "");
        let mut open = SummaryFilter::new(true);
        assert_eq!(open.push("x <summary>tail"), "x ");
        assert_eq!(open.finish(), "[summary] tail\n");
        // trine_summary is equivalent.
        let mut alt = SummaryFilter::new(false);
        assert_eq!(alt.push("<trine_summary>gone</trine_summary>ok"), "ok");
        assert_eq!(tag_prefix_len("abc <tri"), "<tri".len());
        assert_eq!(tag_prefix_len("abc"), 0);
    }

    #[test]
    fn provider_add_and_update_commands_parse_key_values() {
        let add = provider_command(
            false,
            "name=local kind=openai-compat base_url=http://localhost:11434/v1 model=qwen2.5-coder models=qwen2.5-coder,llama3 api_key_env=LOCAL_KEY",
        )
        .unwrap();
        assert_eq!(add["type"], "add_provider");
        assert_eq!(add["name"], "local");
        assert_eq!(add["kind"], "openai-compat");
        assert_eq!(add["base_url"], "http://localhost:11434/v1");
        assert_eq!(add["model"], "qwen2.5-coder");
        assert_eq!(add["models"][1], "llama3");
        assert_eq!(add["api_key_env"], "LOCAL_KEY");

        assert!(provider_command(false, "name=only").is_err());
        assert!(provider_command(true, "name=local").is_err());
        let update = provider_command(true, "name=local base_url=http://x/v1 models=a,b").unwrap();
        assert_eq!(update["type"], "update_provider");
        assert_eq!(update["models"][0], "a");
    }

    #[test]
    fn sessions_history_context_and_mcp_renderers() {
        let sessions = render_sessions(&json!({
            "items": [{"name": "cli-1", "title": "fix parser", "messages": 4, "age_sec": 12}]
        }));
        assert!(sessions.contains("cli-1 · fix parser"), "{sessions}");
        assert!(sessions.contains("4 msg"), "{sessions}");
        assert_eq!(render_sessions(&json!({"items": []})), "sessions: none yet");

        let history = render_history(&json!({
            "name": "cli-1",
            "items": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "", "summary": "did it"}
            ]
        }));
        assert!(history.contains("[user] hello"), "{history}");
        assert!(history.contains("[assistant] did it"), "{history}");

        let context = render_context(&json!({"lines": ["mode: stateless", "usage: 0"]}));
        assert!(context.starts_with("◆ context"), "{context}");
        assert!(context.contains("  usage: 0"), "{context}");

        assert_eq!(render_mcp_servers(&[]), "mcp: no MCP servers configured");
        let mcp = render_mcp_servers(&[json!({
            "name": "fs", "status": "ready", "tools": 3, "resources": 1, "prompts": 0
        })]);
        assert!(mcp.contains("fs ready"), "{mcp}");
        assert!(mcp.contains("tools=3"), "{mcp}");
    }

    #[test]
    fn export_redacts_secrets_and_copy_finds_last_code_block() {
        let chat = "### user\n\napi_key = \"sk-abcdef1234567890\"\n\n```rust\nlet a = 1;\n```\n\n```rust\nlet b = 2;\n```\n";
        let exported = chat_markdown("local", "auto", "/tmp/ws", chat);
        assert!(!exported.contains("sk-abcdef1234567890"), "{exported}");
        assert!(exported.contains("[redacted]"), "{exported}");
        assert!(exported.contains("mode: auto"), "{exported}");
        assert_eq!(last_code_block(chat).as_deref(), Some("let b = 2;"));
        assert_eq!(last_code_block("no fences"), None);
    }

    #[test]
    fn logo_clearly_spells_trine() {
        let banner = banner();
        assert!(banner.contains("trine"), "{banner}");
        assert!(banner.contains("agentic coding harness"), "{banner}");
        assert!(banner.contains("classic CLI"), "{banner}");
        // The mark is a triangle (tri), not a second letter.
        assert!(banner.contains("/\\"), "{banner}");
        assert!(!banner.contains("ttrine"), "{banner}");
    }
}
