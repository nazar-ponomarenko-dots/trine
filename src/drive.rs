use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::core::config::{Config, ProviderConfig};
use crate::core::events::{AgentEvent, EventSink};
use crate::core::ledger::StateLedger;
use crate::core::model_profiles::ModelClass;
use crate::core::preferences::{PreferenceMode, Preferences};
use crate::core::transcript::{JsonlTranscript, truncate_before_last_user};
use crate::core::types::ProviderKind;
use crate::modes::stateless::{
    StatelessMemory, StatelessPolicySignals, run_stateless_loop_with_memory,
    stateless_profile_policy,
};
use crate::providers::{FallbackPool, LlmProvider, build_provider_with_key};
use crate::tools::dispatcher::ToolRegistry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveMode {
    Basic,
    Stateless,
    Hybrid,
    Auto,
}

impl DriveMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "basic" => Some(Self::Basic),
            "stateless" => Some(Self::Stateless),
            "hybrid" => Some(Self::Hybrid),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Stateless => "stateless",
            Self::Hybrid => "hybrid",
            Self::Auto => "auto",
        }
    }

    pub fn is_hybrid_family(self) -> bool {
        matches!(self, Self::Hybrid | Self::Auto)
    }
}

#[derive(Debug, Clone)]
pub struct DriveOptions {
    pub mode: DriveMode,
    pub structured: bool,
    pub schemaless: bool,
    pub turbo: bool,
    pub epoch_percent: Option<u8>,
    pub hashline_legacy: bool,
    pub provider: String,
    pub model: String,
    pub workspace: PathBuf,
    pub max_steps: usize,
    pub provider_config: ProviderConfig,
    /// Shared oracle client (bridge or relay), if one is configured.
    pub oracle: Option<Arc<crate::oracle::OracleClient>>,
}

pub struct DriveSink {
    tx: mpsc::UnboundedSender<serde_json::Value>,
    allowed: Mutex<Vec<String>>,
    approval_commands: Mutex<HashMap<String, String>>,
    approvals: Mutex<HashMap<String, oneshot::Sender<bool>>>,
    answer: Mutex<String>,
    committed: AtomicBool,
    usage: Mutex<(u64, u64, u64)>,
    steps_total: AtomicU64,
    epoch_steps: AtomicU64,
    context_stats: Mutex<Option<crate::core::context::ContextStats>>,
}

impl DriveSink {
    pub fn channel() -> (Arc<Self>, mpsc::UnboundedReceiver<serde_json::Value>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                tx,
                allowed: Mutex::new(Vec::new()),
                approval_commands: Mutex::new(HashMap::new()),
                approvals: Mutex::new(HashMap::new()),
                answer: Mutex::new(String::new()),
                committed: AtomicBool::new(false),
                usage: Mutex::new((0, 0, 0)),
                steps_total: AtomicU64::new(0),
                epoch_steps: AtomicU64::new(0),
                context_stats: Mutex::new(None),
            }),
            rx,
        )
    }

    pub fn attach(
        &self,
        mut rx: mpsc::UnboundedReceiver<serde_json::Value>,
        mut out: impl AsyncWrite + Unpin + Send + 'static,
    ) {
        tokio::spawn(async move {
            while let Some(value) = rx.recv().await {
                let mut line = value.to_string();
                line.push('\n');
                if out.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = out.flush().await;
            }
        });
    }

    pub fn send(&self, value: serde_json::Value) {
        let _ = self.tx.send(value);
    }

    pub fn notice(&self, level: &str, text: &str) {
        self.send(json!({"type": "notice", "level": level, "text": text}));
    }

    fn take_answer(&self) -> String {
        self.answer.lock().map(|a| a.clone()).unwrap_or_default()
    }

    fn usage_totals(&self) -> (u64, u64, u64) {
        self.usage.lock().map(|usage| *usage).unwrap_or((0, 0, 0))
    }

    fn steps_total(&self) -> u64 {
        self.steps_total.load(Ordering::Relaxed)
    }

    fn epoch_steps(&self) -> u64 {
        self.epoch_steps.load(Ordering::Relaxed)
    }

    fn reset_epoch_steps(&self) {
        self.epoch_steps.store(0, Ordering::Relaxed);
    }

    fn last_context_stats(&self) -> Option<crate::core::context::ContextStats> {
        self.context_stats.lock().ok().and_then(|slot| slot.clone())
    }
}

impl EventSink for DriveSink {
    fn emit(&self, event: AgentEvent) {
        let value = match event {
            AgentEvent::SessionStarted {
                session_id,
                mode,
                model,
            } => json!({"type": "session", "session_id": session_id, "mode": mode, "model": model}),
            AgentEvent::TextDelta(text) => {
                if self.committed.swap(false, Ordering::SeqCst)
                    && let Ok(mut answer) = self.answer.lock()
                {
                    answer.clear();
                }
                if let Ok(mut answer) = self.answer.lock() {
                    answer.push_str(&text);
                }
                json!({"type": "text", "text": text})
            }
            AgentEvent::ThinkingDelta(text) => json!({"type": "thinking", "text": text}),
            AgentEvent::ToolStarted {
                call_id,
                name,
                summary,
            } => {
                json!({"type": "tool_started", "call_id": call_id, "name": *name, "summary": summary})
            }
            AgentEvent::ToolFinished {
                call_id,
                name,
                is_error,
                preview,
                detail,
            } => {
                json!({"type": "tool_finished", "call_id": call_id, "name": *name, "is_error": is_error, "preview": preview, "detail": detail})
            }
            AgentEvent::ProviderSwitched { from, to, reason } => {
                json!({"type": "provider", "from": from, "to": to, "reason": reason})
            }
            AgentEvent::UsageUpdated {
                uncached_in,
                cached_in,
                cache_write_in,
                output,
            } => {
                if let Ok(mut totals) = self.usage.lock() {
                    totals.0 += uncached_in;
                    totals.1 += cached_in;
                    totals.2 += output;
                }
                json!({"type": "usage", "in": uncached_in, "cached": cached_in, "cache_write": cache_write_in, "out": output})
            }
            AgentEvent::FileChanged {
                path,
                added,
                removed,
                patch,
            } => {
                json!({"type": "file_changed", "path": path, "added": added, "removed": removed, "patch": patch})
            }
            AgentEvent::TodosUpdated { items } => json!({"type": "todos", "items": items}),
            AgentEvent::ApprovalRequired {
                id,
                command,
                detail,
                reply,
            } => {
                let tool = command.split(' ').next().unwrap_or("").to_string();
                let auto = self
                    .allowed
                    .lock()
                    .map(|a| {
                        a.iter()
                            .any(|p| !p.is_empty() && command.starts_with(p.as_str()))
                    })
                    .unwrap_or(false);
                if auto {
                    let _ = reply.send(true);
                    self.notice("info", &format!("auto-approved {tool} (always allow)"));
                    return;
                }
                if let Ok(mut map) = self.approval_commands.lock() {
                    map.insert(id.clone(), command.clone());
                }
                if let Ok(mut approvals) = self.approvals.lock() {
                    approvals.insert(id.clone(), reply);
                }
                json!({"type": "approval", "id": id, "command": command, "detail": detail})
            }
            AgentEvent::StepError { message } => json!({"type": "step_error", "message": message}),
            AgentEvent::LedgerUpdated(ledger) => {
                json!({"type": "ledger", "text": ledger.render_compact()})
            }
            AgentEvent::EpochCompacted { epoch, reason } => {
                self.reset_epoch_steps();
                json!({"type": "epoch_compacted", "epoch": epoch, "reason": reason})
            }
            AgentEvent::StepCompleted => {
                self.steps_total.fetch_add(1, Ordering::Relaxed);
                self.epoch_steps.fetch_add(1, Ordering::Relaxed);
                return;
            }
            AgentEvent::ContextStats(stats) => {
                if let Ok(mut slot) = self.context_stats.lock() {
                    *slot = Some(stats.clone());
                }
                json!({
                    "type": "context_stats",
                    "step": stats.step,
                    "window_tokens": stats.window_tokens,
                    "packet_budget": stats.packet_budget,
                    "packet_used_tokens": stats.packet_used_tokens,
                    "budget_level": stats.budget_level,
                    "slices": stats.slices,
                })
            }
            AgentEvent::TurnFinished => {
                self.committed.store(true, Ordering::SeqCst);
                json!({"type": "turn_done"})
            }
        };
        self.send(value);
    }
}

/// Owns the per-workspace checkpoint store off the async loop. Initialization
/// and git operations run on blocking threads with an internal timeout, so a
/// huge workspace can never freeze startup, input handling or turn events.
struct CheckpointHandle {
    inner: Arc<Mutex<crate::core::git::GitCheckpoints>>,
    ready: Arc<AtomicBool>,
    workspace: PathBuf,
}

