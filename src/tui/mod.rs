pub mod commands;
pub mod sink;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cursive::event::{Event, Key};
use cursive::traits::{Nameable, Resizable};
use cursive::utils::markup::StyledString;
use cursive::views::{LinearLayout, NamedView, OnEventView, ScrollView, TextArea, TextView};
use cursive::{Cursive, CursiveExt};
use tokio::sync::mpsc;

use crate::core::events::EventSink;
use crate::core::transcript::JsonlTranscript;
use crate::providers::{FallbackPool, LlmProvider, build_provider_with_key};
use crate::tools::dispatcher::ToolRegistry;

use self::commands::{SlashCommand, UiMode};
use self::sink::{
    CHAT_SCROLL, CHAT_VIEW, CursiveEventSink, INSPECTOR_VIEW, LineStyle, STATUS_VIEW, StatusState,
    UiNotice, chat_line, render_status,
};

pub const THEME_TOML: &str = include_str!("theme.toml");

#[derive(Debug, Clone)]
pub enum UiCommand {
    Prompt(String),
    Cancel,
    Quit,
}

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error("cannot build provider `{provider}`: {message}")]
    Provider { provider: String, message: String },
    #[error("workspace is not a directory: {0}")]
    Workspace(String),
    #[error("cannot open transcript: {0}")]
    Transcript(String),
}

#[derive(Debug, Clone)]
pub struct TuiOptions {
    pub mode: UiMode,
    pub structured: bool,
    pub schemaless: bool,
    pub provider: String,
    pub model: String,
    pub workspace: PathBuf,
    pub auto_approve: bool,
    pub max_steps: usize,
    pub hashline_legacy: bool,
}

#[derive(Debug, Default)]
pub struct PreviewChat {
    pub lines: Vec<(String, LineStyle)>,
}

pub struct Panels {
    pub status: NamedView<TextView>,
    pub chat: NamedView<TextView>,
    pub inspector: NamedView<TextView>,
}

impl Panels {
    pub fn status_text(&mut self) -> String {
        self.status.get_mut().get_content().source().to_string()
    }

    pub fn chat_text(&mut self) -> String {
        self.chat.get_mut().get_content().source().to_string()
    }

    pub fn inspector_text(&mut self) -> String {
        self.inspector.get_mut().get_content().source().to_string()
    }
}

pub fn build_panels(options: &TuiOptions, preview: &PreviewChat, status: &StatusState) -> Panels {
    let mut chat = StyledString::new();
    for (text, style) in &preview.lines {
        chat.append(chat_line(text, *style));
    }
    let chat = TextView::new(chat).with_name(CHAT_VIEW);
    let status = TextView::new(render_status(status)).with_name(STATUS_VIEW);
    let inspector = TextView::new(format!(
        "GOAL\n{}\n\nphase: idle\n\nTOUCHED\n—\n\nVERIFY\nnot run\n\nFAILED\n—\n",
        options.workspace.display()
    ))
    .with_name(INSPECTOR_VIEW);
    Panels {
        status,
        chat,
        inspector,
    }
}

pub fn run_tui(options: TuiOptions, primary: Arc<dyn LlmProvider>) -> Result<(), TuiError> {
    run_tui_with_fallbacks(options, primary, Vec::new())
}

