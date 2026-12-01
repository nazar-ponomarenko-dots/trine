use cursive::CbSink;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cursive::Cursive;
use cursive::style::{Color, Style as CursiveStyle};
use cursive::traits::Resizable;
use cursive::utils::markup::StyledString;
use cursive::view::ScrollStrategy;
use cursive::views::{Dialog, ResizedView, ScrollView, TextView};
use tokio::sync::oneshot;

use crate::core::events::{AgentEvent, EventSink};
use crate::core::ledger::{PlanStatus, StateLedger, VerifyStatus};

pub const CHAT_VIEW: &str = "trine-chat";
pub const CHAT_SCROLL: &str = "trine-chat-scroll";
pub const STATUS_VIEW: &str = "trine-status";
pub const INSPECTOR_VIEW: &str = "trine-inspector";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiNotice {
    Info(String),
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineStyle {
    Answer,
    Thinking,
    Tool,
    Success,
    Error,
    Warning,
    Notice,
    Usage,
}

impl LineStyle {
    pub fn color(self) -> Color {
        match self {
            LineStyle::Answer => Color::TerminalDefault,
            LineStyle::Thinking => Color::Rgb(163, 168, 185),
            LineStyle::Tool => Color::Rgb(125, 155, 240),
            LineStyle::Success => Color::Rgb(95, 224, 196),
            LineStyle::Error => Color::Rgb(239, 143, 118),
            LineStyle::Warning => Color::Rgb(215, 221, 138),
            LineStyle::Notice => Color::Rgb(158, 163, 184),
            LineStyle::Usage => Color::Rgb(189, 147, 232),
        }
    }

    fn style(self) -> CursiveStyle {
        let mut style = CursiveStyle::none();
        style.color = cursive::style::ColorStyle::front(self.color());
        if self == LineStyle::Thinking {
            use cursive::style::Effect;
            style.effects.insert(Effect::Italic);
        }
        style
    }
}

pub fn chat_line(text: &str, style: LineStyle) -> StyledString {
    StyledString::styled(text.to_string(), style.style())
}

#[derive(Debug, Default, Clone)]
pub struct StatusState {
    route: String,
    mode: String,
    uncached_in: u64,
    cached_in: u64,
    output: u64,
}

impl StatusState {
    pub fn set_route(&mut self, route: String) {
        self.route = route;
    }

    pub fn set_mode(&mut self, mode: String) {
        self.mode = mode;
    }

    pub fn add_usage(&mut self, uncached_in: u64, cached_in: u64, output: u64) {
        self.uncached_in = self.uncached_in.saturating_add(uncached_in);
        self.cached_in = self.cached_in.saturating_add(cached_in);
        self.output = self.output.saturating_add(output);
    }

    pub fn totals(&self) -> (u64, u64, u64) {
        (self.uncached_in, self.cached_in, self.output)
    }
}

pub fn render_status(state: &StatusState) -> StyledString {
    let mut out = StyledString::new();
    if !state.mode.is_empty() {
        out.append(chat_line(&format!(" {} ", state.mode), LineStyle::Success));
        out.append(chat_line("│", LineStyle::Thinking));
    }
    if !state.route.is_empty() {
        out.append(chat_line(&format!(" {} ", state.route), LineStyle::Tool));
    }
    out.append(chat_line(
        &format!(
            "│ [step +{}/+{} | total in={} cached={} out={}]",
            state.uncached_in, state.output, state.uncached_in, state.cached_in, state.output
        ),
        LineStyle::Usage,
    ));
    out
}

pub fn has_raw_ansi(text: &str) -> bool {
    text.contains('\u{1b}')
}

pub fn render_ledger(ledger: &StateLedger) -> StyledString {
    let mut out = StyledString::new();
    out.append(chat_line("GOAL\n", LineStyle::Usage));
    out.append(chat_line(
        &format!("{}\n\n", ledger.goal.trim()),
        LineStyle::Answer,
    ));
    if !ledger.current_phase.trim().is_empty() {
        out.append(chat_line(
            &format!("phase: {}\n\n", ledger.current_phase.trim()),
            LineStyle::Thinking,
        ));
    }
    if let Some(active) = ledger
        .plan
        .iter()
        .find(|item| item.status == PlanStatus::Active)
    {
        out.append(chat_line("ACTIVE STEP\n", LineStyle::Usage));
        out.append(chat_line(
            &format!("{}. {}\n\n", active.step, active.description.trim()),
            LineStyle::Success,
        ));
    }
    out.append(chat_line("TOUCHED\n", LineStyle::Usage));
    if ledger.touched_files.is_empty() {
        out.append(chat_line("—\n\n", LineStyle::Thinking));
    } else {
        for note in &ledger.touched_files {
            out.append(chat_line(
                &format!("• {}\n", note.path.trim()),
                LineStyle::Tool,
            ));
        }
        out.append(chat_line("\n", LineStyle::Tool));
    }
    out.append(chat_line("VERIFY\n", LineStyle::Usage));
    let verify_style = match ledger.verification_status {
        VerifyStatus::Passed => LineStyle::Success,
        VerifyStatus::Failed => LineStyle::Error,
        VerifyStatus::NotRun => LineStyle::Thinking,
    };
    let command = ledger
        .verification_command
        .as_deref()
        .map(|command| format!(" (`{command}`)"))
        .unwrap_or_default();
    out.append(chat_line(
        &format!("{}{command}\n\n", ledger.verification_status.as_str()),
        verify_style,
    ));
    out.append(chat_line("FAILED\n", LineStyle::Usage));
    if ledger.failed_attempts.is_empty() {
        out.append(chat_line("—\n", LineStyle::Thinking));
    } else {
        for attempt in &ledger.failed_attempts {
            out.append(chat_line(
                &format!("• {}\n", attempt.summary.trim()),
                LineStyle::Error,
            ));
        }
    }
    out
}

pub struct CursiveEventSink {
    cb_sink: CbSink,
    closed: Arc<AtomicBool>,
    pub last_answer: Arc<Mutex<String>>,
    answer_committed: Arc<AtomicBool>,
    pub status: Arc<Mutex<StatusState>>,
}

impl CursiveEventSink {
    pub fn new(cb_sink: CbSink) -> Self {
        Self {
            cb_sink,
            closed: Arc::new(AtomicBool::new(false)),
            last_answer: Arc::new(Mutex::new(String::new())),
            answer_committed: Arc::new(AtomicBool::new(false)),
            status: Arc::new(Mutex::new(StatusState::default())),
        }
    }

    fn post<F>(&self, callback: F)
    where
        F: FnOnce(&mut Cursive) + Send + 'static,
    {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        if self.cb_sink.send(Box::new(callback)).is_err() {
            self.closed.store(true, Ordering::Relaxed);
        }
    }

    pub fn mark_closed(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    pub fn notice(&self, notice: UiNotice) {
        let line = match notice {
            UiNotice::Info(text) => chat_line(&format!("[ui] {text}\n"), LineStyle::Notice),
            UiNotice::Error(text) => chat_line(&format!("[error] {text}\n"), LineStyle::Error),
        };
        self.post(move |siv| append_chat(siv, line));
    }

    pub fn set_mode(&self, mode: &str) {
        let status = {
            let mut state = self.status.lock().unwrap_or_else(|e| e.into_inner());
            state.set_mode(mode.to_string());
            render_status(&state)
        };
        self.post(move |siv| set_status(siv, status));
    }

    fn update_status<F: FnOnce(&mut StatusState)>(&self, update: F) {
        let status = {
            let mut state = self.status.lock().unwrap_or_else(|e| e.into_inner());
            update(&mut state);
            render_status(&state)
        };
        self.post(move |siv| set_status(siv, status));
    }
}

fn set_status(siv: &mut Cursive, status: StyledString) {
    if let Some(mut view) = siv.find_name::<TextView>(STATUS_VIEW) {
        view.set_content(status);
    }
}

pub fn append_chat(siv: &mut Cursive, line: StyledString) {
    if let Some(mut view) = siv.find_name::<TextView>(CHAT_VIEW) {
        view.append(line);
    }
    if let Some(mut view) = siv.find_name::<ScrollView<TextView>>(CHAT_SCROLL) {
        view.set_scroll_strategy(ScrollStrategy::StickToBottom);
    }
}

impl EventSink for CursiveEventSink {
    fn emit(&self, event: AgentEvent) {
        match event {
            AgentEvent::ApprovalRequired { id, command, reply } => {
                self.approval(id, command, reply);
            }
            AgentEvent::LedgerUpdated(ledger) => {
                let text = render_ledger(&ledger);
                self.post(move |siv| {
                    if let Some(mut view) = siv.find_name::<TextView>(INSPECTOR_VIEW) {
                        view.set_content(text);
                    }
                });
            }
            AgentEvent::UsageUpdated {
                uncached_in,
                cached_in,
                output,
            } => self.update_status(|state| state.add_usage(uncached_in, cached_in, output)),
            AgentEvent::SessionStarted { mode, model, .. } => {
                self.update_status(|state| {
                    state.set_mode(mode.clone());
                    state.set_route(model.clone());
                });
                let line = chat_line(
                    &format!("[session] mode={mode} model={model}\n"),
                    LineStyle::Notice,
                );
                self.post(move |siv| append_chat(siv, line));
            }
            AgentEvent::ProviderSwitched { from, to, reason } => {
                self.update_status(|state| state.set_route(to.clone()));
                let line = chat_line(
                    &format!("[provider] {from} -> {to} ({reason})\n"),
                    LineStyle::Warning,
                );
                self.post(move |siv| append_chat(siv, line));
            }
            AgentEvent::TextDelta(text) => {
                if self.answer_committed.swap(false, Ordering::SeqCst)
                    && let Ok(mut answer) = self.last_answer.lock()
                {
                    answer.clear();
                }
                if let Ok(mut answer) = self.last_answer.lock() {
                    answer.push_str(&text);
                }
                let line = chat_line(&text, LineStyle::Answer);
                self.post(move |siv| append_chat(siv, line));
            }
            AgentEvent::ThinkingDelta(text) => {
                let line = chat_line(&text, LineStyle::Thinking);
                self.post(move |siv| append_chat(siv, line));
            }
            AgentEvent::ToolStarted {
                call_id,
                name,
                summary,
            } => {
                let line = chat_line(
                    &format!("[tool {call_id}] {name} … {summary}\n"),
                    LineStyle::Tool,
                );
                self.post(move |siv| append_chat(siv, line));
            }
            AgentEvent::ToolFinished {
                call_id,
                name,
                is_error,
                preview,
            } => {
                let status = if is_error { "error" } else { "ok" };
                let style = if is_error {
                    LineStyle::Error
                } else {
                    LineStyle::Success
                };
                let line = chat_line(
                    &format!("[tool {call_id}] {name} {status}: {preview}\n"),
                    style,
                );
                self.post(move |siv| append_chat(siv, line));
            }
            AgentEvent::FileChanged { .. } | AgentEvent::TodosUpdated { .. } => {}
            AgentEvent::StepError { message } => {
                let line = chat_line(&format!("[step error] {message}\n"), LineStyle::Error);
                self.post(move |siv| append_chat(siv, line));
            }
            AgentEvent::EpochCompacted { epoch, reason } => {
                let line = chat_line(
                    &format!("[epoch {epoch}] compacted ({reason})\n"),
                    LineStyle::Notice,
                );
                self.post(move |siv| append_chat(siv, line));
            }
            AgentEvent::StepCompleted => (),
            AgentEvent::TurnFinished => {
                self.answer_committed.store(true, Ordering::SeqCst);
                let line = chat_line("[turn finished]\n", LineStyle::Notice);
                self.post(move |siv| append_chat(siv, line));
            }
        }
    }
}

impl CursiveEventSink {
    fn approval(&self, id: String, command: String, reply: oneshot::Sender<bool>) {
        let slot = Arc::new(Mutex::new(Some(reply)));
        let allow_slot = slot.clone();
        let deny_slot = slot.clone();
        let sent = Arc::new(AtomicBool::new(false));
        let sent_allow = sent.clone();
        let sent_deny = sent.clone();
        let body: ResizedView<TextView> = TextView::new(chat_line(
            &format!("Command requested (id {id}):\n\n{command}\n"),
            LineStyle::Answer,
        ))
        .fixed_width(80);
        let dialog = Dialog::around(body)
            .title("Approval required")
            .button("Allow", move |siv| {
                if !sent_allow.swap(true, Ordering::SeqCst)
                    && let Some(tx) = allow_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    let _ = tx.send(true);
                }
                siv.pop_layer();
            })
            .button("Deny", move |siv| {
                if !sent_deny.swap(true, Ordering::SeqCst)
                    && let Some(tx) = deny_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    let _ = tx.send(false);
                }
                siv.pop_layer();
            });
        let dialog = dialog.title_position(cursive::align::HAlign::Left);
        self.post(move |siv| siv.add_layer(dialog));
        let closed = self.closed.clone();
        let watcher_slot = slot;
        let watcher_sent = sent;
        std::thread::spawn(move || {
            while !closed.load(Ordering::Relaxed) {
                if watcher_sent.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            if !watcher_sent.swap(true, Ordering::SeqCst)
                && let Some(tx) = watcher_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
            {
                let _ = tx.send(false);
            }
        });
    }
}