impl CheckpointHandle {
    fn new(workspace: PathBuf) -> Self {
        let inner = Arc::new(Mutex::new(crate::core::git::GitCheckpoints::new()));
        let ready = Arc::new(AtomicBool::new(false));
        let init_inner = inner.clone();
        let init_ready = ready.clone();
        let init_workspace = workspace.clone();
        tokio::task::spawn_blocking(move || {
            let ok = init_inner
                .lock()
                .ok()
                .and_then(|mut ck| ck.ensure_repo(&init_workspace))
                .is_some();
            init_ready.store(ok, Ordering::Release);
        });
        Self {
            inner,
            ready,
            workspace,
        }
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    async fn run<T, F>(&self, f: F) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut crate::core::git::GitCheckpoints) -> T + Send + 'static,
    {
        if !self.is_ready() {
            return None;
        }
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = inner.lock().ok()?;
            Some(f(&mut guard))
        })
        .await
        .ok()
        .flatten()
    }

    async fn snapshot(&self, label: &str) -> Option<String> {
        let workspace = self.workspace.clone();
        let label = label.to_string();
        self.run(move |ck| ck.snapshot_before_turn(&workspace, &label))
            .await
            .flatten()
    }

    async fn commit(&self, label: &str) {
        let workspace = self.workspace.clone();
        let label = label.to_string();
        let _ = self
            .run(move |ck| ck.commit_after_turn(&workspace, &label))
            .await;
    }

    async fn rollback_last(&self) -> Option<String> {
        let workspace = self.workspace.clone();
        self.run(move |ck| ck.rollback_last(&workspace))
            .await
            .flatten()
    }

    async fn redo_last(&self) -> Option<String> {
        let workspace = self.workspace.clone();
        self.run(move |ck| ck.redo_last(&workspace))
            .await
            .flatten()
    }

    async fn rollback_all(&self) -> Option<String> {
        let workspace = self.workspace.clone();
        self.run(move |ck| ck.rollback_all(&workspace))
            .await
            .flatten()
    }

    async fn list(&self, limit: usize) -> Vec<(String, String)> {
        let workspace = self.workspace.clone();
        self.run(move |ck| ck.list(&workspace, limit))
            .await
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
struct TurnKnobs {
    mode: DriveMode,
    structured: Option<bool>,
    schemaless: Option<bool>,
    plan: bool,
    turbo: bool,
    handoff: bool,
    epoch_percent: Option<u8>,
}

#[allow(clippy::too_many_arguments)]
fn current_knobs(
    mode: DriveMode,
    structured: Option<bool>,
    schemaless: Option<bool>,
    plan: bool,
    turbo: bool,
    handoff: bool,
    epoch_percent: Option<u8>,
) -> TurnKnobs {
    TurnKnobs {
        mode,
        structured,
        schemaless,
        plan,
        turbo,
        handoff,
        epoch_percent,
    }
}

fn stateless_choice(
    provider_name: &str,
    model: &str,
    capabilities: &crate::providers::ProviderCapabilities,
    knobs: &TurnKnobs,
    model_class: Option<ModelClass>,
) -> (bool, bool, String) {
    let policy = stateless_profile_policy(StatelessPolicySignals {
        provider: provider_name,
        model,
        supports_native_tools: capabilities.supports_native_tools,
        is_local: capabilities.is_local,
        supports_prompt_cache: capabilities.supports_prompt_cache,
        context_window: capabilities.max_context_tokens,
        model_class,
    });
    let structured = knobs.structured.unwrap_or(policy.structured());
    let schemaless = knobs.schemaless.unwrap_or(policy.schemaless());
    let label = if knobs.structured.is_none() && knobs.schemaless.is_none() {
        format!("stateless (policy: {})", policy.as_str())
    } else {
        let profile = if schemaless {
            "text"
        } else if structured {
            "guided"
        } else {
            "free"
        };
        format!("stateless ({profile})")
    };
    (structured, schemaless, label)
}

fn profile_label(
    mode: DriveMode,
    provider_name: &str,
    model: &str,
    capabilities: &crate::providers::ProviderCapabilities,
    knobs: &TurnKnobs,
    model_class: Option<ModelClass>,
) -> String {
    match mode {
        DriveMode::Basic => "basic".to_string(),
        DriveMode::Hybrid => format!(
            "hybrid ({}%)",
            knobs
                .epoch_percent
                .unwrap_or(crate::modes::hybrid::DEFAULT_EPOCH_PERCENT)
        ),
        DriveMode::Auto => format!("auto ({}%)", knobs.epoch_percent.unwrap_or(50)),
        DriveMode::Stateless => {
            stateless_choice(provider_name, model, capabilities, knobs, model_class).2
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_turn(
    options: &DriveOptions,
    knobs: TurnKnobs,
    model: &str,
    provider: &Arc<dyn LlmProvider>,
    provider_name: &str,
    sink: &Arc<DriveSink>,
    session_id: &str,
    stateless_memory: Arc<Mutex<StatelessMemory>>,
    last_failed: Arc<Mutex<Option<String>>>,
    text: &str,
) -> tokio::task::JoinHandle<()> {
    let turn_options = options.clone();
    let turn_model = model.to_string();
    let turn_provider = provider.clone();
    let turn_provider_name = provider_name.to_string();
    let turn_sink = sink.clone();
    let turn_text = text.to_string();
    let turn_session = session_id.to_string();
    tokio::spawn(async move {
        let subagent: Arc<dyn crate::tools::dispatcher::SubagentRunner> =
            Arc::new(crate::modes::subagent::SubagentExecutor::new(
                turn_provider.clone(),
                turn_options.oracle.clone(),
                turn_options.workspace.clone(),
                turn_sink.clone(),
                turn_model.clone(),
                turn_session.clone(),
                !knobs.turbo,
                knobs.plan,
            ));
        let result = run_one_turn(
            &turn_options,
            &knobs,
            &turn_model,
            &turn_provider,
            &turn_provider_name,
            turn_sink.as_ref(),
            &turn_session,
            &stateless_memory,
            &turn_text,
            Some(subagent),
        )
        .await;
        match result {
            Ok(outcome) => {
                if let Ok(mut slot) = last_failed.lock() {
                    *slot = (!outcome.is_success()).then(|| turn_text.clone());
                }
                if let Some(reason) = outcome.message() {
                    // TurnFinished already told the UI to go idle; this makes
                    // sure the user learns *why* the turn ended early instead
                    // of seeing a silent "ready".
                    turn_sink.send(json!({
                        "type": "turn_result",
                        "ok": false,
                        "reason": reason,
                    }));
                    turn_sink.notice("error", &reason);
                }
            }
            Err(error) => {
                if let Ok(mut slot) = last_failed.lock() {
                    *slot = Some(turn_text.clone());
                }
                turn_sink.notice("error", &error);
                turn_sink.send(json!({"type": "turn_done"}));
            }
        }
    })
}

/// Bridge backend for a provider/model picked in the oracle-model menu, so the
/// user does not have to write an `[oracle]` section by hand.
fn oracle_bridge_for(cfg: &ProviderConfig, model: &str) -> crate::oracle::OracleBackend {
    use crate::oracle::{BridgeConfig, BridgeFormat, OracleBackend};
    let base = cfg
        .base_url
        .clone()
        .unwrap_or_else(|| cfg.kind.default_base_url().to_string());
    let base = base.trim_end_matches('/');
    let (url, format) = match cfg.kind {
        ProviderKind::Anthropic => (format!("{base}/messages"), BridgeFormat::AnthropicMessages),
        ProviderKind::Gemini => (
            format!("{base}/openai/chat/completions"),
            BridgeFormat::OpenAiChat,
        ),
        ProviderKind::OpenAiCompat => {
            let url = if base.ends_with("/v1") {
                format!("{base}/chat/completions")
            } else {
                format!("{base}/v1/chat/completions")
            };
            (url, BridgeFormat::OpenAiChat)
        }
    };
    OracleBackend::Bridge(BridgeConfig {
        url,
        model: Some(model.to_string()),
        api_key_env: Some(cfg.api_key_env.clone()),
        format,
    })
}

fn queue_state(queue: &VecDeque<String>) -> serde_json::Value {
    json!({
        "type": "dequeued",
        "count": queue.len(),
        "items": queue.iter().take(10).cloned().collect::<Vec<_>>(),
    })
}

fn queue_remove_by_index(queue: &mut VecDeque<String>, index: i64) -> Option<String> {
    if index == -1 {
        let n = queue.len();
        queue.clear();
        (n > 0).then(|| "all".to_string())
    } else if index >= 0 && (index as usize) < queue.len() {
        let text = queue.remove(index as usize)?;
        Some(text.chars().take(40).collect())
    } else {
        None
    }
}

fn last_model_path(_workspace: &std::path::Path) -> std::path::PathBuf {
    crate::core::config::data_dir().join("last-model.toml")
}

fn save_last_choice(workspace: &std::path::Path, provider: &str, model: &str) {
    let body = format!("provider = {provider:?}\nmodel = {model:?}\n");
    let _ = std::fs::create_dir_all(crate::core::config::data_dir());
    let _ = std::fs::write(last_model_path(workspace), body);
}

fn load_last_choice(workspace: &std::path::Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(last_model_path(workspace)).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    let provider = value.get("provider")?.as_str()?.to_string();
    let model = value.get("model")?.as_str()?.to_string();
    Some((provider, model))
}

pub(crate) async fn drive_loop<R: AsyncRead + Unpin>(
    reader: BufReader<R>,
    sink: Arc<DriveSink>,
    mut options: DriveOptions,
    primary: Arc<dyn LlmProvider>,
    fallbacks: Vec<Arc<dyn LlmProvider>>,
) {
    sink.notice(
        "info",
        &format!(
            "ready — provider {} · model {} · workspace {} · type /help for commands",
            options.provider,
            options.model,
            options.workspace.display()
        ),
    );
    sink.send(json!({
        "type": "welcome",
        "provider": options.provider,
        "model": options.model,
        "workspace": options.workspace.display().to_string(),
    }));
    let mut provider: Arc<dyn LlmProvider> = if fallbacks.is_empty() {
        primary
    } else {
        let mut providers: Vec<Arc<dyn LlmProvider>> = vec![primary];
        providers.extend(fallbacks);
        let pool = FallbackPool::new(providers);
        pool.attach_sink(sink.clone());
        Arc::new(pool)
    };

    use tokio::task::JoinHandle;
    let mut mode = options.mode;
    let mut preferences = Preferences::load(&options.workspace);
    if let Some(pref_mode) = PreferenceMode::parse(mode.as_str()) {
        preferences.set_mode(pref_mode);
    }
    preferences.set_turbo(options.turbo);
    if let Err(error) = preferences.save_workspace(&options.workspace) {
        sink.notice("error", &error);
    }
    // Restore the oracle model independently of the main model.
    if let (Some(client), Some(saved)) =
        (options.oracle.as_ref(), preferences.oracle_model.as_ref())
    {
        client.set_model(Some(saved.clone()));
    }
    let mut structured_override: Option<bool> = options.structured.then_some(true);
    let schemaless_override: Option<bool> = options.schemaless.then_some(true);
    let mut epoch_percent_override: Option<u8> = options.epoch_percent;
    let mut turbo = options.turbo;
    let mut handoff_pending = false;
    let mut model = options.model.clone();
    let mut turn: Option<JoinHandle<()>> = None;
    let mut queue: VecDeque<String> = VecDeque::new();
    let checkpoints = CheckpointHandle::new(options.workspace.clone());
    let mut session_id = new_session_id();
    sink.notice("info", &format!("session {session_id}"));
    sink.send(json!({"type": "turbo", "on": turbo}));
    sink.send(json!({"type": "session", "mode": mode.as_str(), "model": model}));
    let stateless_memory: Arc<Mutex<StatelessMemory>> =
        Arc::new(Mutex::new(StatelessMemory::default()));
    let last_failed: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mut plan = false;
    let mut book: HashMap<String, ProviderConfig> = Config::load().providers;
    book.insert(options.provider.clone(), options.provider_config.clone());
    let mut provider_name = options.provider.clone();
    if let Some((last_provider, last_model)) = load_last_choice(&options.workspace)
        && let Some(cfg) = book.get(&last_provider).cloned()
        && (last_provider != provider_name || last_model != model)
    {
        match build_provider_with_key(&last_provider, &cfg, None) {
            Ok(next) => {
                provider = next;
                provider_name = last_provider.clone();
                model = last_model.clone();
                sink.notice(
                    "info",
                    &format!("restored last choice: {provider_name} · {model}"),
                );
            }
            Err(error) => sink.notice("error", &format!("provider {last_provider}: {error}")),
        }
    }
    send_providers(&sink, &provider_name, &model, &book);
    let mut lines = reader.lines();
    loop {
        // Start the next queued prompt as soon as no turn is running. Doing it
        // here (instead of only when a handle completes) also covers /cancel.
        if turn.is_none()
            && let Some(next) = queue.pop_front()
        {
            let mut ckpt_note = String::new();
            if let Some(hash) = checkpoints.snapshot(&next).await {
                ckpt_note = format!(" · ckpt {hash}");
            }
            sink.send(json!({
                "type": "dequeued",
                "count": queue.len(),
                "items": queue.iter().take(10).cloned().collect::<Vec<_>>(),
            }));
            sink.send(json!({
                "type": "turn_start",
                "prompt": next,
                "queued": true,
            }));
            sink.notice(
                "info",
                &format!(
                    "running queued prompt ({}{ckpt_note})",
                    next.chars().take(24).collect::<String>(),
                ),
            );
            turn = Some(spawn_turn(
                &options,
                TurnKnobs {
                    mode,
                    structured: structured_override,
                    schemaless: schemaless_override,
                    plan,
                    turbo,
                    handoff: std::mem::take(&mut handoff_pending),
                    epoch_percent: epoch_percent_override,
                },
                &model,
                &provider,
                &provider_name,
                &sink,
                &session_id,
                stateless_memory.clone(),
                last_failed.clone(),
                &next,
            ));
        }
        let line = if let Some(handle) = turn.as_mut() {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => line,
                    _ => break,
                },
                _ = handle => {
                    turn = None;
                    checkpoints.commit("turn").await;
                    continue;
                }
            }
        } else {
            match lines.next_line().await {
                Ok(Some(line)) => line,
                _ => break,
            }
        };
        let Ok(command) = serde_json::from_str::<serde_json::Value>(&line) else {
            sink.notice("error", "malformed command line");
            continue;
        };
        let kind = command.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match kind {
            "quit" => {
                if let Some(handle) = turn.take() {
                    handle.abort();
                }
                break;
            }
            "cancel" => {
                let was_active = turn.take();
                if let Some(handle) = was_active.as_ref() {
                    handle.abort();
                }
                if was_active.is_some() && checkpoints.is_ready() {
                    match checkpoints.rollback_last().await {
                        Some(hash) => {
                            sink.send(json!({"type": "rolled_back", "hash": hash}));
                            sink.notice("info", &format!("interrupted — rolled back to {hash}"));
                        }
                        None => sink.notice("error", "git rollback failed"),
                    }
                }
                if queue.is_empty() {
                    sink.notice("info", "turn cancelled");
                } else {
                    sink.notice(
                        "info",
                        &format!("turn cancelled — {} queued, next starts", queue.len()),
                    );
                }
                sink.send(json!({"type": "turn_done"}));
            }
            "turbo" => {
                turbo = command
                    .get("on")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(!turbo);
                preferences.set_turbo(turbo);
                if let Err(error) = preferences.save_workspace(&options.workspace) {
                    sink.notice("error", &error);
                }
                sink.send(json!({"type": "turbo", "on": turbo}));
                sink.notice(
                    "info",
                    if turbo {
                        "⚡ TURBO — no approval prompts"
                    } else {
                        "SAFE — bash/write/edit ask first"
                    },
                );
            }
            "queue_remove" => {
                let index = command.get("index").and_then(|v| v.as_i64()).unwrap_or(-2);
                match queue_remove_by_index(&mut queue, index) {
                    Some(what) => {
                        sink.send(queue_state(&queue));
                        sink.notice("info", &format!("removed from queue: {what}"));
                    }
                    None => sink.notice("error", "no such queue index"),
                }
            }
            "queue_pop" => match queue.pop_back() {
                Some(text) => {
                    sink.send(queue_state(&queue));
                    sink.send(json!({"type": "queue_popped", "text": text}));
                }
                None => sink.notice("info", "queue is empty"),
            },
            "read_clipboard" => {
                let clipboard_sink = sink.clone();
                tokio::task::spawn_blocking(move || {
                    let text = crate::oracle::read_clipboard().unwrap_or_default();
                    clipboard_sink.send(json!({"type": "clipboard", "text": text}));
                });
            }
            "copy_text" => {
                let text = command.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if text.is_empty() {
                    sink.notice("error", "copy_text without text");
                } else if crate::oracle::copy_to_clipboard(text) {
                    sink.notice("info", "copied to clipboard");
                } else {
                    sink.notice(
                        "error",
                        "no clipboard utility found (wl-copy/xclip/xsel/pbcopy)",
                    );
                }
            }
            "rewind_last" => {
                if turn.is_some() {
                    sink.notice("error", "a turn is running — esc to cancel it first");
                } else {
                    let hash = if checkpoints.is_ready() {
                        checkpoints.rollback_last().await
                    } else {
                        None
                    };
                    let path = crate::core::config::data_dir()
                        .join("sessions")
                        .join(format!("{session_id}.jsonl"));
                    let removed = truncate_before_last_user(&path).unwrap_or(0);
                    if let Ok(mut memory) = stateless_memory.lock() {
                        memory.recent_prompts.pop();
                    }
                    handoff_pending = false;
                    sink.reset_epoch_steps();
                    sink.send(json!({
                        "type": "rewound_last",
                        "hash": hash,
                        "removed": removed,
                    }));
                    sink.notice(
                        "info",
                        &format!(
                            "rewound last turn ({removed} transcript lines{})",
                            hash.map(|h| format!(" · {h}")).unwrap_or_default()
                        ),
                    );
                }
            }
            "revert_all" => {
                if turn.is_some() {
                    sink.notice("error", "a turn is running — esc to cancel it first");
                } else if checkpoints.is_ready() {
                    match checkpoints.rollback_all().await {
                        Some(hash) => {
                            if let Ok(mut memory) = stateless_memory.lock() {
                                memory.clear();
                            }
                            handoff_pending = false;
                            sink.reset_epoch_steps();
                            session_id = new_session_id();
                            sink.send(json!({"type": "reverted_all", "hash": hash}));
                            sink.notice(
                                "info",
                                &format!("reverted all session changes to {hash} — new session"),
                            );
                        }
                        None => sink.notice("error", "nothing to revert — no checkpoints"),
                    }
                } else {
                    sink.notice("error", "git unavailable — revert disabled");
                }
            }
            "copy" => {
                let answer = sink.take_answer();
                if answer.is_empty() {
                    sink.notice("info", "nothing to copy — no reply yet");
                } else if crate::oracle::copy_to_clipboard(&answer) {
                    sink.notice("info", "copied reply to clipboard");
                } else {
                    sink.notice(
                        "error",
                        "no clipboard utility found (wl-copy/xclip/xsel/pbcopy)",
                    );
                }
            }
            "approval" => {
                let id = command
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let allow = command
                    .get("allow")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let always = command
                    .get("always")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Ok(mut approvals) = sink.approvals.lock() {
                    if let Some(reply) = approvals.remove(&id) {
                        let _ = reply.send(allow);
                    } else {
                        sink.notice("error", &format!("unknown approval id: {id}"));
                    }
                }
                if allow
                    && always
                    && let Ok(map) = sink.approval_commands.lock()
                    && let Some(cmd) = map.get(&id)
                {
                    let tool = cmd.split(' ').next().unwrap_or("").to_string();
                    if !tool.is_empty()
                        && let Ok(mut allowed) = sink.allowed.lock()
                        && !allowed.contains(&tool)
                    {
                        allowed.push(tool.clone());
                        sink.notice("info", &format!("always allow: {tool}"));
                    }
                }
            }
            "resume" => {
                if turn.is_some() {
                    sink.notice(
                        "error",
                        "a turn is running — wait for it or cancel it first",
                    );
                    continue;
                }
                let name = command
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .trim_end_matches(".jsonl")
                    .to_string();
                let path = crate::core::config::data_dir()
                    .join("sessions")
                    .join(format!("{name}.jsonl"));
                if name.is_empty() || !path.is_file() {
                    sink.notice("error", &format!("no session: {name}"));
                    continue;
                }
                session_id = name;
                if let Ok(mut memory) = stateless_memory.lock() {
                    memory.clear();
                }
                handoff_pending = false;
                sink.reset_epoch_steps();
                let mut items: Vec<serde_json::Value> = Vec::new();
                if let Ok(text) = std::fs::read_to_string(&path) {
                    for line in text.lines() {
                        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                            continue;
                        };
                        let role = value.get("role").and_then(|r| r.as_str()).unwrap_or("");
                        if role != "user" && role != "assistant" && role != "error" {
                            continue;
                        }
                        let content = value.get("content").and_then(|c| c.as_str()).unwrap_or("");
                        let summary = if role == "assistant" {
                            crate::modes::instructions::extract_summary(content)
                        } else {
                            None
                        };
                        // The transcript keeps the `<summary>` tags for the
                        // model, but the visible chat must not show them.
                        let visible = if role == "assistant" {
                            crate::modes::instructions::strip_summary_tags(content)
                        } else {
                            content.to_string()
                        };
                        if visible.trim().is_empty() && summary.is_none() {
                            continue;
                        }
                        items.push(json!({
                            "role": role,
                            "content": visible,
                            "summary": summary,
                            "ts": value.get("ts").and_then(|t| t.as_i64()).unwrap_or(0),
                        }));
                    }
                }
                sink.send(json!({"type": "history", "name": session_id, "items": items}));
                sink.notice(
                    "info",
                    &format!("resumed {session_id} — history loaded, next prompt continues it"),
                );
            }
            "providers_list" => send_providers(&sink, &provider_name, &model, &book),
            "list_sessions" => {
                let dir = crate::core::config::data_dir().join("sessions");
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let mut items: Vec<serde_json::Value> = Vec::new();
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let name = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("?")
                            .to_string();
                        let metadata = entry.metadata().ok();
                        let size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
                        let mtime_sec = metadata
                            .as_ref()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let age_sec = now.saturating_sub(mtime_sec);
                        let text = std::fs::read_to_string(&path).unwrap_or_default();
                        let mut title: Option<String> = None;
                        let mut messages = 0usize;
                        for line in text.lines() {
                            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                                continue;
                            };
                            let role = value.get("role").and_then(|r| r.as_str()).unwrap_or("");
                            if role != "user" && role != "assistant" {
                                continue;
                            }
                            messages += 1;
                            if title.is_none() && role == "user" {
                                let content = value
                                    .get("content")
                                    .and_then(|c| c.as_str())
                                    .unwrap_or("")
                                    .trim();
                                if !content.is_empty() {
                                    title = Some(content.to_string());
                                }
                            }
                        }
                        let title = title
                            .map(|first| {
                                let first = first.split_whitespace().collect::<Vec<_>>().join(" ");
                                let mut shown: String = first.chars().take(57).collect();
                                if first.chars().count() > 57 {
                                    shown.push('…');
                                }
                                shown
                            })
                            .unwrap_or_default();
                        items.push(json!({
                            "name": name,
                            "title": title,
                            "size": size,
                            "age_sec": age_sec,
                            "mtime_sec": mtime_sec,
                            "messages": messages,
                        }));
                    }
                }
                items.sort_by_key(|item| -item["mtime_sec"].as_i64().unwrap_or(0));
                items.truncate(30);
                sink.send(json!({"type": "sessions", "items": items}));
            }
            "reload_config" => {
                let mut fresh: HashMap<String, ProviderConfig> = Config::load().providers;
                fresh.insert(provider_name.clone(), options.provider_config.clone());
                book = fresh;
                sink.notice("info", "config reloaded");
                send_providers(&sink, &provider_name, &model, &book);
            }
            "select_provider" => {
                let Some(name) = command.get("name").and_then(|v| v.as_str()) else {
                    sink.notice("error", "select_provider without name");
                    continue;
                };
                let Some(cfg) = book.get(name).cloned() else {
                    sink.notice("error", &format!("unknown provider: {name}"));
                    continue;
                };
                match build_provider_with_key(name, &cfg, None) {
                    Ok(next) => {
                        let old = provider_name.clone();
                        model = cfg.default_model.clone();
                        provider_name = name.to_string();
                        provider = next;
                        save_last_choice(&options.workspace, &provider_name, &model);
                        preferences.set_model(Some(&provider_name), &model);
                        if let Err(error) = preferences.save_workspace(&options.workspace) {
                            sink.notice("error", &error);
                        }
                        sink.notice(
                            "info",
                            &format!("provider -> {provider_name} (model {model})"),
                        );
                        let _ = old;
                        send_providers(&sink, &provider_name, &model, &book);
                    }
                    Err(error) => sink.notice("error", &format!("provider {name}: {error}")),
                }
            }
            "discover_models" => {
                let name = command
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| provider_name.clone());
                match book.get(&name) {
                    Some(cfg) => match discover_provider_models(cfg).await {
                        Ok(models) => sink.send(json!({
                            "type": "provider_models",
                            "provider": name,
                            "items": models,
                        })),
                        Err(error) => sink.notice("error", &format!("model discovery: {error}")),
                    },
                    None => sink.notice("error", &format!("unknown provider: {name}")),
                }
            }
            "select_model" => {
                let Some(model_value) = command.get("model").and_then(|v| v.as_str()) else {
                    sink.notice("error", "select_model without model");
                    continue;
                };
                let name = command
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| provider_name.clone());
                if name != provider_name {
                    let Some(cfg) = book.get(&name).cloned() else {
                        sink.notice("error", &format!("unknown provider: {name}"));
                        continue;
                    };
                    match build_provider_with_key(&name, &cfg, None) {
                        Ok(next) => {
                            provider_name = name.clone();
                            provider = next;
                        }
                        Err(error) => {
                            sink.notice("error", &format!("provider {name}: {error}"));
                            continue;
                        }
                    }
                }
                model = model_value.to_string();
                save_last_choice(&options.workspace, &provider_name, &model);
                preferences.set_model(Some(&provider_name), &model);
                if let Err(error) = preferences.save_workspace(&options.workspace) {
                    sink.notice("error", &error);
                }
                sink.notice("info", &format!("model -> {model} ({provider_name})"));
                sink.send(json!({
                    "type": "model_class_prompt",
                    "provider": provider_name,
                    "model": model,
                    "current": preferences.model_class(&model),
                }));
                send_providers(&sink, &provider_name, &model, &book);
            }
            "set_oracle_model" => {
                let value = command
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let requested_provider = command
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                // Picking a model is enough: if no oracle is configured yet,
                // build a bridge from the provider that serves that model.
                if options.oracle.is_none() && !value.is_empty() {
                    let Some(cfg) = book.get(&requested_provider).cloned() else {
                        sink.notice(
                            "error",
                            "no provider for that model — open /oracle-model and pick from the list",
                        );
                        continue;
                    };
                    options.oracle = Some(Arc::new(crate::oracle::OracleClient::new(
                        oracle_bridge_for(&cfg, &value),
                    )));
                    sink.notice(
                        "info",
                        &format!("oracle configured from provider {requested_provider}"),
                    );
                }
                match options.oracle.as_ref() {
                    None => {
                        preferences.set_oracle_model(None);
                        sink.notice("info", "oracle model cleared (oracle is not configured)");
                    }
                    Some(client) if value.is_empty() => {
                        client.set_model(None);
                        preferences.set_oracle_model(None);
                        sink.notice("info", "oracle model -> provider default");
                    }
                    Some(client) => {
                        client.set_model(Some(value.clone()));
                        preferences.set_oracle_model(Some(&value));
                        sink.notice(
                            "info",
                            &format!("oracle model -> {value} (separate from the main model)"),
                        );
                    }
                }
                if let Err(error) = preferences.save_workspace(&options.workspace) {
                    sink.notice("error", &error);
                }
            }
            "set_model_class" => {
                let Some(model_value) = command.get("model").and_then(|v| v.as_str()) else {
                    sink.notice("error", "set_model_class without model");
                    continue;
                };
                let class = command
                    .get("class")
                    .and_then(|v| v.as_str())
                    .and_then(ModelClass::parse);
                preferences.set_model_class(model_value, class);
                if let Err(error) = preferences.save_workspace(&options.workspace) {
                    sink.notice("error", &error);
                }
                sink.notice(
                    "info",
                    &match class {
                        Some(class) => format!("model class {model_value} -> {}", class.as_str()),
                        None => format!("model class {model_value} cleared"),
                    },
                );
                sink.send(json!({
                    "type": "model_class",
                    "model": model_value,
                    "class": class.map(|class| class.as_str()),
                }));
            }
            "url_test" => {
                let kind = command
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("openai-compat")
                    .to_string();
                let base = command
                    .get("base_url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                // A literal key wins; otherwise resolve the env var name so
                // /models discovery works for providers that require auth.
                let key = command
                    .get("api_key")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        command
                            .get("api_key_env")
                            .and_then(|v| v.as_str())
                            .filter(|name| !name.trim().is_empty())
                            .and_then(|name| std::env::var(name).ok())
                            .filter(|value| !value.trim().is_empty())
                    });
                let test_sink = sink.clone();
                tokio::spawn(async move {
                    let (ok, detail, models) =
                        test_provider_url(&kind, &base, key.as_deref()).await;
                    test_sink.send(
                        json!({"type": "url_test", "ok": ok, "detail": detail, "models": models}),
                    );
                });
            }
            "add_provider" => {
                let get = |k: &str| {
                    command
                        .get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                let (name, base_url, kind_str, api_key_env, api_key) = (
                    get("name"),
                    get("base_url"),
                    get("kind"),
                    get("api_key_env"),
                    get("api_key"),
                );
                let model_custom_raw = get("model");
                let mut models_list: Vec<String> = command
                    .get("models")
                    .and_then(|value| value.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str())
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if models_list.is_empty() {
                    models_list = model_custom_raw
                        .split([',', '\n', '\r', ' ', '\t'])
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .collect();
                }
                if name.is_empty() || base_url.is_empty() || models_list.is_empty() {
                    sink.notice(
                        "error",
                        "custom provider needs name, base_url and at least one model",
                    );
                    continue;
                }
                let model_custom = models_list[0].clone();
                let kind = match ProviderKind::from_alias(&kind_str) {
                    Some(kind) => kind,
                    None => {
                        sink.notice("error", "kind must be openai-compat | gemini | anthropic");
                        continue;
                    }
                };
                let env_default = match kind {
                    ProviderKind::Anthropic => "ANTHROPIC_API_KEY",
                    _ => "OPENAI_API_KEY",
                };
                let cfg = ProviderConfig {
                    kind,
                    base_url: Some(base_url.clone()),
                    api_key: (!api_key.trim().is_empty()).then_some(api_key),
                    api_key_env: if api_key_env.is_empty() {
                        env_default.to_string()
                    } else {
                        api_key_env
                    },
                    default_model: model_custom.clone(),
                    timeout_idle_secs: 300,
                    rpm_limit: None,
                    tpm_limit: None,
                    anthropic_beta: None,
                    model: Some(model_custom.clone()),
                    models: models_list.clone(),
                    max_context_tokens: None,
                    model_context_tokens: Default::default(),
                };
                match build_provider_with_key(&name, &cfg, None) {
                    Ok(next) => {
                        model = model_custom;
                        provider_name = name.clone();
                        provider = next;
                        book.insert(name.clone(), cfg.clone());
                        match persist_provider(&options.workspace, &name, &cfg) {
                            Ok(path) => sink.notice(
                                "info",
                                &format!("custom provider added: {provider_name} (model {model}) — saved to {}", path.display()),
                            ),
                            Err(error) => sink.notice(
                                "info",
                                &format!("custom provider added: {provider_name} (model {model}) — session only ({error})"),
                            ),
                        }
                        send_providers(&sink, &provider_name, &model, &book);
                    }
                    Err(error) => sink.notice("error", &format!("custom provider: {error}")),
                }
            }
            "update_provider" => {
                let name = command
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let Some(mut cfg) = book.get(&name).cloned() else {
                    sink.notice("error", &format!("unknown provider: {name}"));
                    continue;
                };
                let mut touched = false;
                if let Some(value) = command.get("base_url").and_then(|v| v.as_str()) {
                    cfg.base_url = Some(value.trim().to_string());
                    touched = true;
                }
                if let Some(value) = command.get("model").and_then(|v| v.as_str())
                    && !value.trim().is_empty()
                {
                    cfg.default_model = value.trim().to_string();
                    cfg.model = Some(value.trim().to_string());
                    touched = true;
                }
                if let Some(values) = command.get("models").and_then(|v| v.as_array()) {
                    let models: Vec<String> = values
                        .iter()
                        .filter_map(|value| value.as_str())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .collect();
                    if !models.is_empty() {
                        cfg.models = models;
                        touched = true;
                    }
                }
                if let Some(value) = command.get("api_key_env").and_then(|v| v.as_str()) {
                    cfg.api_key_env = value.trim().to_string();
                    cfg.api_key = None;
                    touched = true;
                } else if let Some(value) = command.get("api_key").and_then(|v| v.as_str()) {
                    cfg.api_key = Some(value.trim().to_string());
                    touched = true;
                }
                if !touched {
                    sink.notice("error", "update_provider: nothing to update");
                    continue;
                }
                book.insert(name.clone(), cfg.clone());
                if name == provider_name {
                    match build_provider_with_key(&name, &cfg, None) {
                        Ok(next) => provider = next,
                        Err(error) => sink.notice("error", &format!("provider {name}: {error}")),
                    }
                    let next_model = cfg
                        .model
                        .clone()
                        .unwrap_or_else(|| cfg.default_model.clone());
                    model = next_model;
                    save_last_choice(&options.workspace, &provider_name, &model);
                    preferences.set_model(Some(&provider_name), &model);
                    if let Err(error) = preferences.save_workspace(&options.workspace) {
                        sink.notice("error", &error);
                    }
                }
                match persist_provider_update(&options.workspace, &name, &cfg) {
                    Ok(path) => sink.notice(
                        "info",
                        &format!("provider {name} updated (saved to {})", path.display()),
                    ),
                    Err(error) => sink.notice(
                        "error",
                        &format!("provider {name} updated in session only: {error}"),
                    ),
                }
                send_providers(&sink, &provider_name, &model, &book);
            }
            "prompt" => {
                let Some(text) = command.get("text").and_then(|v| v.as_str()) else {
                    sink.notice("error", "prompt without text");
                    continue;
                };
                if let Some((kind, arg)) = text
                    .strip_prefix('/')
                    .map(|rest| rest.split_once(' ').unwrap_or((rest.trim(), "")))
                {
                    match (kind, arg) {
                        ("mode", value) => {
                            if let Some(next) = DriveMode::parse(value) {
                                mode = next;
                                if let Some(pref_mode) = PreferenceMode::parse(mode.as_str()) {
                                    preferences.set_mode(pref_mode);
                                    if let Err(error) =
                                        preferences.save_workspace(&options.workspace)
                                    {
                                        sink.notice("error", &error);
                                    }
                                }
                                sink.send(json!({"type": "mode_changed", "mode": mode.as_str()}));
                            } else {
                                sink.notice(
                                    "error",
                                    "unknown mode (stateless|auto; basic/hybrid are internal)",
                                );
                            }
                        }
                        ("structured", _) => {
                            let auto = stateless_choice(
                                &provider_name,
                                &model,
                                provider.capabilities(),
                                &current_knobs(
                                    mode,
                                    structured_override,
                                    schemaless_override,
                                    plan,
                                    turbo,
                                    false,
                                    epoch_percent_override,
                                ),
                                preferences.model_class(&model),
                            )
                            .0;
                            let effective = structured_override.unwrap_or(auto);
                            structured_override = Some(!effective);
                            sink.notice("info", &format!("structured -> {}", !effective));
                        }
                        ("turbo", value) => {
                            turbo = match value.trim() {
                                "on" | "1" | "true" | "yes" => true,
                                "off" | "0" | "false" | "no" => false,
                                _ => !turbo,
                            };
                            preferences.set_turbo(turbo);
                            if let Err(error) = preferences.save_workspace(&options.workspace) {
                                sink.notice("error", &error);
                            }
                            sink.send(json!({"type": "turbo", "on": turbo}));
                            sink.notice(
                                "info",
                                if turbo {
                                    "⚡ TURBO — no approval prompts"
                                } else {
                                    "SAFE — bash/write/edit ask first"
                                },
                            );
                        }
                        ("epoch", value) => match value.trim().parse::<u8>() {
                            Ok(percent) => {
                                epoch_percent_override = Some(percent.clamp(1, 95));
                                let mode_name = if mode == DriveMode::Auto {
                                    "auto"
                                } else {
                                    "hybrid"
                                };
                                sink.send(json!({
                                    "type": "profile",
                                    "mode": mode_name,
                                    "label": format!(
                                        "{mode_name} ({}%)",
                                        epoch_percent_override.unwrap_or(80)
                                    ),
                                    "turbo": turbo,
                                }));
                                sink.notice(
                                    "info",
                                    &format!(
                                        "{mode_name} epoch threshold -> {}%",
                                        epoch_percent_override.unwrap_or(80)
                                    ),
                                );
                            }
                            Err(_) => sink.notice("error", "usage: /epoch 50|80 (1..=95)"),
                        },
                        ("handoff", _) | ("compact", _) => {
                            if turn.is_some() {
                                sink.notice(
                                    "error",
                                    "a turn is running — wait for it or press esc first",
                                );
                            } else {
                                match mode {
                                    DriveMode::Hybrid | DriveMode::Auto => {
                                        let has_state = stateless_memory
                                            .lock()
                                            .map(|guard| {
                                                guard.ledger.as_ref().is_some_and(|ledger| {
                                                    !ledger.confirmed_facts.is_empty()
                                                        || !ledger.touched_files.is_empty()
                                                        || !ledger.failed_attempts.is_empty()
                                                })
                                            })
                                            .unwrap_or(false);
                                        if has_state {
                                            handoff_pending = true;
                                            sink.reset_epoch_steps();
                                            sink.notice(
                                                "info",
                                                "handoff: next turn starts a fresh epoch from the state ledger",
                                            );
                                        } else {
                                            sink.notice(
                                                "info",
                                                "handoff: nothing to compact yet — the ledger is empty",
                                            );
                                        }
                                    }
                                    DriveMode::Stateless => {
                                        let mut handed = false;
                                        if let Ok(mut guard) = stateless_memory.lock() {
                                            let last = guard
                                                .recent_prompts
                                                .last()
                                                .cloned()
                                                .unwrap_or_default();
                                            if let Some(ledger) = guard.ledger.as_mut() {
                                                if !last.is_empty() {
                                                    ledger.record_confirmed_fact(format!(
                                                        "handoff: {last}"
                                                    ));
                                                }
                                                handed = true;
                                            }
                                            if handed && !last.is_empty() {
                                                guard.recent_prompts.clear();
                                                guard.recent_prompts.push(last);
                                            }
                                        }
                                        if handed {
                                            session_id = new_session_id();
                                            sink.reset_epoch_steps();
                                            sink.notice(
                                                "info",
                                                &format!(
                                                    "handoff: state ledger kept, ephemeral noise dropped — new {session_id}"
                                                ),
                                            );
                                        } else {
                                            sink.notice(
                                                "info",
                                                "handoff: nothing to compact yet — no prior turn",
                                            );
                                        }
                                    }
                                    DriveMode::Basic => {
                                        session_id = new_session_id();
                                        sink.reset_epoch_steps();
                                        sink.notice(
                                            "info",
                                            &format!("handoff: fresh transcript — {session_id}"),
                                        );
                                    }
                                }
                            }
                        }
                        ("context", _) => {
                            let ledger = match mode {
                                DriveMode::Hybrid | DriveMode::Auto => stateless_memory
                                    .lock()
                                    .ok()
                                    .and_then(|guard| guard.ledger.clone()),
                                DriveMode::Stateless => stateless_memory
                                    .lock()
                                    .ok()
                                    .and_then(|guard| guard.ledger.clone()),
                                DriveMode::Basic => None,
                            };
                            let recent_reads = match mode {
                                DriveMode::Stateless => Some(
                                    stateless_memory
                                        .lock()
                                        .map(|guard| guard.recent_reads.len())
                                        .unwrap_or(0),
                                ),
                                _ => None,
                            };
                            let knobs = current_knobs(
                                mode,
                                structured_override,
                                schemaless_override,
                                plan,
                                turbo,
                                handoff_pending,
                                epoch_percent_override,
                            );
                            sink.send(context_report(
                                &provider_name,
                                &model,
                                &provider,
                                &knobs,
                                ledger.as_ref(),
                                recent_reads,
                                preferences.model_class(&model),
                                &sink,
                            ));
                        }
                        ("model", value) if !value.is_empty() => {
                            let value = value.split('/').next_back().unwrap_or(value);
                            model = value.to_string();
                            save_last_choice(&options.workspace, &provider_name, &model);
                            sink.notice("info", &format!("model -> {model}"));
                            sink.send(json!({
                                "type": "model_class_prompt",
                                "provider": provider_name,
                                "model": model,
                                "current": preferences.model_class(&model),
                            }));
                        }
                        ("oracle-model", value) => match options.oracle.as_ref() {
                            None => sink.notice(
                                "error",
                                "oracle is not configured ([oracle] in config.toml)",
                            ),
                            Some(client) => {
                                let trimmed = value.trim();
                                if trimmed.is_empty() {
                                    sink.notice(
                                        "info",
                                        &format!(
                                            "oracle model: {} (set with /oracle-model <name>)",
                                            client
                                                .model()
                                                .unwrap_or_else(|| "(provider default)".to_string())
                                        ),
                                    );
                                } else {
                                    client.set_model(Some(trimmed.to_string()));
                                    preferences.set_oracle_model(Some(trimmed));
                                    if let Err(error) =
                                        preferences.save_workspace(&options.workspace)
                                    {
                                        sink.notice("error", &error);
                                    }
                                    sink.notice(
                                        "info",
                                        &format!("oracle model -> {trimmed} (separate from the main model)"),
                                    );
                                }
                            }
                        },
                        ("oracle", _) => match options.oracle.as_ref() {
                            None => sink.notice(
                                "error",
                                "oracle is not configured ([oracle] in config.toml)",
                            ),
                            Some(client) => sink.notice(
                                "info",
                                &format!(
                                    "oracle: {} · model {} · ask_oracle tool available",
                                    client.mode_str(),
                                    client
                                        .model()
                                        .unwrap_or_else(|| "(provider default)".to_string()),
                                ),
                            ),
                        },
                        ("class", value) => {
                            let trimmed = value.trim();
                            if trimmed.is_empty() {
                                sink.notice(
                                    "info",
                                    &format!(
                                        "model class: {} (weak|medium|strong)",
                                        preferences
                                            .model_class(&model)
                                            .map(|class| class.as_str())
                                            .unwrap_or("unset")
                                    ),
                                );
                            } else if let Some(class) = ModelClass::parse(trimmed) {
                                preferences.set_model_class(&model, Some(class));
                                if let Err(error) = preferences.save_workspace(&options.workspace) {
                                    sink.notice("error", &error);
                                }
                                sink.notice(
                                    "info",
                                    &format!("model class {model} -> {}", class.as_str()),
                                );
                                sink.send(json!({
                                    "type": "model_class",
                                    "model": model,
                                    "class": class.as_str(),
                                }));
                            } else {
                                sink.notice("error", "usage: /class weak|medium|strong|frontier");
                            }
                        }
                        ("undo", _) => {
                            if turn.is_some() {
                                sink.notice("error", "a turn is running — esc to cancel it first");
                            } else if checkpoints.is_ready() {
                                match checkpoints.rollback_last().await {
                                    Some(hash) => {
                                        sink.send(json!({"type": "rolled_back", "hash": hash}));
                                        sink.notice("info", &format!("rolled back to {hash}"));
                                    }
                                    None => sink.notice("error", "nothing to undo — no checkpoint"),
                                }
                            } else {
                                sink.notice("error", "git unavailable — /undo disabled");
                            }
                        }
                        ("redo", _) => {
                            if turn.is_some() {
                                sink.notice("error", "a turn is running — esc to cancel it first");
                            } else if checkpoints.is_ready() {
                                match checkpoints.redo_last().await {
                                    Some(hash) => {
                                        sink.send(json!({"type": "rolled_back", "hash": hash}));
                                        sink.notice("info", &format!("redone to {hash}"));
                                    }
                                    None => sink.notice("error", "nothing to redo"),
                                }
                            } else {
                                sink.notice("error", "git unavailable — /redo disabled");
                            }
                        }
                        ("checkpoints", _) => {
                            let items = checkpoints.list(10).await;
                            if items.is_empty() {
                                sink.notice(
                                    "error",
                                    "no checkpoints yet — they are created per turn",
                                );
                            } else {
                                sink.notice(
                                    "info",
                                    &format!("recent checkpoints ({}/max 20):", items.len()),
                                );
                                for (hash, subject) in &items {
                                    sink.notice("info", &format!("  {hash}  {subject}"));
                                }
                            }
                        }
                        ("plan", _) => {
                            plan = !plan;
                            sink.send(json!({"type": "plan_changed", "on": plan}));
                            sink.notice(
                                "info",
                                if plan {
                                    "plan mode ON — edit/write blocked, present a plan"
                                } else {
                                    "plan mode OFF — build"
                                },
                            );
                        }
                        ("init", _) => {
                            if turn.is_some() {
                                sink.notice("error", "a turn is running — wait for it");
                            } else {
                                let text = format!(
                                    "Analyze this project and create or refresh AGENTS.md in the                                      workspace root: read the README and key config files, detect the                                      layout, build/test/lint commands and conventions, then write a                                      concise AGENTS.md (overview, layout, commands, conventions) under                                      60 lines. If AGENTS.md already exists, update only stale parts.                                      Workspace: {}",
                                    options.workspace.display()
                                );
                                let mut ckpt_note = String::new();
                                if let Some(hash) = checkpoints.snapshot("init AGENTS.md").await {
                                    ckpt_note = format!(" · ckpt {hash}");
                                }
                                sink.notice("info", &format!("running /init…{ckpt_note}"));
                                sink.send(json!({
                                    "type": "turn_start",
                                    "prompt": "/init",
                                    "queued": false,
                                }));
                                turn = Some(spawn_turn(
                                    &options,
                                    TurnKnobs {
                                        mode,
                                        structured: structured_override,
                                        schemaless: schemaless_override,
                                        plan,
                                        turbo,
                                        handoff: std::mem::take(&mut handoff_pending),
                                        epoch_percent: epoch_percent_override,
                                    },
                                    &model,
                                    &provider,
                                    &provider_name,
                                    &sink,
                                    &session_id,
                                    stateless_memory.clone(),
                                    last_failed.clone(),
                                    &text,
                                ));
                            }
                        }
                        ("clear", _) => {
                            let aborted = if let Some(handle) = turn.take() {
                                handle.abort();
                                true
                            } else {
                                false
                            };
                            queue.clear();
                            if let Ok(mut memory) = stateless_memory.lock() {
                                memory.clear();
                            }
                            handoff_pending = false;
                            sink.reset_epoch_steps();
                            session_id = new_session_id();
                            sink.send(json!({"type": "dequeued", "count": 0}));
                            sink.notice("info", &format!("session cleared — new {session_id}"));
                            if aborted {
                                sink.send(json!({"type": "turn_done"}));
                            }
                        }
                        ("retry", _) => {
                            let retry_text = last_failed.lock().ok().and_then(|mut s| s.take());
                            match retry_text {
                                Some(text) if turn.is_none() => {
                                    sink.notice("info", "retrying failed turn");
                                    if let Some(hash) = checkpoints.snapshot(&text).await {
                                        sink.notice(
                                            "info",
                                            &format!(
                                                "running in {} mode… · ckpt {hash}",
                                                mode.as_str()
                                            ),
                                        );
                                    } else {
                                        sink.notice(
                                            "info",
                                            &format!("running in {} mode…", mode.as_str()),
                                        );
                                    }
                                    sink.send(json!({
                                        "type": "turn_start",
                                        "prompt": text,
                                        "queued": false,
                                    }));
                                    turn = Some(spawn_turn(
                                        &options,
                                        TurnKnobs {
                                            mode,
                                            structured: structured_override,
                                            schemaless: schemaless_override,
                                            plan,
                                            turbo,
                                            handoff: std::mem::take(&mut handoff_pending),
                                            epoch_percent: epoch_percent_override,
                                        },
                                        &model,
                                        &provider,
                                        &provider_name,
                                        &sink,
                                        &session_id,
                                        stateless_memory.clone(),
                                        last_failed.clone(),
                                        &text,
                                    ));
                                }
                                Some(_) => {
                                    sink.notice("error", "a turn is already running");
                                    if let Ok(mut slot) = last_failed.lock() {
                                        *slot = retry_text;
                                    }
                                }
                                None => sink.notice("info", "nothing failed — nothing to retry"),
                            }
                        }
                        ("queue_remove", arg) => {
                            let index: i64 = arg.trim().parse().unwrap_or(-2);
                            match queue_remove_by_index(&mut queue, index) {
                                Some(what) => {
                                    sink.send(queue_state(&queue));
                                    sink.notice("info", &format!("removed from queue: {what}"));
                                }
                                None => sink.notice("error", "no such queue index"),
                            }
                        }
                        ("queue_pop", _) => match queue.pop_back() {
                            Some(text) => {
                                sink.send(queue_state(&queue));
                                sink.send(json!({"type": "queue_popped", "text": text}));
                            }
                            None => sink.notice("info", "queue is empty"),
                        },
                        ("invalid", reason) => sink.notice("error", reason),
                        _ => {}
                    }
                    continue;
                }
                if turn.is_some() {
                    queue.push_back(text.to_string());
                    sink.send(json!({
                        "type": "queued",
                        "count": queue.len(),
                        "items": queue.iter().take(10).cloned().collect::<Vec<_>>(),
                    }));
                    continue;
                }
                let mut ckpt_note = String::new();
                if let Some(hash) = checkpoints.snapshot(text).await {
                    ckpt_note = format!(" · ckpt {hash}");
                }
                sink.notice(
                    "info",
                    &format!("running in {} mode…{ckpt_note}", mode.as_str()),
                );
                sink.send(json!({
                    "type": "turn_start",
                    "prompt": text,
                    "queued": false,
                }));
                turn = Some(spawn_turn(
                    &options,
                    TurnKnobs {
                        mode,
                        structured: structured_override,
                        schemaless: schemaless_override,
                        plan,
                        turbo,
                        handoff: std::mem::take(&mut handoff_pending),
                        epoch_percent: epoch_percent_override,
                    },
                    &model,
                    &provider,
                    &provider_name,
                    &sink,
                    &session_id,
                    stateless_memory.clone(),
                    last_failed.clone(),
                    text,
                ));
            }
            other => {
                sink.notice("error", &format!("unknown command type: {other}"));
            }
        }
    }
    if let Some(handle) = turn.take() {
        handle.abort();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_one_turn(
    options: &DriveOptions,
    knobs: &TurnKnobs,
    model: &str,
    provider: &Arc<dyn LlmProvider>,
    provider_name: &str,
    sink: &DriveSink,
    session_id: &str,
    stateless_memory: &Arc<Mutex<StatelessMemory>>,
    prompt: &str,
    subagent: Option<Arc<dyn crate::tools::dispatcher::SubagentRunner>>,
) -> Result<crate::modes::RunOutcome, String> {
    let sessions_dir = crate::core::config::data_dir().join("sessions");
    let mut transcript = JsonlTranscript::new(session_id, &sessions_dir)
        .map_err(|e| format!("cannot open transcript: {e}"))?;
    let mut registry = ToolRegistry::new(&options.workspace);
    registry.set_hashline_legacy(options.hashline_legacy);
    registry.set_approvals(!knobs.turbo);
    registry.set_plan_mode(knobs.plan);
    registry.set_session(session_id);
    let loaded_config = Config::load();
    registry.set_hooks(loaded_config.hooks.clone());
    if !loaded_config.mcp.is_empty() {
        let mcp = crate::mcp::McpManager::connect_all(loaded_config.mcp.clone()).await;
        let statuses = mcp.statuses().await;
        sink.send(json!({
            "type": "mcp_status",
            "servers": statuses.iter().map(|status| status.to_json()).collect::<Vec<_>>(),
        }));
        registry.set_mcp(std::sync::Arc::new(mcp));
    }
    if let Some(client) = options.oracle.clone() {
        registry.set_oracle(client);
    }
    if let Some(runner) = subagent {
        registry.set_subagent(runner);
    }
    let model_class = Preferences::load(&options.workspace).model_class(model);
    let sys = crate::modes::instructions::build_turn_prompt_with(
        &options.workspace,
        knobs.plan,
        session_id,
        options.hashline_legacy,
    );
    let label = profile_label(
        knobs.mode,
        provider_name,
        model,
        provider.capabilities(),
        knobs,
        model_class,
    );
    sink.send(json!({
        "type": "profile",
        "mode": knobs.mode.as_str(),
        "label": label,
        "turbo": knobs.turbo,
    }));
    match knobs.mode {
        DriveMode::Basic => {
            let config = crate::modes::loop_basic::BasicLoopConfig {
                model: model.to_string(),
                workspace_root: options.workspace.clone(),
                max_steps: options.max_steps.max(1),
                system_prompt: Some(sys),
                temperature: None,
                num_ctx: None,
            };
            crate::modes::loop_basic::run_basic_loop(
                provider.as_ref(),
                &registry,
                sink,
                &mut transcript,
                &config,
                prompt,
            )
            .await
            .map_err(|e| e.to_string())
        }
        DriveMode::Stateless => {
            let (structured, schemaless, _) = stateless_choice(
                provider_name,
                model,
                provider.capabilities(),
                knobs,
                model_class,
            );
            let mut config =
                crate::modes::stateless::StatelessConfig::new(model, &options.workspace);
            let loaded = Config::load();
            config.model_profiles = loaded.model_profiles.clone();
            config.model_class = model_class;
            config.oracle = options.oracle.clone();
            config.max_step_retries = loaded.modes.stateless.max_step_retries;
            config.prune_tool_results = loaded.modes.stateless.prune_tool_results;
            config.max_steps = options.max_steps.max(1);
            config.schemaless = schemaless;
            config.structured = structured;
            config.system_prompt = Some(crate::modes::stateless::stateless_header_from_with(
                sys.clone(),
                schemaless,
                options.hashline_legacy,
            ));
            run_stateless_loop_with_memory(
                provider.as_ref(),
                &registry,
                sink,
                &mut transcript,
                &config,
                prompt,
                Some(stateless_memory),
            )
            .await
            .map_err(|e| e.to_string())
        }
        DriveMode::Hybrid | DriveMode::Auto => {
            let auto = knobs.mode == DriveMode::Auto;
            if knobs.structured == Some(true) {
                sink.notice(
                    "info",
                    "structured pipeline is only available in stateless mode; running auto without it",
                );
            }
            let mut config = crate::modes::hybrid::HybridConfig::new(model, &options.workspace)
                .with_max_steps(options.max_steps.max(1))
                .with_auto(auto);
            let loaded = Config::load();
            config.model_profiles = loaded.model_profiles.clone();
            config.model_class = model_class;
            config.prune_tool_results = loaded.modes.hybrid.prune_tool_results;
            config.checkpoint_compaction = loaded.modes.hybrid.checkpoint_compaction;
            config.native_compaction = loaded.modes.hybrid.native_compaction;
            config.oracle = options.oracle.clone().map(|client| {
                crate::modes::hybrid::OracleHandle::new(
                    client as Arc<dyn crate::modes::hybrid::OracleAdvisor>,
                )
            });
            config.schemaless = knobs
                .schemaless
                .unwrap_or(!provider.capabilities().supports_native_tools);
            let percent = knobs.epoch_percent.unwrap_or(if auto {
                crate::modes::hybrid::default_auto_epoch_percent(
                    provider.capabilities().max_context_tokens,
                )
            } else {
                crate::modes::hybrid::DEFAULT_EPOCH_PERCENT
            });
            config = config.with_epoch_percent(percent);
            config.system_prompt = Some(format!("{sys}{}", crate::modes::hybrid::HYBRID_SUFFIX));
            config.start_new_epoch = knobs.handoff;
            let (mut ledger, carried_reads) = {
                let mut guard = stateless_memory.lock().unwrap_or_else(|e| e.into_inner());
                let reads: Vec<crate::core::context::ContextSlice> = guard
                    .working_set
                    .iter()
                    .chain(guard.recent_reads.iter())
                    .take(6)
                    .cloned()
                    .collect();
                (guard.ledger.take(), reads)
            };
            config.carried_reads = carried_reads;
            let outcome = crate::modes::hybrid::run_hybrid_loop(
                provider.as_ref(),
                &registry,
                sink,
                &mut transcript,
                &config,
                prompt,
                &mut ledger,
            )
            .await;
            if let Ok(mut guard) = stateless_memory.lock() {
                guard.ledger = ledger;
            }
            outcome.map_err(|e| e.to_string())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn context_report(
    provider_name: &str,
    model: &str,
    provider: &Arc<dyn LlmProvider>,
    knobs: &TurnKnobs,
    ledger: Option<&StateLedger>,
    recent_reads: Option<usize>,
    model_class: Option<ModelClass>,
    sink: &DriveSink,
) -> serde_json::Value {
    let label = profile_label(
        knobs.mode,
        provider_name,
        model,
        provider.capabilities(),
        knobs,
        model_class,
    );
    let rendered = ledger
        .map(|ledger| ledger.render_compact())
        .unwrap_or_default();
    let chars = rendered.chars().count();
    let tokens = chars / 4;
    let (uncached, cached, output) = sink.usage_totals();
    let price = Config::load()
        .pricing
        .get(model)
        .map(|p| (p.input, p.cached, p.output))
        .or_else(|| {
            crate::bench::ModelPricing::builtin_for_model(model)
                .map(|p| (p.input_per_1m, p.cached_per_1m, p.output_per_1m))
        })
        .unwrap_or((0.0, 0.0, 0.0));
    let cost = (uncached as f64 * price.0 + cached as f64 * price.1 + output as f64 * price.2)
        / 1_000_000.0;
    let cost_text = if cost > 0.0 {
        format!("${cost:.4}")
    } else if provider.is_local() {
        "free (local)".to_string()
    } else {
        "n/a (no pricing)".to_string()
    };
    let approval = if knobs.turbo {
        "⚡ turbo (no ask)"
    } else {
        "safe (ask)"
    };
    let profile = crate::core::model_profiles::resolve_model_profile(
        model,
        Some(provider.capabilities().max_context_tokens),
        provider.is_local(),
        &Config::load().model_profiles,
        model_class,
    );
    let mut lines = vec![
        format!("mode: {label} · {approval}"),
        format!(
            "model: {model} · window {} · max out {} · tools {} · cache {}",
            profile.context_window,
            profile.max_output_tokens,
            if profile.supports_tools { "yes" } else { "no" },
            if profile.supports_prompt_cache {
                "yes"
            } else {
                "no"
            },
        ),
        format!(
            "ledger: ~{tokens} tokens ({chars} chars) · recent reads: {}",
            recent_reads
                .map(|count| count.to_string())
                .unwrap_or_else(|| "auto".to_string())
        ),
        format!(
            "epoch: {} steps · session: {} steps",
            sink.epoch_steps(),
            sink.steps_total()
        ),
        format!(
            "usage: uncached {uncached} · cached {cached} · output {output} · cost {cost_text}"
        ),
    ];
    if let Some(stats) = sink.last_context_stats() {
        let tiers = stats
            .slices
            .iter()
            .map(|tier| format!("{}={}×{}", tier.tier, tier.count, tier.tokens))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "last packet: step {} · budget {} · used ~{} tokens · level {}",
            stats.step, stats.packet_budget, stats.packet_used_tokens, stats.budget_level,
        ));
        if !tiers.is_empty() {
            lines.push(format!("tiers: {tiers}"));
        }
    }
    json!({"type": "context", "lines": lines, "label": label})
}

fn new_session_id() -> String {
    format!(
        "cli-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    )
}

pub async fn run_stdio(
    options: DriveOptions,
    primary: Arc<dyn LlmProvider>,
    fallbacks: Vec<Arc<dyn LlmProvider>>,
) -> Result<(), String> {
    let (sink, rx) = DriveSink::channel();
    let stdout = tokio::io::stdout();
    sink.attach(rx, stdout);
    let reader = BufReader::new(tokio::io::stdin());
    drive_loop(reader, sink, options, primary, fallbacks).await;
    Ok(())
}

fn send_providers(
    sink: &DriveSink,
    current: &str,
    model: &str,
    book: &HashMap<String, ProviderConfig>,
) {
    let mut names: Vec<&String> = book.keys().collect();
    names.sort();
    let items: Vec<serde_json::Value> = names
        .iter()
        .map(|name| {
            let cfg = &book[name.as_str()];
            json!({
                "name": name.as_str(),
                "kind": kind_str(cfg.kind),
                "model": cfg.model.clone().unwrap_or_else(|| cfg.default_model.clone()),
                "base_url": cfg.base_url.clone().unwrap_or_default(),
                "models": cfg.models.clone(),
            })
        })
        .collect();
    sink.send(json!({"type": "providers", "current": current, "model": model, "items": items}));
}

fn kind_str(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::OpenAiCompat => "openai-compat",
        ProviderKind::Gemini => "gemini",
        ProviderKind::Anthropic => "anthropic",
    }
}

async fn discover_provider_models(cfg: &ProviderConfig) -> Result<Vec<String>, String> {
    let base = cfg
        .base_url
        .clone()
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string();
    if base.is_empty() {
        return Err("base url is empty".to_string());
    }
    let api_key = cfg
        .api_key
        .clone()
        .or_else(|| std::env::var(&cfg.api_key_env).ok())
        .filter(|value| !value.trim().is_empty());

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|error| format!("http client: {error}"))?;

    if cfg.kind == ProviderKind::Anthropic {
        let url = format!("{base}/v1/models");
        let mut request = client.get(&url).header("anthropic-version", "2023-06-01");
        if let Some(key) = &api_key {
            request = request.header("x-api-key", key);
        }
        if let Ok(response) = request.send().await
            && let Ok(value) = response.json::<serde_json::Value>().await
        {
            let models = parse_model_ids(&value);
            if !models.is_empty() {
                return Ok(models);
            }
        }
    }

    if cfg.kind == ProviderKind::Gemini
        && let Some(key) = &api_key
    {
        let url = format!("{base}/models?key={key}");
        if let Ok(response) = client.get(&url).send().await
            && let Ok(value) = response.json::<serde_json::Value>().await
        {
            let models = parse_model_ids(&value);
            if !models.is_empty() {
                return Ok(models);
            }
        }
    }

    for path in ["/models", "/api/tags"] {
        let url = format!("{base}{path}");
        let mut request = client.get(&url);
        if let Some(key) = &api_key {
            request = request.bearer_auth(key);
        }
        let Ok(response) = request.send().await else {
            continue;
        };
        let Ok(value) = response.json::<serde_json::Value>().await else {
            continue;
        };
        let models = parse_model_ids(&value);
        if !models.is_empty() {
            return Ok(models);
        }
    }

    Err("no models discovered (endpoint did not return a model list)".to_string())
}

fn parse_model_ids(value: &serde_json::Value) -> Vec<String> {
    value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|m| {
                    m.get("id")
                        .or_else(|| m.get("name"))
                        .and_then(|s| s.as_str())
                        // Gemini lists models as "models/<name>"; keep the
                        // bare name everywhere (display, preferences, resolve).
                        .map(|s| s.strip_prefix("models/").unwrap_or(s).to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn test_provider_url(
    kind_str: &str,
    base_url: &str,
    key: Option<&str>,
) -> (bool, String, Vec<String>) {
    let base = base_url.trim_end_matches('/').to_string();
    if base.is_empty() {
        return (false, "empty base url".to_string(), Vec::new());
    }
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6))
        .build()
    {
        Ok(client) => client,
        Err(error) => return (false, format!("http client: {error}"), Vec::new()),
    };
    let kind = ProviderKind::from_alias(kind_str);
    if kind == Some(ProviderKind::Anthropic) {
        let url = format!("{base}/v1/models");
        match client
            .get(&url)
            .header("anthropic-version", "2023-06-01")
            .header("x-api-key", key.unwrap_or("probe"))
            .send()
            .await
        {
            Ok(response) => {
                let status = response.status();
                let mut models = Vec::new();
                if let Ok(value) = response.json::<serde_json::Value>().await {
                    models = parse_model_ids(&value);
                }
                if status.is_success() || key.is_none() {
                    (true, format!("reachable ({status})"), models)
                } else {
                    (false, format!("{status}: check the api key"), models)
                }
            }
            Err(error) => (false, format!("{url}: {error}"), Vec::new()),
        }
    } else {
        let mut last: Option<(reqwest::StatusCode, &str)> = None;
        for path in ["/models", "/api/tags"] {
            let mut url = format!("{base}{path}");
            let mut request = client.get(&url);
            match kind {
                Some(ProviderKind::Gemini) => {
                    if let Some(key) = key {
                        url = format!("{url}?key={key}");
                    }
                    request = client.get(&url);
                }
                _ => {
                    if let Some(key) = key {
                        request = request.bearer_auth(key);
                    }
                }
            }
            let Ok(response) = request.send().await else {
                continue;
            };
            let status = response.status();
            let mut models = Vec::new();
            if let Ok(value) = response.json::<serde_json::Value>().await {
                models = parse_model_ids(&value);
            }
            if status.is_success() {
                return (true, format!("reachable ({status}) via {path}"), models);
            }
            if key.is_some()
                && (status == reqwest::StatusCode::UNAUTHORIZED
                    || status == reqwest::StatusCode::FORBIDDEN)
            {
                return (false, format!("{status}: check the api key"), models);
            }
            last = Some((status, path));
        }
        match last {
            Some((status, path)) => (
                true,
                if key.is_none() {
                    format!("reachable ({status}) via {path} · paste the key to list models")
                } else {
                    format!("reachable ({status}) via {path}")
                },
                Vec::new(),
            ),
            None => (
                false,
                format!("{base}: unreachable (timeout/refused)"),
                Vec::new(),
            ),
        }
    }
}

fn persist_provider(
    _workspace: &std::path::Path,
    name: &str,
    cfg: &ProviderConfig,
) -> Result<std::path::PathBuf, String> {
    let dir = crate::core::config::data_dir();
    let path = dir.join("config.toml");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing.contains(&format!("[providers.{name}]")) {
        return Err("section already exists".to_string());
    }
    let section = format!("\n{}", provider_section(name, cfg));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| e.to_string())?;
    file.write_all(section.as_bytes())
        .map_err(|e| e.to_string())?;
    // The section can hold a plaintext api_key: owner-only from now on.
    let _ = crate::core::secrets::restrict_file(&path);
    Ok(path)
}

fn toml_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The `[providers.<name>]` section written back to config.toml.
fn provider_section(name: &str, cfg: &ProviderConfig) -> String {
    let mut section = format!(
        "[providers.{name}]\nkind = \"{}\"\nbase_url = \"{}\"\napi_key_env = \"{}\"\nmodel = \"{}\"\n",
        kind_str(cfg.kind),
        toml_escape(&cfg.base_url.clone().unwrap_or_default()),
        toml_escape(&cfg.api_key_env),
        toml_escape(
            &cfg.model
                .clone()
                .unwrap_or_else(|| cfg.default_model.clone())
        ),
    );
    if let Some(key) = cfg.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
        section.push_str(&format!("api_key = \"{}\"\n", toml_escape(key)));
    }
    if !cfg.models.is_empty() {
        let list = cfg
            .models
            .iter()
            .map(|model| format!("\"{}\"", toml_escape(model)))
            .collect::<Vec<_>>()
            .join(", ");
        section.push_str(&format!("models = [{list}]\n"));
    }
    section
}