pub fn run_tui_with_fallbacks(
    options: TuiOptions,
    primary: Arc<dyn LlmProvider>,
    fallbacks: Vec<Arc<dyn LlmProvider>>,
) -> Result<(), TuiError> {
    if !options.workspace.is_dir() {
        return Err(TuiError::Workspace(options.workspace.display().to_string()));
    }
    let (tx, rx) = mpsc::unbounded_channel::<UiCommand>();
    let cancel = Arc::new(AtomicBool::new(false));

    let mut siv = Cursive::new();
    let mut theme = cursive::theme::load_toml(THEME_TOML).unwrap_or_default();
    theme.shadow = false;
    siv.set_theme(theme);
    siv.set_window_title("trine");

    let cb_sink: cursive::CbSink = siv.cb_sink().clone();
    let sink = Arc::new(CursiveEventSink::new(cb_sink));
    sink.set_mode(options.mode.as_str());

    spawn_engine(
        options.clone(),
        primary,
        fallbacks,
        sink.clone(),
        tx.clone(),
        rx,
        cancel.clone(),
    );

    let panels = build_panels(&options, &PreviewChat::default(), &StatusState::default());

    let chat = ScrollView::new(panels.chat)
        .scroll_strategy(cursive::view::ScrollStrategy::StickToBottom)
        .with_name(CHAT_SCROLL);
    let status = panels.status;
    let ledger = ScrollView::new(panels.inspector)
        .scroll_strategy(cursive::view::ScrollStrategy::KeepRow)
        .with_name("trine-ledger-scroll");

    let input = TextArea::new()
        .min_height(3)
        .full_width()
        .with_name("trine-input");
    let submit_tx = tx.clone();
    let cancel_tx = tx.clone();
    let cancel_key = cancel.clone();
    let cancel2_tx = cancel_tx.clone();
    let cancel2_key = cancel_key.clone();
    let quit_tx = tx.clone();
    let copy_sink = sink.clone();
    let input_view = OnEventView::new(input)
        .on_pre_event(Event::CtrlChar('j'), |siv| {
            if let Some(mut area) = siv.find_name::<TextArea>("trine-input") {
                insert_newline(&mut area);
            }
        })
        .on_pre_event(Event::Alt(Key::Enter), |siv| {
            if let Some(mut area) = siv.find_name::<TextArea>("trine-input") {
                insert_newline(&mut area);
            }
        })
        .on_pre_event(Event::Key(Key::Enter), move |siv| {
            let Some(mut area) = siv.find_name::<TextArea>("trine-input") else {
                return;
            };
            let text = area.get_content().to_string();
            let text = text.trim_end().to_string();
            if text.trim().is_empty() {
                area.set_content("");
                return;
            }
            let command = commands::parse(&text);
            area.set_content("");
            dispatch_slash(siv, command, &submit_tx);
        })
        .on_pre_event(Event::Key(Key::Esc), move |siv| {
            cancel_key.store(true, Ordering::SeqCst);
            let _ = cancel_tx.send(UiCommand::Cancel);
            if let Some(mut area) = siv.find_name::<TextArea>("trine-input") {
                area.set_content("");
            }
        })
        .on_pre_event(Event::CtrlChar('c'), move |_siv| {
            cancel2_key.store(true, Ordering::SeqCst);
            let _ = cancel2_tx.send(UiCommand::Cancel);
        })
        .on_pre_event(Event::CtrlChar('y'), move |_siv| {
            let copied = copy_sink
                .last_answer
                .lock()
                .map(|answer| answer.clone())
                .unwrap_or_default();
            if copied.is_empty() {
                copy_sink.notice(UiNotice::Info("nothing to copy — no reply yet".to_string()));
            } else if crate::oracle::copy_to_clipboard(&copied) {
                copy_sink.notice(UiNotice::Info(format!(
                    "copied {} bytes to clipboard",
                    copied.len()
                )));
            } else {
                copy_sink.notice(UiNotice::Error(
                    "no clipboard utility found (wl-copy/xclip/pbcopy)".to_string(),
                ));
            }
        })
        .on_pre_event(Event::CtrlChar('q'), move |siv| {
            let _ = quit_tx.send(UiCommand::Quit);
            siv.quit();
        });

    let hint = TextView::new(chat_line(
        " enter send · alt+enter newline · esc cancel · ctrl+y copy · ctrl+q quit · /help",
        LineStyle::Thinking,
    ));

    let layout = LinearLayout::vertical()
        .child(status.full_width())
        .child(
            LinearLayout::horizontal()
                .child(chat.full_height())
                .weight(1)
                .child(ledger.full_height().max_width(48)),
        )
        .weight(1)
        .child(input_view)
        .child(hint.full_width());

    siv.add_fullscreen_layer(layout);
    let _ = siv.focus_name("trine-input");
    sink.notice(sink::UiNotice::Info(format!(
        "ready — provider {} · model {} · workspace {} · type /help for commands",
        options.provider,
        options.model,
        options.workspace.display()
    )));
    siv.set_fps(20);
    siv.run();
    sink.mark_closed();
    Ok(())
}

