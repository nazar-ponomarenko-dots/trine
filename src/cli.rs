//! Classic CLI frontend: a plain line-oriented terminal REPL over the same
//! drive engine as the TUI.
//!
//! Deliberately minimal and classic: no alternate screen, no mouse handling,
//! no full-screen redraw. The model's thinking is never rendered; `<summary>`
//! blocks are shown by default (`--no-summary` or `/summary off` hides them).
//! Tools and approvals are one line each.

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
    let mut current_provider = String::new();
    let mut current_model = String::new();
    // The engine pushes the provider list on startup and after switches; only
    // echo it when the user asked (or a switch needs confirmation).
    let mut render_providers = false;
    let mut render_turbo = false;
    let mut show_summary = show_summary;
    let mut filter = SummaryFilter::new(show_summary);
    let mut ui = ClassicUi::default();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();

    loop {
        tokio::select! {
            event = events.recv() => {
                let Some(event) = event else { break };
                let kind = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match kind {
                    "text" => {
                        let text = event.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        let rendered = filter.push(text);
                        ui.text(&rendered);
                    }
                    // Thoughts are hidden entirely; only summaries may show.
                    "thinking" | "context" | "context_stats" | "ledger" | "usage"
                    | "profile" | "model_class" | "session" | "queue_popped"
                    | "mcp_status" => {}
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
                        print("[y]es / [n]o / [a]lways: ");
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
                        ui.text(&rest);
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
                        // Info blocks are noise in the classic CLI; warnings
                        // and errors still surface. Do not reprint the prompt
                        // for a suppressed block.
                        if level != "info" {
                            let text = event.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            ui.line(&format!("[{level}] {text}"));
                            ui.prompt();
                        }
                    }
                    "epoch_compacted" => {
                        let epoch = event.get("epoch").and_then(|v| v.as_u64()).unwrap_or(0);
                        ui.line(&format!("[epoch {epoch}] compacted"));
                        ui.prompt();
                    }
                    "queued" | "dequeued" => {
                        let count = event.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                        ui.line(&format!("[{kind}] {count} item(s)"));
                    }
                    "rolled_back" | "rewound_last" | "reverted_all" | "mode_changed" => {
                        ui.line(&format!("[{kind}]"));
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
                    match name {
                        "quit" | "exit" | "q" => json!({"type": "quit"}),
                        "cancel" | "esc" => json!({"type": "cancel"}),
                        "turbo" => {
                            render_turbo = true;
                            json!({"type": "turbo"})
                        }
                        "models" => {
                            let name = arg.trim();
                            if name.is_empty() {
                                render_providers = true;
                                json!({"type": "providers_list"})
                            } else {
                                json!({"type": "discover_models", "name": name})
                            }
                        }
                        "model" => {
                            let value = arg.trim();
                            if value.is_empty() {
                                ui.line(&format!(
                                    "model: {} · provider: {}",
                                    if current_model.is_empty() { "?" } else { &current_model },
                                    if current_provider.is_empty() { "?" } else { &current_provider },
                                ));
                                ui.prompt();
                                continue;
                            }
                            render_providers = true;
                            match value.split_once('/') {
                                Some((provider, model)) => {
                                    json!({"type": "select_model", "provider": provider, "model": model})
                                }
                                None => json!({"type": "select_model", "model": value}),
                            }
                        }
                        "provider" => {
                            let name = arg.trim();
                            if name.is_empty() {
                                ui.line(&format!("provider: {current_provider}"));
                                ui.prompt();
                                continue;
                            }
                            render_providers = true;
                            json!({"type": "select_provider", "name": name})
                        }
                        "summary" => {
                            show_summary = match arg.trim() {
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
                            ui.line("commands: /models [/models <provider>] /model [<provider>/]<name>");
                            ui.line("          /provider [<name>] /turbo /summary [on|off] /cancel /quit");
                            ui.line("anything else is sent to the agent; ctrl+d exits");
                            ui.prompt();
                            continue;
                        }
                        _ => {
                            ui.line(&format!("unknown command /{name}; try /help"));
                            ui.prompt();
                            continue;
                        }
                    }
                } else {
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