/// Replace a top-level `[header]` section, keeping every other line intact.
fn replace_toml_section(document: &str, header: &str, replacement: &str) -> Option<String> {
    let lines: Vec<&str> = document.lines().collect();
    let start = lines.iter().position(|line| line.trim() == header)?;
    let mut end = lines.len();
    for (index, line) in lines.iter().enumerate().skip(start + 1) {
        if line.trim_start().starts_with('[') {
            end = index;
            break;
        }
    }
    let mut out = String::new();
    for line in &lines[..start] {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(replacement);
    if !replacement.ends_with('\n') {
        out.push('\n');
    }
    for line in &lines[end..] {
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

fn persist_provider_update(
    workspace: &std::path::Path,
    name: &str,
    cfg: &ProviderConfig,
) -> Result<std::path::PathBuf, String> {
    // Edit the file that already defines this provider (highest priority
    // first), so the change is not shadowed by a lower-priority copy.
    let header = format!("[providers.{name}]");
    let mut path = crate::core::config::data_dir().join("config.toml");
    for candidate in [
        crate::core::config::home_config_path(),
        workspace.join(".trine/config.toml"),
    ] {
        if let Ok(text) = std::fs::read_to_string(&candidate)
            && text.contains(&header)
        {
            path = candidate;
            break;
        }
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let section = provider_section(name, cfg);
    let document = match replace_toml_section(&existing, &header, &section) {
        Some(document) => document,
        None => format!("{}\n{}", existing.trim_end(), section),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, document).map_err(|e| e.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn parse_model_ids_strips_gemini_prefix() {
        let value = serde_json::json!({
            "models": [
                {"name": "models/gemini-2.0-flash"},
                {"name": "models/gemini-2.5-pro"},
                {"id": "deepseek-chat"}
            ]
        });
        let models = parse_model_ids(&value);
        assert_eq!(
            models,
            vec!["gemini-2.0-flash", "gemini-2.5-pro", "deepseek-chat"]
        );
    }

    #[test]
    fn last_choice_roundtrip_and_garbage() {
        let _env = crate::core::config::test_env_lock().blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var("TRINE_DATA_DIR", dir.path());
        }
        assert!(load_last_choice(dir.path()).is_none(), "no file yet");
        save_last_choice(dir.path(), "ollama", "nemotron-3.5-bolt:e4b");
        let (provider, model) = load_last_choice(dir.path()).expect("restored");
        assert_eq!(provider, "ollama");
        assert_eq!(model, "nemotron-3.5-bolt:e4b");
        std::fs::write(dir.path().join("last-model.toml"), "not toml at all \x00").unwrap();
        assert!(load_last_choice(dir.path()).is_none(), "garbage tolerated");
    }

    use super::*;
    use crate::core::types::{ContentBlock, Message, ProviderError, Role, StopReason};
    use crate::providers::{ProviderCapabilities, ProviderRequest, ProviderStream, StreamEvent};
    use futures_util::stream;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn replace_toml_section_keeps_other_sections() {
        let document = "[providers.a]\nkind = \"openai-compat\"\n\n[providers.b]\nkind = \"gemini\"\n\n[modes.hybrid]\nepoch_percent = 50\n";
        let replacement = "[providers.b]\nkind = \"anthropic\"\nmodel = \"claude\"\n";
        let updated = replace_toml_section(document, "[providers.b]", replacement).expect("found");
        assert!(updated.contains("[providers.a]"));
        assert!(updated.contains("[modes.hybrid]"));
        assert!(updated.contains("kind = \"anthropic\""));
        assert!(!updated.contains("kind = \"gemini\""));
        assert_eq!(
            updated.matches("[providers.b]").count(),
            1,
            "section replaced, not duplicated"
        );
    }

    #[test]
    fn replace_toml_section_returns_none_when_missing() {
        assert!(replace_toml_section("[providers.a]\n", "[providers.z]", "x").is_none());
    }

    #[test]
    fn provider_section_writes_models_and_key() {
        let mut cfg = ProviderConfig::new(
            ProviderKind::OpenAiCompat,
            Some("https://api.example.com/v1".to_string()),
            "EXAMPLE_API_KEY".to_string(),
            "model-a".to_string(),
            5,
        );
        cfg.model = Some("model-a".to_string());
        cfg.models = vec!["model-a".to_string(), "model-b".to_string()];
        cfg.api_key = Some("sk-test".to_string());
        let section = provider_section("example", &cfg);
        assert!(section.starts_with("[providers.example]\n"));
        assert!(section.contains("models = [\"model-a\", \"model-b\"]"));
        assert!(section.contains("api_key = \"sk-test\""));
        let parsed: toml::Value = toml::from_str(&section).expect("valid toml");
        assert_eq!(
            parsed["providers"]["example"]["base_url"].as_str(),
            Some("https://api.example.com/v1")
        );
    }

    #[test]
    fn drive_mode_parses_known_values() {
        assert_eq!(DriveMode::parse("stateless"), Some(DriveMode::Stateless));
        assert_eq!(DriveMode::parse("auto"), Some(DriveMode::Auto));
        assert!(DriveMode::Auto.is_hybrid_family());
        assert_eq!(DriveMode::parse("nope"), None);
    }

    fn test_options(workspace: PathBuf) -> DriveOptions {
        unsafe {
            std::env::set_var("TRINE_DATA_DIR", workspace.join(".trine"));
        }
        DriveOptions {
            mode: DriveMode::Basic,
            structured: false,
            schemaless: false,
            turbo: false,
            epoch_percent: None,
            hashline_legacy: false,
            provider: "mock".to_string(),
            model: "mock-model".to_string(),
            workspace,
            max_steps: 4,
            provider_config: ProviderConfig::new(
                ProviderKind::OpenAiCompat,
                None,
                "MOCK_KEY".to_string(),
                "mock-model".to_string(),
                5,
            ),
            oracle: None,
        }
    }

    struct ApprovalMockProvider {
        sink: Arc<DriveSink>,
        calls: AtomicUsize,
        caps: ProviderCapabilities,
    }

    impl ApprovalMockProvider {
        fn new(sink: Arc<DriveSink>) -> Self {
            Self {
                sink,
                calls: AtomicUsize::new(0),
                caps: ProviderCapabilities::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for ApprovalMockProvider {
        fn id(&self) -> &str {
            "mock"
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }

        async fn stream(&self, _req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
            use futures_util::StreamExt as _;
            let step = self.calls.fetch_add(1, Ordering::SeqCst);
            let sink = self.sink.clone();
            let stream = stream::once(async move {
                let (tx, rx) = oneshot::channel();
                sink.emit(AgentEvent::ApprovalRequired {
                    id: format!("app_{step}"),
                    command: "echo ok".to_string(),
                    detail: None,
                    reply: tx,
                });
                let allowed = rx.await.unwrap_or(false);
                let text = if allowed { "approved" } else { "denied" };
                stream::iter(vec![
                    StreamEvent::TextDelta(text.to_string()),
                    StreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                        message: Message {
                            role: Role::Assistant,
                            content: vec![ContentBlock::Text {
                                text: text.to_string(),
                            }],
                            tool_calls: None,
                        },
                    },
                ])
            })
            .flatten();
            Ok(Box::pin(stream))
        }
    }

    struct ScriptedMockProvider {
        replies: Mutex<std::collections::VecDeque<Message>>,
        requests: Mutex<Vec<ProviderRequest>>,
        caps: ProviderCapabilities,
    }

    impl ScriptedMockProvider {
        fn new(replies: Vec<Message>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
                caps: ProviderCapabilities::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for ScriptedMockProvider {
        fn id(&self) -> &str {
            "mock"
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }

        async fn stream(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
            self.requests.lock().unwrap().push(req);
            let message = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".to_string(),
                    }],
                    tool_calls: None,
                });
            Ok(Box::pin(stream::iter(vec![StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                message,
            }])))
        }
    }

    fn assistant_text(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            tool_calls: None,
        }
    }

    fn write_tool_turn(path: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: Some(vec![crate::core::types::ToolCall {
                id: "call_write".to_string(),
                name: "write".to_string(),
                arguments: serde_json::json!({"path": path, "content": "hi\n"}),
                raw_arguments: None,
                thought_signature: None,
            }]),
        }
    }

    #[tokio::test]
    async fn drive_turbo_skips_approvals_for_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(32768);
        let (sink, rx) = DriveSink::channel();
        sink.attach(rx, server_out);

        let provider: Arc<dyn LlmProvider> = Arc::new(ScriptedMockProvider::new(vec![
            write_tool_turn("a.txt"),
            assistant_text("written"),
        ]));
        let _env = crate::core::config::test_env_lock().lock().await;
        let mut opts = test_options(dir.path().to_path_buf());
        opts.mode = DriveMode::Stateless;
        opts.turbo = true;
        let loop_task = tokio::spawn(drive_loop(
            BufReader::new(server_in),
            sink,
            opts,
            provider,
            Vec::new(),
        ));

        let mut writer = client_in;
        let mut lines = BufReader::new(client_out).lines();
        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"create a.txt\"}\n")
            .await
            .unwrap();
        let mut saw_approval = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let line = tokio::time::timeout_at(deadline, lines.next_line())
                .await
                .expect("turn must finish in turbo mode")
                .unwrap()
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            if value["type"] == "approval" {
                saw_approval = true;
            }
            if value["type"] == "turn_done" {
                break;
            }
        }
        assert!(!saw_approval, "turbo must never ask for approval");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "hi\n"
        );
        writer.write_all(b"{\"type\":\"quit\"}\n").await.unwrap();
        loop_task.await.unwrap();
    }

    #[tokio::test]
    async fn drive_safe_asks_before_a_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(32768);
        let (sink, rx) = DriveSink::channel();
        sink.attach(rx, server_out);

        let provider: Arc<dyn LlmProvider> = Arc::new(ScriptedMockProvider::new(vec![
            write_tool_turn("b.txt"),
            assistant_text("written"),
        ]));
        let _env = crate::core::config::test_env_lock().lock().await;
        let mut opts = test_options(dir.path().to_path_buf());
        opts.mode = DriveMode::Stateless;
        opts.turbo = false;
        let loop_task = tokio::spawn(drive_loop(
            BufReader::new(server_in),
            sink,
            opts,
            provider,
            Vec::new(),
        ));

        let mut writer = client_in;
        let mut lines = BufReader::new(client_out).lines();
        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"create b.txt\"}\n")
            .await
            .unwrap();
        let approval = read_until(&mut lines, |v| v["type"] == "approval")
            .await
            .expect("safe mode must ask before write");
        let id = approval["id"].as_str().unwrap().to_string();
        writer
            .write_all(
                format!("{{\"type\":\"approval\",\"id\":\"{id}\",\"allow\":true}}\n").as_bytes(),
            )
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "turn_done")
            .await
            .expect("turn finishes after approval");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "hi\n"
        );
        writer.write_all(b"{\"type\":\"quit\"}\n").await.unwrap();
        loop_task.await.unwrap();
    }

    #[tokio::test]
    async fn drive_stateless_remembers_previous_turn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "let timeout = 5;\n").unwrap();
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(65536);
        let (sink, rx) = DriveSink::channel();
        sink.attach(rx, server_out);

        let read_turn = Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: Some(vec![crate::core::types::ToolCall {
                id: "call_read".to_string(),
                name: "read".to_string(),
                arguments: serde_json::json!({"path": "a.txt"}),
                raw_arguments: None,
                thought_signature: None,
            }]),
        };
        let provider = Arc::new(ScriptedMockProvider::new(vec![
            read_turn,
            assistant_text("the timeout lives in a.txt"),
            assistant_text("raised the timeout"),
        ]));
        let provider_dyn: Arc<dyn LlmProvider> = provider.clone();
        let _env = crate::core::config::test_env_lock().lock().await;
        let mut opts = test_options(dir.path().to_path_buf());
        opts.mode = DriveMode::Stateless;
        opts.turbo = true;
        let loop_task = tokio::spawn(drive_loop(
            BufReader::new(server_in),
            sink,
            opts,
            provider_dyn,
            Vec::new(),
        ));

        let mut writer = client_in;
        let mut lines = BufReader::new(client_out).lines();
        writer
            .write_all("{\"type\":\"prompt\",\"text\":\"посмотри a.txt\"}\n".as_bytes())
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "turn_done")
            .await
            .expect("turn 1 finishes");
        writer
            .write_all("{\"type\":\"prompt\",\"text\":\"поправь там таймаут\"}\n".as_bytes())
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "turn_done")
            .await
            .expect("turn 2 finishes");

        let packet = {
            let requests = provider.requests.lock().unwrap();
            requests
                .last()
                .expect("turn 2 request")
                .messages
                .iter()
                .flat_map(|message| message.content.iter())
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        };
        assert!(
            packet.contains("посмотри a.txt"),
            "turn 2 must remember turn 1: {packet}"
        );
        assert!(
            packet.contains("## FileLines: a.txt"),
            "turn 2 must keep the recent read: {packet}"
        );
        writer.write_all(b"{\"type\":\"quit\"}\n").await.unwrap();
        loop_task.await.unwrap();
    }

    #[tokio::test]
    async fn drive_carries_state_from_stateless_to_auto() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "let timeout = 5;\n").unwrap();
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(65536);
        let (sink, rx) = DriveSink::channel();
        sink.attach(rx, server_out);

        let read_turn = Message {
            role: Role::Assistant,
            content: vec![],
            tool_calls: Some(vec![crate::core::types::ToolCall {
                id: "call_read".to_string(),
                name: "read".to_string(),
                arguments: serde_json::json!({"path": "a.txt"}),
                raw_arguments: None,
                thought_signature: None,
            }]),
        };
        let provider = Arc::new(ScriptedMockProvider::new(vec![
            read_turn,
            assistant_text("the timeout lives in a.txt"),
            assistant_text("continued in auto"),
        ]));
        let provider_dyn: Arc<dyn LlmProvider> = provider.clone();
        let _env = crate::core::config::test_env_lock().lock().await;
        let mut opts = test_options(dir.path().to_path_buf());
        opts.mode = DriveMode::Stateless;
        opts.turbo = true;
        let loop_task = tokio::spawn(drive_loop(
            BufReader::new(server_in),
            sink,
            opts,
            provider_dyn,
            Vec::new(),
        ));

        let mut writer = client_in;
        let mut lines = BufReader::new(client_out).lines();
        writer
            .write_all("{\"type\":\"prompt\",\"text\":\"look at a.txt\"}\n".as_bytes())
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "turn_done")
            .await
            .expect("stateless turn finishes");
        writer
            .write_all("{\"type\":\"prompt\",\"text\":\"/mode auto\"}\n".as_bytes())
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "mode_changed")
            .await
            .expect("mode switches to auto");
        writer
            .write_all("{\"type\":\"prompt\",\"text\":\"continue\"}\n".as_bytes())
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "turn_done")
            .await
            .expect("auto turn finishes");
        writer.write_all(b"{\"type\":\"quit\"}\n").await.unwrap();
        loop_task.await.unwrap();

        let requests = provider.requests.lock().unwrap();
        let last = requests.last().expect("auto turn request");
        let packet = last
            .messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            packet.contains("CARRIED CONTEXT"),
            "auto must inherit the stateless working set: {packet}"
        );
        assert!(
            packet.contains("a.txt"),
            "auto must inherit the stateless ledger/reads: {packet}"
        );
    }

    #[tokio::test]
    async fn drive_protocol_reports_turbo_epoch_context_and_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(16384);
        let (sink, rx) = DriveSink::channel();
        sink.attach(rx, server_out);

        let provider: Arc<dyn LlmProvider> = Arc::new(ScriptedMockProvider::new(Vec::new()));
        let _env = crate::core::config::test_env_lock().lock().await;
        let mut opts = test_options(dir.path().to_path_buf());
        opts.mode = DriveMode::Hybrid;
        opts.turbo = false;
        opts.epoch_percent = Some(80);
        let loop_task = tokio::spawn(drive_loop(
            BufReader::new(server_in),
            sink,
            opts,
            provider,
            Vec::new(),
        ));

        let mut writer = client_in;
        let mut lines = BufReader::new(client_out).lines();

        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"/turbo on\"}\n")
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "turbo" && v["on"] == true)
            .await
            .expect("turbo turned on");

        writer.write_all(b"{\"type\":\"turbo\"}\n").await.unwrap();
        let turbo = read_until(&mut lines, |v| v["type"] == "turbo" && v["on"] == false)
            .await
            .expect("turbo toggle back to safe");
        assert_eq!(turbo["on"], serde_json::json!(false));

        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"/epoch 50\"}\n")
            .await
            .unwrap();
        let profile = read_until(&mut lines, |v| {
            v["type"] == "profile" && v["label"] == "hybrid (50%)"
        })
        .await
        .expect("epoch override reflected in the profile label");
        assert_eq!(profile["mode"], "hybrid");

        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"/context\"}\n")
            .await
            .unwrap();
        let context = read_until(&mut lines, |v| v["type"] == "context")
            .await
            .expect("context report");
        let lines_text = context["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(lines_text.contains("mode: hybrid (50%)"), "{lines_text}");
        assert!(lines_text.contains("safe (ask)"), "{lines_text}");
        assert!(lines_text.contains("usage:"), "{lines_text}");

        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"/handoff\"}\n")
            .await
            .unwrap();
        let notice = read_until(&mut lines, |v| {
            v["type"] == "notice"
                && v["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("nothing to compact")
        })
        .await
        .expect("handoff without state reports an empty ledger");

        writer.write_all(b"{\"type\":\"quit\"}\n").await.unwrap();
        loop_task.await.unwrap();
        let _ = notice;
    }

    struct DropGuard(Arc<AtomicBool>);
    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct HangingMockProvider {
        dropped: Arc<AtomicBool>,
        caps: ProviderCapabilities,
    }

    impl HangingMockProvider {
        fn new(dropped: Arc<AtomicBool>) -> Self {
            Self {
                dropped,
                caps: ProviderCapabilities::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for HangingMockProvider {
        fn id(&self) -> &str {
            "hanging"
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            &self.caps
        }

        async fn stream(&self, _req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
            let guard = DropGuard(self.dropped.clone());
            let stream = stream::unfold(guard, |g| async move {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Some((StreamEvent::TextDelta(String::new()), g))
            });
            Ok(Box::pin(stream))
        }
    }

    async fn read_until<F>(
        lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        mut pred: F,
    ) -> Option<serde_json::Value>
    where
        F: FnMut(&serde_json::Value) -> bool,
    {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while let Ok(Ok(Some(line))) = tokio::time::timeout_at(deadline, lines.next_line()).await {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line)
                && pred(&val)
            {
                return Some(val);
            }
        }
        None
    }

    #[tokio::test]
    async fn drive_approval_roundtrip_without_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(16384);
        let (sink, rx) = DriveSink::channel();
        sink.attach(rx, server_out);

        let provider: Arc<dyn LlmProvider> = Arc::new(ApprovalMockProvider::new(sink.clone()));
        let _env = crate::core::config::test_env_lock().lock().await;
        let opts = test_options(dir.path().to_path_buf());
        let loop_task = tokio::spawn(drive_loop(
            BufReader::new(server_in),
            sink,
            opts,
            provider,
            Vec::new(),
        ));

        let mut writer = client_in;
        let mut lines = BufReader::new(client_out).lines();

        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"run 1\"}\n")
            .await
            .unwrap();
        let approval = read_until(&mut lines, |v| v["type"] == "approval")
            .await
            .expect("expected approval event 1");
        let id = approval["id"].as_str().unwrap().to_string();
        let reply = format!("{{\"type\":\"approval\",\"id\":\"{id}\",\"allow\":true}}\n");
        writer.write_all(reply.as_bytes()).await.unwrap();

        let text = read_until(&mut lines, |v| v["type"] == "text")
            .await
            .expect("expected approved text");
        assert_eq!(text["text"], "approved");
        read_until(&mut lines, |v| v["type"] == "turn_done")
            .await
            .expect("expected turn_done 1");

        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"run 2\"}\n")
            .await
            .unwrap();
        let approval = read_until(&mut lines, |v| v["type"] == "approval")
            .await
            .expect("expected approval event 2");
        let id = approval["id"].as_str().unwrap().to_string();
        let reply = format!("{{\"type\":\"approval\",\"id\":\"{id}\",\"allow\":false}}\n");
        writer.write_all(reply.as_bytes()).await.unwrap();

        let text = read_until(&mut lines, |v| v["type"] == "text")
            .await
            .expect("expected denied text");
        assert_eq!(text["text"], "denied");
        read_until(&mut lines, |v| v["type"] == "turn_done")
            .await
            .expect("expected turn_done 2");

        writer.write_all(b"{\"type\":\"quit\"}\n").await.unwrap();
        loop_task.await.unwrap();
    }

    #[tokio::test]
    async fn drive_cancel_aborts_active_turn() {
        let dir = tempfile::tempdir().unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(16384);
        let (sink, rx) = DriveSink::channel();
        sink.attach(rx, server_out);

        let provider: Arc<dyn LlmProvider> = Arc::new(HangingMockProvider::new(dropped.clone()));
        let _env = crate::core::config::test_env_lock().lock().await;
        let opts = test_options(dir.path().to_path_buf());
        let loop_task = tokio::spawn(drive_loop(
            BufReader::new(server_in),
            sink,
            opts,
            provider,
            Vec::new(),
        ));

        let mut writer = client_in;
        let mut lines = BufReader::new(client_out).lines();
        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"hang\"}\n")
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "session")
            .await
            .expect("expected session start");

        writer.write_all(b"{\"type\":\"cancel\"}\n").await.unwrap();
        let notice = read_until(&mut lines, |v| {
            v["type"] == "notice" && v["text"] == "turn cancelled"
        })
        .await
        .expect("expected turn cancelled notice");
        assert_eq!(notice["level"], "info");
        tokio::task::yield_now().await;
        assert!(dropped.load(Ordering::SeqCst), "turn must be aborted");

        writer.write_all(b"{\"type\":\"quit\"}\n").await.unwrap();
        loop_task.await.unwrap();
    }

    #[tokio::test]
    async fn drive_eof_aborts_active_turn() {
        let dir = tempfile::tempdir().unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let (client_in, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(16384);
        let (sink, rx) = DriveSink::channel();
        sink.attach(rx, server_out);

        let provider: Arc<dyn LlmProvider> = Arc::new(HangingMockProvider::new(dropped.clone()));
        let _env = crate::core::config::test_env_lock().lock().await;
        let opts = test_options(dir.path().to_path_buf());
        let loop_task = tokio::spawn(drive_loop(
            BufReader::new(server_in),
            sink,
            opts,
            provider,
            Vec::new(),
        ));

        let mut writer = client_in;
        let mut lines = BufReader::new(client_out).lines();
        writer
            .write_all(b"{\"type\":\"prompt\",\"text\":\"hang\"}\n")
            .await
            .unwrap();
        read_until(&mut lines, |v| v["type"] == "session")
            .await
            .expect("expected session start");

        drop(writer);
        tokio::time::timeout(std::time::Duration::from_secs(3), loop_task)
            .await
            .expect("drive_loop must exit on EOF")
            .unwrap();
        assert!(
            dropped.load(Ordering::SeqCst),
            "active turn must be aborted on EOF"
        );
    }
}