fn dispatch_slash(siv: &mut Cursive, command: SlashCommand, tx: &mpsc::UnboundedSender<UiCommand>) {
    let mut area = match siv.find_name::<TextArea>("trine-input") {
        Some(area) => area,
        None => return,
    };
    match command {
        SlashCommand::Message(text) => {
            let _ = tx.send(UiCommand::Prompt(text));
        }
        SlashCommand::Mode(mode) => {
            let _ = tx.send(UiCommand::Prompt(format!("/mode {}", mode.as_str())));
        }
        SlashCommand::ToggleStructured => {
            let _ = tx.send(UiCommand::Prompt("/structured".to_string()));
        }
        SlashCommand::Model { provider, model } => {
            let target = match provider {
                Some(provider) => format!("{provider}/{model}"),
                None => model,
            };
            let _ = tx.send(UiCommand::Prompt(format!("/model {target}")));
        }
        SlashCommand::SelectModel => {
            area.set_content("");
        }
        SlashCommand::Undo => {
            let _ = tx.send(UiCommand::Prompt("/undo".to_string()));
        }
        SlashCommand::Clear => {
            let _ = tx.send(UiCommand::Prompt("/clear".to_string()));
        }
        SlashCommand::Help => {
            let help = chat_line(
                "[ui] /mode <basic|stateless|hybrid> · /structured · /model <provider/model>\n\
                 [ui] /undo · /clear · /help · /quit\n\
                 [ui] keys: Enter send · Alt+Enter newline · Esc/Ctrl+C cancel · Ctrl+Y copy · Ctrl+Q quit\n",
                LineStyle::Notice,
            );
            sink::append_chat(siv, help);
        }
        SlashCommand::Quit => siv.quit(),
        SlashCommand::Invalid(reason) => {
            let _ = tx.send(UiCommand::Prompt(format!("/invalid {reason}")));
        }
    }
}

fn insert_newline(area: &mut TextArea) {
    let cursor = area.cursor().min(area.get_content().len());
    let mut text = area.get_content().to_string();
    text.insert(cursor, '\n');
    area.set_content(text);
    area.set_cursor(cursor + 1);
}

fn spawn_engine(
    options: TuiOptions,
    primary: Arc<dyn LlmProvider>,
    fallbacks: Vec<Arc<dyn LlmProvider>>,
    sink: Arc<CursiveEventSink>,
    tx: mpsc::UnboundedSender<UiCommand>,
    rx: mpsc::UnboundedReceiver<UiCommand>,
    cancel: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                sink.notice(sink::UiNotice::Error(format!("tokio runtime: {error}")));
                return;
            }
        };
        runtime.block_on(async move {
            let _tx = tx;
            let provider: Arc<dyn LlmProvider> = if fallbacks.is_empty() {
                primary
            } else {
                let mut providers: Vec<Arc<dyn LlmProvider>> = vec![primary];
                providers.extend(fallbacks);
                let pool = FallbackPool::new(providers);
                pool.attach_sink(sink.clone());
                Arc::new(pool)
            };
            run_engine_loop(&options, provider, sink, rx, cancel).await;
        });
    });
}

async fn run_engine_loop(
    options: &TuiOptions,
    provider: Arc<dyn LlmProvider>,
    sink: Arc<CursiveEventSink>,
    mut rx: mpsc::UnboundedReceiver<UiCommand>,
    cancel: Arc<AtomicBool>,
) {
    let mut mode = options.mode;
    let mut structured = options.structured;
    let mut model = options.model.clone();
    while let Some(command) = rx.recv().await {
        match command {
            UiCommand::Quit => return,
            UiCommand::Cancel => sink.notice(sink::UiNotice::Info("turn cancelled".into())),
            UiCommand::Prompt(text) => {
                if let Some((kind, arg)) = text
                    .strip_prefix('/')
                    .map(|rest| rest.split_once(' ').unwrap_or((rest.trim(), "")))
                {
                    match (kind, arg) {
                        ("mode", value) => {
                            if let Some(next) = UiMode::parse(value) {
                                mode = next;
                                sink.set_mode(mode.as_str());
                                sink.notice(sink::UiNotice::Info(format!(
                                    "mode -> {}",
                                    mode.as_str()
                                )));
                            }
                        }
                        ("structured", _) => {
                            structured = !structured;
                            sink.notice(sink::UiNotice::Info(format!(
                                "structured -> {structured}"
                            )));
                        }
                        ("model", value) if !value.is_empty() => {
                            let value = value.split('/').next_back().unwrap_or(value);
                            model = value.to_string();
                            sink.notice(sink::UiNotice::Info(format!("model -> {model}")));
                        }
                        ("undo", _) => {
                            sink.notice(sink::UiNotice::Info(
                                "nothing to undo in this session".into(),
                            ));
                        }
                        ("clear", _) => {
                            sink.notice(sink::UiNotice::Info("session cleared".into()));
                        }
                        ("invalid", reason) => sink.notice(sink::UiNotice::Error(reason.into())),
                        _ => {}
                    }
                    continue;
                }
                cancel.store(false, Ordering::SeqCst);
                sink.notice(sink::UiNotice::Info(format!(
                    "running in {} mode…",
                    mode.as_str()
                )));
                let result =
                    run_one_turn(options, &mode, structured, &model, &provider, &sink, &text).await;
                if let Err(error) = result {
                    sink.notice(sink::UiNotice::Error(error));
                }
            }
        }
    }
}

async fn run_one_turn(
    options: &TuiOptions,
    mode: &UiMode,
    structured: bool,
    model: &str,
    provider: &Arc<dyn LlmProvider>,
    sink: &Arc<CursiveEventSink>,
    prompt: &str,
) -> Result<(), String> {
    let sessions_dir = crate::core::config::data_dir().join("sessions");
    let session_id = format!("tui-{}", now_millis());
    let mut transcript = JsonlTranscript::new(&session_id, &sessions_dir)
        .map_err(|e| TuiError::Transcript(e.to_string()).to_string())?;
    let mut registry = ToolRegistry::new(&options.workspace);
    registry.set_hashline_legacy(options.hashline_legacy);
    registry.set_session(&session_id);
    let sink_ref: &dyn EventSink = sink.as_ref();
    match mode {
        UiMode::Basic => {
            let config = crate::modes::loop_basic::BasicLoopConfig {
                model: model.to_string(),
                workspace_root: options.workspace.clone(),
                max_steps: options.max_steps.max(1),
                system_prompt: Some(crate::modes::loop_basic::default_system_prompt_with(
                    &options.workspace,
                    options.hashline_legacy,
                )),
                temperature: None,
                num_ctx: None,
            };
            crate::modes::loop_basic::run_basic_loop(
                provider.as_ref(),
                &registry,
                sink_ref,
                &mut transcript,
                &config,
                prompt,
            )
            .await
            .map_err(|e| e.to_string())
        }
        UiMode::Stateless => {
            let mut config =
                crate::modes::stateless::StatelessConfig::new(model, &options.workspace);
            config.max_steps = options.max_steps.max(1);
            config.schemaless = options.schemaless;
            config.structured = structured;
            config.system_prompt = Some(crate::modes::stateless::stateless_header_from_with(
                crate::modes::loop_basic::default_system_prompt_with(
                    &options.workspace,
                    options.hashline_legacy,
                ),
                options.schemaless,
                options.hashline_legacy,
            ));
            crate::modes::stateless::run_stateless_loop(
                provider.as_ref(),
                &registry,
                sink_ref,
                &mut transcript,
                &config,
                prompt,
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
        }
        UiMode::Hybrid => {
            let mut config = crate::modes::hybrid::HybridConfig::new(model, &options.workspace)
                .with_max_steps(options.max_steps.max(1));
            config.system_prompt = Some(crate::modes::hybrid::default_hybrid_header_with(
                &options.workspace,
                options.hashline_legacy,
            ));
            crate::modes::hybrid::run_hybrid_loop(
                provider.as_ref(),
                &registry,
                sink_ref,
                &mut transcript,
                &config,
                prompt,
                &mut None,
            )
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
        }
    }
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn provider_for(
    provider: &str,
    cfg: &crate::core::config::ProviderConfig,
) -> Result<Arc<dyn LlmProvider>, TuiError> {
    build_provider_with_key(provider, cfg, None).map_err(|message| TuiError::Provider {
        provider: provider.to_string(),
        message,
    })
}

#[cfg(all(test, feature = "tui"))]
mod tests {
    use self::sink::{has_raw_ansi, render_ledger};
    use super::*;

    #[test]
    fn test_theme_toml_parses_cleanly() {
        let theme = cursive::theme::load_toml(THEME_TOML).expect("theme.toml must parse");
        assert!(!theme.shadow, "flat theme must not draw shadows");
        use cursive::style::{BaseColor, Color, PaletteColor};
        let background = theme.palette[PaletteColor::Background];
        let view = theme.palette[PaletteColor::View];
        assert_eq!(background, Color::Rgb(20, 22, 27), "#14161b charcoal");
        assert_eq!(view, Color::Rgb(27, 31, 39), "#1b1f27 panels");
        assert_ne!(background, Color::Dark(BaseColor::Blue));
        assert_ne!(view, Color::TerminalDefault);
    }

    #[test]
    fn test_event_to_styled_formatting() {
        let cases = [
            ("visible answer", LineStyle::Answer),
            ("internal reasoning", LineStyle::Thinking),
            ("[tool c1] read ok: foo.txt", LineStyle::Success),
            ("[provider] a -> b (429)", LineStyle::Warning),
            ("[step error] boom", LineStyle::Error),
        ];
        for (text, style) in cases {
            let styled = chat_line(text, style);
            let rendered = styled.source().to_string();
            assert_eq!(rendered, text);
            assert!(
                !has_raw_ansi(&rendered),
                "raw ANSI leaked into {rendered:?}"
            );
        }
        let thinking = format!("{:?}", chat_line("x", LineStyle::Thinking));
        let answer = format!("{:?}", chat_line("x", LineStyle::Answer));
        assert_ne!(thinking, answer);
    }

    #[test]
    fn status_and_inspector_are_plain_styled_strings() {
        let mut status = StatusState::default();
        status.set_mode("hybrid".into());
        status.set_route("claude".into());
        status.add_usage(678, 0, 45);
        status.add_usage(1351, 0, 66);
        let rendered = render_status(&status).source().to_string();
        assert!(rendered.contains("hybrid"), "{rendered}");
        assert!(rendered.contains("claude"), "{rendered}");
        assert!(rendered.contains("total in=2029"), "{rendered}");
        assert!(!has_raw_ansi(&rendered));

        let mut ledger = crate::core::ledger::StateLedger::new("t", "fix the typo");
        ledger.record_touched_file("foo.txt", "edited");
        ledger.record_failed_attempt(2, "edited wrong line", "E0425");
        ledger.set_verification(crate::core::ledger::VerifyStatus::Failed, "cargo test");
        let ledger_text = render_ledger(&ledger).source().to_string();
        assert!(ledger_text.contains("fix the typo"), "{ledger_text}");
        assert!(ledger_text.contains("foo.txt"), "{ledger_text}");
        assert!(ledger_text.contains("failed"), "{ledger_text}");
        assert!(!has_raw_ansi(&ledger_text));
    }

    #[test]
    fn panels_are_built_without_a_terminal() {
        let options = TuiOptions {
            mode: UiMode::Stateless,
            structured: true,
            schemaless: false,
            provider: "default".to_string(),
            model: "mock-model".to_string(),
            workspace: std::env::temp_dir(),
            auto_approve: true,
            max_steps: 4,
            hashline_legacy: false,
        };
        let mut preview = PreviewChat::default();
        preview
            .lines
            .push(("[session] ready".to_string(), LineStyle::Notice));
        let mut panels = build_panels(&options, &preview, &StatusState::default());
        assert!(!panels.status_text().contains('\u{1b}'));
        assert!(panels.chat_text().contains("[session] ready"));
        assert!(panels.inspector_text().contains("GOAL"));
        assert!(!panels.inspector_text().contains('\u{1b}'));
    }
}
