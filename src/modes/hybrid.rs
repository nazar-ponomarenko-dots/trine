use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::core::context::{BUDGET_DEGRADE_PERCENT, ContextSlice, estimate_tokens};
use crate::core::events::{AgentEvent, EventSink};
use crate::core::ledger::{StateLedger, VerifyStatus};
use crate::core::transcript::JsonlTranscript;
use crate::core::types::{ContentBlock, Message, ProviderError, Role, StopReason, ToolCall, Usage};
use crate::memory::MemoryStore;
use crate::modes::loop_basic::{preview, summarize};
use crate::modes::outcome::RunOutcome;
use crate::modes::step::{execute_tool, finish_tool, stream_step};
use crate::providers::{LlmProvider, ProviderRequest};
use crate::tools::dispatcher::{ToolOutcome, ToolRegistry};
use crate::tools::exec::{self, ExecOptions};

pub const DEFAULT_EPOCH_PERCENT: u8 = 80;

/// Default epoch threshold for AUTO. A small window fills up after one or two
/// tool results, so a low threshold compacts on almost every step; a large
/// window can afford the cache-friendly 50%.
pub fn default_auto_epoch_percent(window: usize) -> u8 {
    if window <= 8_000 {
        80
    } else if window <= 32_000 {
        65
    } else {
        50
    }
}
pub const DEFAULT_MAX_STEPS: usize = crate::modes::UNLIMITED_STEPS;
/// AUTO keeps only this many head/tail lines from a tool result.
const AUTO_TOOL_HEAD_LINES: usize = 12;
const AUTO_TOOL_TAIL_LINES: usize = 12;
/// AUTO rewrites older assistant text longer than this into its summary.
const AUTO_TEXT_KEEP_CHARS: usize = 400;
/// AUTO keeps the newest N user turns verbatim. Older turns keep their user
/// prompt but every assistant message collapses to its `<summary>`, so the
/// live model context and the visible chat show the same rolling window.
const AUTO_HISTORY_KEEP_TURNS: usize = 10;
const EPOCH_DIFF_LINES: usize = 40;
pub const DEFAULT_PRESERVE_READS_TOKENS: usize = 1_200;
/// Floor for a degraded epoch threshold so tiny windows still fit the
/// ledger + one tool exchange.
const MIN_EPOCH_TOKENS: usize = 2_000;
/// Clean steps on a degraded threshold before one ladder step is won back.
const EPOCH_RECOVER_AFTER_STEPS: usize = 3;
/// Once the epoch tape reaches this share of the threshold, older tool
/// results get trimmed to their tails instead of waiting for the cliff of
/// a full compaction.
const TRIM_START_PERCENT: usize = 70;
const TRIM_KEEP_HEAD_LINES: usize = 2;
const TRIM_KEEP_TAIL_LINES: usize = 10;
/// The newest tool results always stay intact.
const TRIM_KEEP_RECENT_RESULTS: usize = 2;
/// Consecutive non-overflow provider failures before the turn is abandoned.
const MAX_STREAM_FAILURES: usize = 5;
/// Bounded verify-gate repair attempts, mirroring the stateless mode.
const MAX_VERIFY_REPAIRS: usize = 3;
/// Do not compact again until this many tool exchanges have run since the
/// last compaction. Without it a small window compacts on almost every step
/// and rewrites the cached prefix each time.
const MIN_EXCHANGES_BETWEEN_COMPACTIONS: usize = 2;
/// Even when the provider compacts server-side, the local tape is compacted
/// once it reaches this share of the window.
const NATIVE_HARD_CEILING_PERCENT: usize = 90;
/// Cap for context pulled from memory at the start of a turn.
const MAX_RETRIEVED_CHARS: usize = 6_000;
/// Oracle escalations per turn after verify failures.
const MAX_ORACLE_ESCALATIONS: usize = 2;

fn epoch_hard_ceiling(window: usize) -> usize {
    window.saturating_mul(NATIVE_HARD_CEILING_PERCENT) / 100
}

/// Whether this step may attempt a local compaction. With native compaction
/// enabled we normally let the provider do it, but not past the hard ceiling.
fn should_try_compaction(
    use_native_compaction: bool,
    at_hard_ceiling: bool,
    exchanges_since_compaction: usize,
) -> bool {
    exchanges_since_compaction >= MIN_EXCHANGES_BETWEEN_COMPACTIONS
        && (!use_native_compaction || at_hard_ceiling)
}

#[derive(Debug, Clone, PartialEq)]
pub struct HybridConfig {
    pub model: String,
    pub workspace_root: PathBuf,
    pub epoch_percent: u8,
    pub max_context_tokens: usize,
    pub max_steps: usize,
    pub system_prompt: Option<String>,
    pub verify_cmd: Option<String>,
    pub temperature: Option<f32>,
    pub num_ctx: Option<u32>,
    pub preserve_recent_reads_tokens: usize,
    pub start_new_epoch: bool,
    pub model_profiles: HashMap<String, crate::core::model_profiles::ModelProfileOverride>,
    pub model_class: Option<crate::core::model_profiles::ModelClass>,
    /// AUTO: aggressively self-summarize and keep the epoch tiny.
    pub auto: bool,
    /// Budget-aware pruning of old tool results before compaction.
    pub prune_tool_results: bool,
    /// Structured checkpoint instead of a free-form epoch summary.
    pub checkpoint_compaction: bool,
    /// Let a capable provider compact its own context when the request fits
    /// the native-compaction branch.
    pub native_compaction: bool,
    /// Speak the text protocol instead of native tool calls (weak models and
    /// endpoints without tool schemas).
    pub schemaless: bool,
    /// Oracle used to advise a repair epoch after verify failures.
    pub oracle: Option<OracleHandle>,
    /// Fresh reads carried from the other mode (stateless working set).
    pub carried_reads: Vec<ContextSlice>,
}

/// Minimal async view of the Oracle so the modes can be tested with a fake.
#[async_trait::async_trait]
pub trait OracleAdvisor: Send + Sync {
    async fn advise(&self, brief: &crate::oracle::OracleBrief) -> Option<String>;
}

#[async_trait::async_trait]
impl OracleAdvisor for crate::oracle::OracleClient {
    async fn advise(&self, brief: &crate::oracle::OracleBrief) -> Option<String> {
        self.ask_blocking(brief).await.ok()
    }
}

/// Config-friendly wrapper: `HybridConfig` derives `Debug`/`PartialEq`, which
/// a bare trait object cannot provide.
#[derive(Clone)]
pub struct OracleHandle(Arc<dyn OracleAdvisor>);

impl OracleHandle {
    pub fn new(advisor: Arc<dyn OracleAdvisor>) -> Self {
        Self(advisor)
    }

    pub async fn advise(&self, brief: &crate::oracle::OracleBrief) -> Option<String> {
        self.0.advise(brief).await
    }
}

impl std::fmt::Debug for OracleHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OracleHandle")
    }
}

impl PartialEq for OracleHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl HybridConfig {
    pub fn new(model: impl Into<String>, workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            model: model.into(),
            workspace_root: workspace_root.into(),
            epoch_percent: DEFAULT_EPOCH_PERCENT,
            max_context_tokens: 128_000,
            max_steps: DEFAULT_MAX_STEPS,
            system_prompt: None,
            verify_cmd: None,
            temperature: None,
            num_ctx: None,
            preserve_recent_reads_tokens: DEFAULT_PRESERVE_READS_TOKENS,
            start_new_epoch: false,
            model_profiles: HashMap::new(),
            model_class: None,
            auto: false,
            prune_tool_results: true,
            checkpoint_compaction: true,
            // Opt-in: providers that support it compact server-side, but the
            // harness keeps its own threshold compaction by default.
            native_compaction: false,
            schemaless: false,
            oracle: None,
            carried_reads: Vec::new(),
        }
    }

    pub fn with_auto(mut self, auto: bool) -> Self {
        self.auto = auto;
        self
    }

    /// Effective context window: the model profile wins unless the user
    /// pinned `max_context_tokens` explicitly (then the smaller of the two).
    fn effective_window(&self, profile: &crate::core::model_profiles::ModelProfile) -> usize {
        if self.max_context_tokens == HybridConfig::new("", "").max_context_tokens {
            profile.context_window
        } else {
            self.max_context_tokens.min(profile.context_window)
        }
    }

    pub fn with_epoch_percent(mut self, percent: u8) -> Self {
        self.epoch_percent = percent.clamp(1, 95);
        self
    }

    pub fn with_max_context_tokens(mut self, tokens: usize) -> Self {
        self.max_context_tokens = tokens.max(1);
        self
    }

    pub fn with_max_steps(mut self, steps: usize) -> Self {
        self.max_steps = steps.max(1);
        self
    }

    pub fn with_verify_cmd(mut self, cmd: Option<String>) -> Self {
        self.verify_cmd = cmd;
        self
    }

    pub fn with_temperature(mut self, t: Option<f32>) -> Self {
        self.temperature = t;
        self
    }

    pub fn with_num_ctx(mut self, num_ctx: Option<u32>) -> Self {
        self.num_ctx = num_ctx;
        self
    }

    pub fn epoch_budget(&self) -> usize {
        self.max_context_tokens
            .saturating_mul(self.epoch_percent as usize)
            / 100
    }
}

pub const HYBRID_SUFFIX: &str = "\n\nHYBRID MODE: you keep a warm multi-turn dialogue inside an epoch. The newest ten \
         user turns are exact; older assistant messages are replaced by their `<summary>`, which \
         keeps the dialogue compact. When the harness starts a new epoch you receive a compact STATE \
         LEDGER summary instead of the old dialogue: continue from it, do not re-read files whose \
         content is already summarized.";

/// Extra system-prompt block for AUTO mode: short thoughts, one summary per
/// step, and near-mandatory delegation so the main context stays portable
/// between models.
pub const AUTO_SUFFIX: &str = "\n\nAUTO MODE: keep YOUR OWN context tiny and portable. \
     After every step write exactly one `<summary>` tag with what you did, what worked or \
     failed, and what is next (one line, <= 160 chars). Old turns fall out of the ten-turn \
     window and are replaced by exactly that summary. \
     Never paste tool output back — quote at most a few lines. Delegate almost everything to the \
     `subagent` tool: exploration, reading many files, running long commands, and any bulky \
     investigation. Use mode basic/stateless/hybrid as appropriate, model default (or oracle for \
     a second opinion), and keep only the returned report. Prefer several small subagent tasks \
     over one huge task in your own context. You are the coordinator: plan, delegate, verify, \
     summarize.";

pub fn default_hybrid_header(workspace_root: &Path) -> String {
    default_hybrid_header_with(workspace_root, false)
}

pub fn default_hybrid_header_with(workspace_root: &Path, hashline_legacy: bool) -> String {
    let mut header =
        crate::modes::loop_basic::default_system_prompt_with(workspace_root, hashline_legacy);
    header.push_str(HYBRID_SUFFIX);
    header.push_str(crate::modes::instructions::SUMMARY_RULE);
    header
}

struct Epoch {
    number: usize,
    messages: Vec<Message>,
}

impl Epoch {
    #[cfg(test)]
    fn new(number: usize, first_user: Message) -> Self {
        Self {
            number,
            messages: vec![first_user],
        }
    }

    fn with_messages(number: usize, messages: Vec<Message>) -> Self {
        Self { number, messages }
    }

    fn push(&mut self, message: Message) {
        self.messages.push(message);
    }
}

/// Replay budget scaled to the active model window: ~1/16 of the window in
/// chars, clamped so tiny local models keep at least 2k and even a huge
/// remote window keeps a sane handoff (64k chars ≈ 16k tokens). Matches the
/// previous 8k default at 128k.
fn replay_budget_chars(window: usize) -> usize {
    (window / 16).clamp(2_000, 64_000)
}

pub async fn run_hybrid_loop(
    provider: &dyn LlmProvider,
    registry: &ToolRegistry,
    sink: &dyn EventSink,
    transcript: &mut JsonlTranscript,
    config: &HybridConfig,
    prompt: &str,
    shared_ledger: &mut Option<StateLedger>,
) -> Result<RunOutcome, ProviderError> {
    let session_id = format!("sess-hybrid-{}-{}", now_millis(), std::process::id());
    sink.emit(AgentEvent::SessionStarted {
        session_id: session_id.clone(),
        mode: if config.auto { "auto" } else { "hybrid" }.to_string(),
        model: config.model.clone(),
    });
    // Resolve the model profile/window first so the replay budget follows it:
    // a 128k remote model gets a generous tail of prior dialogue, a 16k local
    // model gets only a thin one.
    let profile = crate::core::model_profiles::resolve_model_profile(
        &config.model,
        Some(provider.capabilities().max_context_tokens),
        provider.is_local(),
        &config.model_profiles,
        config.model_class,
    );
    let window = config.effective_window(&profile);
    let mut schemaless = config.schemaless
        || !profile.supports_tools
        || crate::providers::model_is_text_only(&config.model);
    let history =
        crate::core::transcript::replay_history(transcript.path(), replay_budget_chars(window));
    let _ = transcript.log("user", prompt, None);

    let header = config
        .system_prompt
        .clone()
        .unwrap_or_else(|| default_hybrid_header(&config.workspace_root));
    let mut header = if config.auto {
        format!("{header}{AUTO_SUFFIX}")
    } else {
        header
    };
    if schemaless {
        header.push_str(&crate::providers::text_protocol::prompt_rules("12#AB"));
    }
    let mut tools = if schemaless {
        Vec::new()
    } else {
        registry.definitions()
    };
    // Degradation ladder: a context overflow shrinks the epoch threshold
    // (and forces a compaction) instead of blindly retrying the same tape.
    let mut overflow_level = 0usize;
    let mut ok_steps_at_level = 0usize;
    let epoch_threshold = |level: usize| -> usize {
        let base = window.saturating_mul(config.epoch_percent as usize) / 100;
        let degraded = base.saturating_mul(BUDGET_DEGRADE_PERCENT[level] as usize) / 100;
        // The floor exists so a tiny window still fits the ledger and one
        // tool exchange, but it must never exceed the window itself.
        degraded.max(MIN_EPOCH_TOKENS.min(window))
    };
    let ledger = shared_ledger.get_or_insert_with(|| StateLedger::new(session_id, prompt));
    // Scale the ledger caps to the same window the epoch uses; otherwise a
    // frontier model keeps the tiny defaults meant for a local model.
    ledger.set_limits(crate::core::context::ContextLimits::for_budget(epoch_threshold(0)).ledger());
    let ledger_was_known = ledger_has_state(ledger);
    let mut epoch = if config.start_new_epoch && !history.is_empty() {
        let mut handoff = Epoch::with_messages(1, history);
        compact_epoch(
            &mut handoff,
            ledger,
            sink,
            config,
            window,
            "Handoff: starting a fresh epoch from the state ledger",
        );
        handoff
    } else {
        Epoch::with_messages(1, history)
    };
    let carry_ledger = !config.start_new_epoch && epoch.messages.is_empty() && ledger_was_known;
    let mut prompt_text = prompt.to_string();
    if carry_ledger {
        prompt_text = format!("{}\n\n{}", ledger.render_compact(), prompt);
    }
    // Context carried from the other mode (stateless working set) and from
    // episodic memory. Without this a mode switch lost everything but the
    // ledger, and AUTO only ever wrote summaries to memory.
    push_context_message(
        &mut epoch,
        "CARRIED CONTEXT (from the previous mode; still fresh, do not re-read):",
        rendered_slices(config.carried_reads.iter(), MAX_RETRIEVED_CHARS),
    );
    if let Ok(store) = MemoryStore::open(&config.workspace_root) {
        let retrieved = store.prefetch(prompt, 4);
        push_context_message(
            &mut epoch,
            "RETRIEVED CONTEXT (from workspace memory; still verify before editing):",
            rendered_slices(retrieved.iter(), MAX_RETRIEVED_CHARS),
        );
    }
    epoch.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text: prompt_text }],
        tool_calls: None,
    });
    let mut own_history = false;
    let mut provider_route = provider.active_id();
    let mut verify_repaired = false;
    let mut last_error: Option<ProviderError> = None;
    let mut fresh_epoch = true;
    let mut continuations = 0usize;
    let mut summary_nudges = 0usize;
    let mut repeat_guard = crate::core::loop_guard::ToolRepeatGuard::new();
    let mut stream_failures = 0usize;
    let mut verify_repairs = 0usize;
    let mut exchanges_since_compaction = MIN_EXCHANGES_BETWEEN_COMPACTIONS;
    let mut oracle_escalations = 0usize;
    // Prompt-cache discipline: the system prompt and tool schemas are pinned
    // for the lifetime of a run, so every request in an epoch shares the same
    // cacheable prefix.
    let mut pinned = crate::core::prompt_cache::PinnedPrompt::new(header.clone(), tools.clone());
    let mut calibrator = crate::core::calibration::OverheadCalibrator::new();
    let mut breaker = crate::core::triggers::CompactionCircuitBreaker::default();
    let prune_policy = crate::core::prune::PrunePolicy::default();
    let native_supported = provider.capabilities().supports_native_compaction;
    let use_native_compaction = config.native_compaction && native_supported;

    for step in 1..=config.max_steps.max(1) {
        let step_id = step as u32;
        registry.set_step(step_id);

        let route = provider.active_id();
        let route_changed = route != provider_route;
        if route_changed {
            provider_route = route;
            compact_epoch(
                &mut epoch,
                ledger,
                sink,
                config,
                window,
                "Provider switched: starting a clean epoch from the ledger (no foreign thinking signatures)",
            );
            own_history = false;
            fresh_epoch = true;
        } else if !pinned.matches(&header, &tools) {
            // A changed system prompt or tool set invalidates the cached
            // prefix; start a new epoch so the cache is written once.
            pinned = crate::core::prompt_cache::PinnedPrompt::new(header.clone(), tools.clone());
            compact_epoch(
                &mut epoch,
                ledger,
                sink,
                config,
                window,
                "Pinned prompt changed: starting a new epoch to keep the cache prefix stable",
            );
            own_history = false;
            fresh_epoch = true;
        }
        let at_hard_ceiling = epoch_tokens(&epoch.messages)
            + estimate_tokens(&header)
            + estimate_tools_tokens(&tools)
            >= epoch_hard_ceiling(window);
        if !fresh_epoch
            && should_try_compaction(
                use_native_compaction,
                at_hard_ceiling,
                exchanges_since_compaction,
            )
            && needs_compaction_calibrated(
                &epoch,
                &header,
                &tools,
                epoch_threshold(overflow_level),
                // Only correct an undercount: an overestimate is safe (it
                // compacts early), a shrink could let a request overflow.
                calibrator.factor().max(1.0),
            )
        {
            let hook = registry
                .hooks()
                .run_pre_compact("epoch_threshold", epoch_tokens(&epoch.messages))
                .await;
            if hook.denied() {
                sink.emit(AgentEvent::StepError {
                    message: format!(
                        "PreCompact hook denied compaction: {}",
                        hook.deny_reason().unwrap_or("no reason given")
                    ),
                });
            } else {
                for note in &hook.notes {
                    sink.emit(AgentEvent::StepError {
                        message: note.clone(),
                    });
                }
                compact_epoch(
                    &mut epoch,
                    ledger,
                    sink,
                    config,
                    window,
                    if use_native_compaction {
                        "Native compaction did not shrink the local tape: starting a new epoch"
                    } else {
                        "Epoch threshold reached: starting a new epoch from the ledger"
                    },
                );
                own_history = false;
                fresh_epoch = true;
                exchanges_since_compaction = 0;
            }
        } else if config.prune_tool_results {
            // Not at the cliff yet: skeletonize bulky old tool results so
            // the epoch grows slower and the next compaction comes later.
            crate::core::prune::prune_tool_messages(
                &mut epoch.messages,
                &prune_policy,
                epoch_threshold(overflow_level),
            );
        }

        crate::core::reliability::sanitize_tool_messages(&mut epoch.messages);
        // Warm the cache only when the expected reads make the write premium
        // pay off; a fresh epoch has a single read and stays cold.
        let expected_reads = if epoch
            .messages
            .iter()
            .any(|message| message.role == Role::Assistant)
        {
            4
        } else {
            1
        };
        let warmer = crate::core::prompt_cache::decide_cache_warmer(
            pinned.prefix_tokens(),
            expected_reads,
            &profile.pricing,
        );
        let request = ProviderRequest {
            model: config.model.clone(),
            system_prompt: pinned.system_prompt.clone(),
            messages: epoch.messages.clone(),
            tools: pinned.tools.clone(),
            temperature: config.temperature,
            // Keep threshold + reply inside the window. Reserving a flat half
            // of it (or the whole profile max-output) guaranteed an overflow
            // long before the epoch threshold and forced early compaction.
            max_tokens: Some(reply_max_tokens(
                profile.max_output_tokens,
                window,
                epoch_threshold(overflow_level),
            ) as u32),
            num_ctx: config.num_ctx.or_else(|| {
                provider
                    .is_local()
                    .then(|| profile.context_window.min(u32::MAX as usize) as u32)
            }),
            allow_failover_replay: !own_history,
            prompt_cache: warmer.warm && provider.capabilities().supports_prompt_cache,
            native_compaction: use_native_compaction,
            prompt_cache_key: Some(crate::core::prompt_cache::prompt_cache_key(&ledger.task_id)),
        };

        let reply = match stream_step(provider, sink, request).await {
            Ok(reply) => {
                breaker.record_success();
                stream_failures = 0;
                // Calibrate the estimator against the provider's actual
                // prompt count so the pre-request trigger stays honest.
                let estimated_prompt = estimate_tokens(&pinned.system_prompt)
                    + estimate_tools_tokens(&pinned.tools)
                    + epoch_tokens(&epoch.messages);
                calibrator.observe(estimated_prompt, reply.usage.input_tokens);
                if overflow_level > 0 {
                    ok_steps_at_level += 1;
                    if ok_steps_at_level >= EPOCH_RECOVER_AFTER_STEPS
                        && overflow_level + 1 < BUDGET_DEGRADE_PERCENT.len()
                    {
                        overflow_level -= 1;
                        ok_steps_at_level = 0;
                        sink.emit(AgentEvent::StepError {
                            message: format!(
                                "no overflow for {EPOCH_RECOVER_AFTER_STEPS} steps; restoring the epoch threshold"
                            ),
                        });
                    }
                } else {
                    ok_steps_at_level = 0;
                }
                reply
            }
            Err(error) => {
                sink.emit(AgentEvent::StepError {
                    message: error.to_string(),
                });
                let _ = transcript.log("error", &error.to_string(), None);
                if !schemaless && crate::core::types::is_tools_unsupported_text(&error.message) {
                    // The endpoint rejected tool schemas. Switch to the text
                    // protocol and start a clean epoch: old native tool
                    // messages would be just as unsupported.
                    schemaless = true;
                    crate::providers::remember_text_only_model(&config.model);
                    tools.clear();
                    header.push_str(&crate::providers::text_protocol::prompt_rules("12#AB"));
                    pinned =
                        crate::core::prompt_cache::PinnedPrompt::new(header.clone(), tools.clone());
                    sink.emit(AgentEvent::StepError {
                        message:
                            "this model does not support tools; switching to the text protocol"
                                .to_string(),
                    });
                    compact_epoch(
                        &mut epoch,
                        ledger,
                        sink,
                        config,
                        window,
                        "Model rejected tool schemas: starting a clean text-protocol epoch",
                    );
                    own_history = false;
                    fresh_epoch = true;
                    exchanges_since_compaction = 0;
                    continue;
                }
                if crate::core::triggers::overflow_trigger(&error).is_some() {
                    // Shrink the epoch budget and compact now; retrying the
                    // same oversized tape would only burn steps. The circuit
                    // breaker stops the retry storm after repeated failures.
                    if !breaker.allows_attempt() {
                        sink.emit(AgentEvent::StepError {
                            message:
                                "compaction circuit open after repeated failures; stopping the turn"
                                    .to_string(),
                        });
                        last_error = Some(error);
                        break;
                    }
                    breaker.record_failure();
                    if overflow_level + 1 < BUDGET_DEGRADE_PERCENT.len() {
                        overflow_level += 1;
                    }
                    ok_steps_at_level = 0;
                    // Skeletonize bulky old results before the full reset so
                    // the retried request starts as small as possible.
                    if config.prune_tool_results {
                        crate::core::prune::prune_tool_messages(
                            &mut epoch.messages,
                            &prune_policy,
                            epoch_threshold(overflow_level),
                        );
                    }
                    compact_epoch(
                        &mut epoch,
                        ledger,
                        sink,
                        config,
                        window,
                        &format!(
                            "Context overflow: epoch threshold shrunk to level {overflow_level}; dropping the old dialogue"
                        ),
                    );
                    own_history = false;
                    fresh_epoch = true;
                    continue;
                }
                stream_failures += 1;
                if stream_failures >= MAX_STREAM_FAILURES {
                    sink.emit(AgentEvent::StepError {
                        message: format!(
                            "provider failed {stream_failures} times in a row; stopping the turn"
                        ),
                    });
                    last_error = Some(error);
                    break;
                }
                last_error = Some(error);
                continue;
            }
        };
        last_error = None;

        sink.emit(AgentEvent::StepCompleted);
        if reply.usage != Usage::default() {
            sink.emit(AgentEvent::UsageUpdated {
                uncached_in: reply.usage.uncached_input_tokens(),
                cached_in: reply.usage.cached_input_tokens,
                cache_write_in: reply.usage.cache_write_tokens,
                output: reply.usage.output_tokens,
            });
        }
        let usage = (reply.usage != Usage::default()).then(|| reply.usage.clone());
        let _ = transcript.log("assistant", &reply.text, usage);
        let summary = crate::modes::instructions::extract_summary(&reply.text);
        if let Some(summary) = &summary {
            ledger.record_chronology(summary);
        }
        // Only prose without a summary is worth nudging; a pure tool call has
        // nothing to summarize and its result is compressed by the harness.
        let missing_summary = config.auto && summary.is_none() && !reply.text.trim().is_empty();

        let message = reply.message;
        let mut text_for_turn = reply.text.clone();
        let mut truncated_notice = false;
        let calls = if schemaless {
            let parser = crate::providers::text_protocol::TextActionParser::new();
            match parser.parse(&reply.text) {
                Ok(parsed) => {
                    let calls = parsed.tool_calls();
                    truncated_notice = parsed.truncated.is_some();
                    if let Some(done) = parsed.done {
                        text_for_turn = done;
                    } else if calls.is_empty() {
                        let reason = if truncated_notice {
                            "the text-protocol reply was cut off before a complete action"
                        } else {
                            "the text-protocol reply had no action and no done block"
                        };
                        if continuations < crate::modes::MAX_CONTINUATIONS {
                            continuations += 1;
                            epoch.push(Message {
                                role: Role::User,
                                content: vec![ContentBlock::Text {
                                    text: format!(
                                        "{reason}. Reply with <trine_action ...> blocks, or finish \
                                         with <trine_done>...</trine_done>."
                                    ),
                                }],
                                tool_calls: None,
                            });
                            own_history = true;
                            sink.emit(AgentEvent::StepError {
                                message: format!("{reason}; asking the model to retry"),
                            });
                            continue;
                        }
                        sink.emit(AgentEvent::StepError {
                            message: format!("{reason}; abandoning the turn"),
                        });
                        sink.emit(AgentEvent::TurnFinished);
                        return Ok(RunOutcome::Aborted {
                            reason: reason.to_string(),
                        });
                    }
                    calls
                }
                Err(_) => {
                    if continuations < crate::modes::MAX_CONTINUATIONS {
                        continuations += 1;
                        epoch.push(Message {
                            role: Role::User,
                            content: vec![ContentBlock::Text {
                                text: "Your previous reply had no valid <trine_action ...> block \
                                       and no <trine_done> block. Reply with actions or finish \
                                       with <trine_done>."
                                    .to_string(),
                            }],
                            tool_calls: None,
                        });
                        own_history = true;
                        sink.emit(AgentEvent::StepError {
                            message: "malformed text-protocol output; retrying the step"
                                .to_string(),
                        });
                        continue;
                    }
                    sink.emit(AgentEvent::StepError {
                        message: "malformed text-protocol output; abandoning the turn".to_string(),
                    });
                    sink.emit(AgentEvent::TurnFinished);
                    return Ok(RunOutcome::Aborted {
                        reason: "malformed text-protocol output".to_string(),
                    });
                }
            }
        } else {
            message.tool_calls.clone().unwrap_or_else(|| {
                message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            raw_arguments,
                            thought_signature,
                        } => Some(ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                            raw_arguments: raw_arguments.clone(),
                            thought_signature: thought_signature.clone(),
                        }),
                        _ => None,
                    })
                    .collect()
            })
        };
        let assistant_message = if schemaless {
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: reply.text.clone(),
                }],
                tool_calls: None,
            }
        } else {
            message.clone()
        };

        if calls.is_empty() {
            if crate::modes::instructions::is_summary_only(&text_for_turn) {
                if continuations < crate::modes::MAX_CONTINUATIONS {
                    continuations += 1;
                    epoch.push(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text {
                            text: "You wrote only a <summary>. Continue: call the next tool, or \
                                   state the final result outside the summary."
                                .to_string(),
                        }],
                        tool_calls: None,
                    });
                    own_history = true;
                    sink.emit(AgentEvent::StepError {
                        message: "the reply contained only a summary; asking it to continue"
                            .to_string(),
                    });
                    continue;
                }
                sink.emit(AgentEvent::StepError {
                    message: "the model kept returning only summaries; abandoning the turn"
                        .to_string(),
                });
                sink.emit(AgentEvent::TurnFinished);
                return Ok(RunOutcome::Aborted {
                    reason: "the model kept returning only summaries".to_string(),
                });
            }
            if crate::core::loop_guard::is_repetition_dominated(&text_for_turn) {
                sink.emit(AgentEvent::StepError {
                    message: "assistant reply degenerated into repetition; abandoning the turn"
                        .to_string(),
                });
                sink.emit(AgentEvent::TurnFinished);
                return Ok(RunOutcome::Aborted {
                    reason: "assistant reply was repetition-dominated".to_string(),
                });
            }
            epoch.push(assistant_message.clone());

            if reply.stop_reason == StopReason::MaxTokens || text_for_turn.trim().is_empty() {
                if continuations < crate::modes::MAX_CONTINUATIONS {
                    continuations += 1;
                    epoch.push(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text {
                            text: crate::modes::continuation_hint(
                                reply.stop_reason,
                                &text_for_turn,
                                continuations,
                            ),
                        }],
                        tool_calls: None,
                    });
                    own_history = true;
                    sink.emit(AgentEvent::StepError {
                        message: format!(
                            "model reply was truncated or empty; asking it to continue \
                             ({continuations}/{})",
                            crate::modes::MAX_CONTINUATIONS
                        ),
                    });
                    continue;
                }
                sink.emit(AgentEvent::StepError {
                    message: "model kept returning truncated or empty replies; abandoning the turn"
                        .to_string(),
                });
                sink.emit(AgentEvent::TurnFinished);
                return Ok(RunOutcome::Aborted {
                    reason: "the model reply stayed truncated or empty after continuation attempts"
                        .to_string(),
                });
            }

            if let Some(command) = config.verify_cmd.as_deref() {
                let (exit_code, tail) = run_verify(command, &config.workspace_root).await;
                sink.emit(AgentEvent::ToolStarted {
                    call_id: format!("verify-{step_id}"),
                    name: "verify".to_string(),
                    summary: command.to_string(),
                });
                sink.emit(AgentEvent::ToolFinished {
                    call_id: format!("verify-{step_id}"),
                    name: "verify".to_string(),
                    is_error: exit_code != 0,
                    preview: format!("`{command}` exited {exit_code}"),
                    detail: tail.clone(),
                });
                if exit_code == 0 {
                    ledger.set_verification(VerifyStatus::Passed, command);
                    if !text_for_turn.trim().is_empty() {
                        let _ = transcript.log("final", &text_for_turn, None);
                    }
                    sink.emit(AgentEvent::TurnFinished);
                    return Ok(RunOutcome::Completed);
                }
                ledger.set_verification(VerifyStatus::Failed, command);
                ledger.record_failed_attempt(
                    step_id,
                    format!("verify gate: `{command}` failed"),
                    tail.clone(),
                );
                let mut oracle_note = None;
                if let Some(advisor) = config.oracle.as_ref()
                    && oracle_escalations < MAX_ORACLE_ESCALATIONS
                {
                    oracle_escalations += 1;
                    let tried: Vec<String> = ledger
                        .failed_attempts
                        .iter()
                        .map(|attempt| format!("{}: {}", attempt.summary, attempt.error_tail))
                        .collect();
                    let brief = crate::oracle::OracleBrief::new(
                        crate::oracle::OracleTaskKind::Debug,
                        &ledger.goal,
                    )
                    .with_error(tail.clone())
                    .with_tried(tried);
                    sink.emit(AgentEvent::StepError {
                        message: "escalating to the Oracle with a compact brief".to_string(),
                    });
                    oracle_note = advisor.advise(&brief).await;
                }
                if verify_repairs < MAX_VERIFY_REPAIRS {
                    verify_repairs += 1;
                    verify_repaired = true;
                    sink.emit(AgentEvent::StepError {
                        message: format!(
                            "verify gate `{command}` failed (exit {exit_code}); repairing \
                             ({verify_repairs}/{MAX_VERIFY_REPAIRS})"
                        ),
                    });
                    compact_epoch(
                        &mut epoch,
                        ledger,
                        sink,
                        config,
                        window,
                        &format!(
                            "Repair after verify failure. The harness ran `{command}` (exit {exit_code}). Error tail:\n{tail}"
                        ),
                    );
                    if let Some(note) = oracle_note {
                        epoch.messages.push(Message {
                            role: Role::User,
                            content: vec![ContentBlock::Text {
                                text: format!(
                                    "ORACLE ADVICE (independent model, no tools):\n{}",
                                    note.trim()
                                ),
                            }],
                            tool_calls: None,
                        });
                    }
                    own_history = false;
                    fresh_epoch = true;
                    exchanges_since_compaction = 0;
                    continue;
                }
                sink.emit(AgentEvent::StepError {
                    message: format!(
                        "verify gate `{command}` failed (exit {exit_code}) after \
                         {verify_repairs} repair attempt(s); giving up"
                    ),
                });
                sink.emit(AgentEvent::TurnFinished);
                return Ok(RunOutcome::VerifyFailed {
                    command: command.to_string(),
                    exit_code,
                    attempts: verify_repairs,
                });
            }

            if !text_for_turn.trim().is_empty() {
                let _ = transcript.log("final", &text_for_turn, None);
            }
            sink.emit(AgentEvent::TurnFinished);
            return Ok(RunOutcome::Completed);
        }

        fresh_epoch = false;
        continuations = 0;

        epoch.push(assistant_message);
        // The model needs the newest thinking block (with its signature) to
        // accept the tool result, but older ones are pure dead weight.
        drop_stale_thinking(&mut epoch);
        own_history = true;
        let mut results: Vec<ContentBlock> = Vec::with_capacity(calls.len());
        let mut repeat_notes: Vec<String> = Vec::new();
        let mut repeat_abort: Option<String> = None;
        for call in &calls {
            if repeat_abort.is_some() {
                let outcome = ToolOutcome {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    content: serde_json::json!({
                        "error": "tool call skipped: turn aborted after repeated identical calls"
                    })
                    .to_string(),
                    is_error: true,
                    file_diff: None,
                };
                finish_tool(sink, transcript, &outcome);
                update_ledger(ledger, step_id, call, &outcome);
                results.push(outcome.to_block());
                continue;
            }
            match repeat_guard.observe(call) {
                crate::core::loop_guard::RepeatAction::Stop { name, count } => {
                    let reason = crate::core::loop_guard::repeat_stop_reason(&name, count);
                    sink.emit(AgentEvent::StepError {
                        message: format!("{reason}; stopping the turn"),
                    });
                    repeat_abort = Some(reason);
                    let outcome = ToolOutcome {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: serde_json::json!({
                            "error": "blocked: identical arguments were repeated too many times"
                        })
                        .to_string(),
                        is_error: true,
                        file_diff: None,
                    };
                    finish_tool(sink, transcript, &outcome);
                    update_ledger(ledger, step_id, call, &outcome);
                    results.push(outcome.to_block());
                    continue;
                }
                crate::core::loop_guard::RepeatAction::Note { name, count } => {
                    repeat_notes.push(crate::core::loop_guard::repeat_note(&name, count));
                }
                crate::core::loop_guard::RepeatAction::None => {}
            }
            let outcome = execute_tool(sink, transcript, registry, call).await;
            update_ledger(ledger, step_id, call, &outcome);
            results.push(outcome.to_block());
        }
        if config.auto {
            results = results.into_iter().map(shrink_tool_block).collect();
        }
        let result_message = if schemaless {
            let text = results
                .iter()
                .map(tool_result_as_text)
                .collect::<Vec<_>>()
                .join("\n\n");
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text }],
                tool_calls: None,
            }
        } else {
            Message {
                role: Role::Tool,
                content: results,
                tool_calls: None,
            }
        };
        epoch.push(result_message);
        if truncated_notice {
            epoch.push(Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "Your previous reply was cut off; the incomplete trailing block was \
                           dropped. Continue after the tool results."
                        .to_string(),
                }],
                tool_calls: None,
            });
        }
        if let Some(reason) = repeat_abort {
            sink.emit(AgentEvent::TurnFinished);
            return Ok(RunOutcome::Aborted { reason });
        }
        if !repeat_notes.is_empty() {
            epoch.push(Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: repeat_notes.join("\n"),
                }],
                tool_calls: None,
            });
        }
        if config.auto {
            // Ask once (twice at most) for the missing <summary> tag.
            if missing_summary && summary_nudges < 2 {
                summary_nudges += 1;
                epoch.push(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "AUTO: the last step had no <summary> tag. End every step with \
                               exactly one short <summary>…</summary> block and do not repeat \
                               tool output."
                            .to_string(),
                    }],
                    tool_calls: None,
                });
            }
            auto_compress_history(&mut epoch);
            // No periodic full compaction here: AUTO already rewrites old
            // assistant text into its summary and trims old tool results, so
            // the epoch stays portable. A real compaction still happens at
            // the profile-scaled threshold or on a context overflow.
        } else {
            // Every mode keeps the same ten-turn window the TUI shows: older
            // assistant prose is replaced by the summary it already wrote.
            auto_compress_history(&mut epoch);
        }
        trim_epoch_tape(&mut epoch, epoch_threshold(overflow_level));
        exchanges_since_compaction = exchanges_since_compaction.saturating_add(1);
        ledger.set_phase(format!("step_{}", step + 1));
        sink.emit(AgentEvent::LedgerUpdated(Box::new(ledger.clone())));
    }

    sink.emit(AgentEvent::TurnFinished);
    match last_error {
        Some(error) => Err(error),
        None => {
            let reason = if verify_repaired {
                "step budget exhausted while repairing the verify gate".to_string()
            } else {
                "step budget exhausted before the task was finished".to_string()
            };
            Ok(RunOutcome::Aborted { reason })
        }
    }
}

/// Render slices as compact context, stopping at `cap` bytes.
fn rendered_slices<'a>(slices: impl Iterator<Item = &'a ContextSlice>, cap: usize) -> String {
    let mut text = String::new();
    for slice in slices {
        let rendered = slice.render();
        if text.len() + rendered.len() > cap {
            break;
        }
        text.push_str(&rendered);
        text.push_str("\n\n");
    }
    text
}

fn push_context_message(epoch: &mut Epoch, title: &str, body: String) {
    if body.trim().is_empty() {
        return;
    }
    epoch.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: format!("{title}\n{body}"),
        }],
        tool_calls: None,
    });
}

pub fn epoch_tokens(epoch_messages: &[Message]) -> usize {
    epoch_messages
        .iter()
        .map(estimate_message_tokens)
        .sum::<usize>()
}

/// Room left for the reply once the epoch threshold is reached, so a request
/// never exceeds the window by construction.
fn reply_max_tokens(max_output: usize, window: usize, threshold: usize) -> usize {
    max_output
        .min(window.saturating_sub(threshold).max(1_024))
        .min(u32::MAX as usize)
}

fn estimate_message_tokens(message: &Message) -> usize {
    let mut chars = 0usize;
    for block in &message.content {
        chars += match block {
            ContentBlock::Text { text } | ContentBlock::Thinking { text, .. } => text.len(),
            ContentBlock::ToolCall {
                name, arguments, ..
            } => name.len() + arguments.to_string().len(),
            ContentBlock::ToolResult { content, .. } => content.len(),
        };
    }
    let calls_in_content = message
        .content
        .iter()
        .filter(|block| matches!(block, ContentBlock::ToolCall { .. }))
        .count();
    if calls_in_content == 0 {
        for call in message.tool_calls.iter().flatten() {
            chars += call.name.len() + call.arguments.to_string().len();
        }
    }
    (chars / 4).max(1)
}

#[cfg_attr(not(test), allow(dead_code))]
fn needs_compaction(
    epoch: &Epoch,
    header: &str,
    tools: &[crate::core::types::ToolDefinition],
    threshold_tokens: usize,
) -> bool {
    needs_compaction_calibrated(epoch, header, tools, threshold_tokens, 1.0)
}

/// Same check with the estimator calibrated against actual provider usage.
fn needs_compaction_calibrated(
    epoch: &Epoch,
    header: &str,
    tools: &[crate::core::types::ToolDefinition],
    threshold_tokens: usize,
    factor: f32,
) -> bool {
    let used =
        estimate_tokens(header) + estimate_tools_tokens(tools) + epoch_tokens(&epoch.messages);
    let calibrated = ((used as f32) * factor).round() as usize;
    crate::core::triggers::pre_request_trigger(calibrated, threshold_tokens).is_some()
}

/// Overflow by error kind first (413/400 + provider text), text matching as
/// a fallback for proxies that hide the status code.
fn estimate_tools_tokens(tools: &[crate::core::types::ToolDefinition]) -> usize {
    tools
        .iter()
        .map(|tool| match serde_json::to_string(tool) {
            Ok(raw) => estimate_tokens(&raw),
            Err(_) => estimate_tokens(&tool.name) + estimate_tokens(&tool.description),
        })
        .sum()
}

/// Incremental tape hygiene: while the epoch approaches its compaction
/// threshold, older successful tool results are truncated to a head/tail
/// skeleton so a single huge output degrades gradually instead of forcing
/// a cliff-edge full compaction. Recent results and error tails stay
/// untouched, and the message structure (tool_use ⇄ tool_result) remains
/// valid for thinking-signature replay.
/// Keep `thinking` blocks only on the newest assistant message. Providers
/// require the latest signed block to continue a tool round, but replayed
/// older reasoning is never useful; the ledger chronology keeps the summary.
fn drop_stale_thinking(epoch: &mut Epoch) {
    let Some(newest) = epoch
        .messages
        .iter()
        .rposition(|message| message.role == Role::Assistant)
    else {
        return;
    };
    for (index, message) in epoch.messages.iter_mut().enumerate() {
        if index == newest {
            continue;
        }
        message
            .content
            .retain(|block| !matches!(block, ContentBlock::Thinking { .. }));
    }
}

fn trim_epoch_tape(epoch: &mut Epoch, threshold_tokens: usize) {
    let trim_start = threshold_tokens.saturating_mul(TRIM_START_PERCENT) / 100;
    if trim_start == 0 {
        return;
    }
    // Track the running size instead of re-summing the whole tape for every
    // message: the old check made this O(n²) on every step.
    let mut current = epoch_tokens(&epoch.messages);
    if current < trim_start {
        return;
    }
    let total_tool_messages = epoch
        .messages
        .iter()
        .filter(|message| message.role == Role::Tool)
        .count();
    let mut seen_tool_messages = 0usize;
    for index in 0..epoch.messages.len() {
        if current < trim_start {
            return;
        }
        let message = &mut epoch.messages[index];
        if message.role != Role::Tool {
            continue;
        }
        let is_recent = seen_tool_messages + TRIM_KEEP_RECENT_RESULTS >= total_tool_messages;
        seen_tool_messages += 1;
        if is_recent {
            continue;
        }
        for block in &mut message.content {
            let ContentBlock::ToolResult {
                content, is_error, ..
            } = block
            else {
                continue;
            };
            if *is_error || content.len() < 400 {
                continue;
            }
            let trimmed = trim_tool_content(content);
            if trimmed.len() < content.len() {
                current = current.saturating_sub((content.len() - trimmed.len()) / 4);
                *content = trimmed;
            }
        }
    }
}

fn trim_tool_content(content: &str) -> String {
    trim_tool_content_with(content, TRIM_KEEP_HEAD_LINES, TRIM_KEEP_TAIL_LINES)
}

fn trim_tool_content_with(content: &str, head_lines: usize, tail_lines: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let keep = head_lines + tail_lines;
    if lines.len() <= keep {
        return content.to_string();
    }
    let head = lines[..head_lines].join("\n");
    let tail = lines[lines.len() - tail_lines..].join("\n");
    let dropped = lines.len() - keep;
    format!("{head}\n… [{dropped} lines trimmed to fit the epoch]…\n{tail}")
}

/// Render a tool result as plain text for the schemaless protocol, where the
/// endpoint has no native tool message.
fn tool_result_as_text(block: &ContentBlock) -> String {
    match block {
        ContentBlock::ToolResult {
            name,
            content,
            is_error,
            ..
        } => format!(
            "[{name} {}]\n{content}",
            if *is_error { "error" } else { "result" }
        ),
        other => format!("{other:?}"),
    }
}

/// AUTO trims a fresh tool result immediately instead of waiting for the
/// epoch to reach the trim threshold.
fn shrink_tool_block(block: ContentBlock) -> ContentBlock {
    match block {
        ContentBlock::ToolResult {
            tool_call_id,
            name,
            content,
            is_error,
        } if !is_error && content.chars().count() > 800 => ContentBlock::ToolResult {
            tool_call_id,
            name,
            content: trim_tool_content_with(&content, AUTO_TOOL_HEAD_LINES, AUTO_TOOL_TAIL_LINES),
            is_error,
        },
        other => other,
    }
}

/// AUTO rewrites old assistant text into its own `<summary>` (or a short
/// prefix) and re-trims old tool results, so the epoch stays portable between
/// models. The newest [`AUTO_HISTORY_KEEP_TURNS`] user turns stay exact; the
/// turn that falls out of the window is replaced by the summary it already
/// wrote, which is exactly what the user sees in the chat.
fn auto_compress_history(epoch: &mut Epoch) {
    let turn_starts: Vec<usize> = epoch
        .messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == Role::User)
        .map(|(index, _)| index)
        .collect();
    // Nothing has fallen out of the ten-turn window yet: keep the dialogue
    // bite-for-bite. This is the whole point of the window model.
    if turn_starts.len() <= AUTO_HISTORY_KEEP_TURNS {
        return;
    }
    let desired = turn_starts[turn_starts.len() - AUTO_HISTORY_KEEP_TURNS];
    // Snap to a safe boundary: never split an assistant tool-call/result pair.
    let keep_from = crate::core::cutpoint::safe_cut_index(&epoch.messages, desired);
    for message in epoch.messages.iter_mut().take(keep_from) {
        let is_assistant = message.role == Role::Assistant;
        for block in &mut message.content {
            match block {
                // Only assistant prose is disposable. A long user prompt is
                // the task itself and must never be rewritten into a summary.
                ContentBlock::Text { text } if is_assistant => {
                    let compressed = crate::modes::instructions::extract_summary(text)
                        .map(|summary| format!("[summary] {summary}"))
                        .unwrap_or_else(|| {
                            if text.chars().count() > AUTO_TEXT_KEEP_CHARS {
                                format!(
                                    "[summary] {}",
                                    text.chars().take(AUTO_TEXT_KEEP_CHARS).collect::<String>()
                                )
                            } else {
                                text.clone()
                            }
                        });
                    *text = compressed;
                }
                ContentBlock::ToolResult {
                    content,
                    is_error: false,
                    ..
                } if content.chars().count() > 800 => {
                    *content =
                        trim_tool_content_with(content, AUTO_TOOL_HEAD_LINES, AUTO_TOOL_TAIL_LINES);
                }
                _ => {}
            }
        }
    }
}

fn compact_epoch(
    epoch: &mut Epoch,
    ledger: &mut StateLedger,
    sink: &dyn EventSink,
    config: &HybridConfig,
    window: usize,
    reason: &str,
) {
    let summary = render_epoch_summary(epoch);
    ledger.record_confirmed_fact(summary.clone());
    ledger.set_phase(format!("epoch_{}", epoch.number + 1));
    if let Ok(mut store) = MemoryStore::open(&config.workspace_root) {
        let run_id = ledger.task_id.clone();
        let _ = store.save_note(&run_id, "epoch_summary", None, &summary);
    }

    sink.emit(AgentEvent::EpochCompacted {
        epoch: epoch.number,
        reason: reason.to_string(),
    });
    sink.emit(AgentEvent::LedgerUpdated(Box::new(ledger.clone())));

    let epoch_base = window.saturating_mul(config.epoch_percent as usize) / 100;
    let preserve_budget = config
        .preserve_recent_reads_tokens
        .min((epoch_base / 4).max(1));
    let preserved = recent_read_slices(&epoch.messages, preserve_budget);

    let mut text = String::new();
    text.push_str(&ledger.render_compact());
    if !preserved.is_empty() {
        text.push_str("\n\n## FRESHLY READ (still valid — do not re-read)\n");
        for body in &preserved {
            text.push_str(body.trim_end());
            text.push('\n');
        }
    }
    if let Some(diff) = current_git_diff(&config.workspace_root, EPOCH_DIFF_LINES) {
        text.push_str("\n\n## CURRENT DIFF\n");
        text.push_str(diff.trim_end());
    }
    // Structured checkpoint when the dialogue is pair-valid; the free-form
    // summary stays as the fallback so compaction never loses the handoff.
    let handoff = if config.checkpoint_compaction {
        match crate::core::checkpoint::Checkpoint::from_ledger_and_messages(ledger, &epoch.messages)
        {
            Ok(checkpoint) => checkpoint.render(),
            Err(_) => compact_messages(&epoch.messages),
        }
    } else {
        compact_messages(&epoch.messages)
    };
    text.push_str(&format!(
        "\n\n## EPOCH {} SUMMARY\n{}\n\nContinue the task: this is a fresh epoch. The old \
         dialogue was dropped on purpose; rely on the ledger and the diff above.",
        epoch.number, handoff
    ));

    epoch.number += 1;
    epoch.messages.clear();
    epoch.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text }],
        tool_calls: None,
    });
}

fn render_epoch_summary(epoch: &Epoch) -> String {
    let mut tools_used: Vec<String> = Vec::new();
    let mut last_text = String::new();
    let mut turns = 0usize;
    for message in &epoch.messages {
        if message.role == Role::Assistant {
            turns += 1;
            for block in &message.content {
                match block {
                    ContentBlock::Text { text } if !text.trim().is_empty() => {
                        last_text = text.trim().to_string();
                    }
                    ContentBlock::ToolCall {
                        name, arguments, ..
                    } => {
                        tools_used.push(summarize(name, arguments));
                    }
                    _ => {}
                }
            }
        }
    }
    tools_used.truncate(8);
    let mut summary = format!("epoch summary: {turns} assistant turn(s)");
    if !tools_used.is_empty() {
        summary.push_str("; tools: ");
        summary.push_str(&tools_used.join("; "));
    }
    if !last_text.is_empty() {
        summary.push_str("; last note: ");
        summary.push_str(&last_text.chars().take(200).collect::<String>());
    }
    summary
}

fn recent_read_slices(messages: &[Message], budget: usize) -> Vec<String> {
    if budget == 0 {
        return Vec::new();
    }
    let mut kept: Vec<String> = Vec::new();
    let mut tokens = 0usize;
    for message in messages.iter().rev() {
        if message.role != Role::Tool {
            continue;
        }
        for block in message.content.iter().rev() {
            let ContentBlock::ToolResult {
                name,
                content,
                is_error,
                ..
            } = block
            else {
                continue;
            };
            if name != "read" || *is_error || content.trim().is_empty() {
                continue;
            }
            let mut body = content.clone();
            let mut cost = estimate_tokens(&body);
            if cost > budget {
                let limit = budget.saturating_mul(4).max(200);
                body = body.chars().take(limit).collect::<String>();
                body.push_str("\n... [read truncated to fit the new epoch]");
                cost = estimate_tokens(&body);
            }
            if !kept.is_empty() && tokens + cost > budget {
                break;
            }
            tokens += cost;
            kept.push(body);
            if kept.len() >= 2 || tokens >= budget {
                break;
            }
        }
        if kept.len() >= 2 || tokens >= budget {
            break;
        }
    }
    kept.reverse();
    kept
}

fn ledger_has_state(ledger: &StateLedger) -> bool {
    !ledger.confirmed_facts.is_empty()
        || !ledger.touched_files.is_empty()
        || !ledger.failed_attempts.is_empty()
        || !ledger.plan.is_empty()
        || ledger.verification_status != VerifyStatus::NotRun
}

fn compact_messages(messages: &[Message]) -> String {
    let mut out = String::new();
    for message in messages {
        match message.role {
            Role::Assistant => {
                let texts: Vec<&str> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                let calls: Vec<String> = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::ToolCall {
                            name, arguments, ..
                        } => Some(summarize(name, arguments)),
                        _ => None,
                    })
                    .collect();
                if !texts.is_empty() {
                    out.push_str("- assistant: ");
                    out.push_str(&preview(&texts.join(" ")));
                    out.push('\n');
                }
                for call in calls {
                    out.push_str("- tool call: ");
                    out.push_str(&call);
                    out.push('\n');
                }
            }
            Role::Tool => {
                for block in &message.content {
                    if let ContentBlock::ToolResult {
                        name,
                        content,
                        is_error,
                        ..
                    } = block
                    {
                        out.push_str(&format!(
                            "- {name} result ({}): {}\n",
                            if *is_error { "error" } else { "ok" },
                            preview(content)
                        ));
                    }
                }
            }
            Role::User => {
                for block in &message.content {
                    if let ContentBlock::Text { text } = block {
                        out.push_str("- user: ");
                        out.push_str(&preview(text));
                        out.push('\n');
                    }
                }
            }
            Role::System => {}
        }
    }
    out
}

fn update_ledger(ledger: &mut StateLedger, step: u32, call: &ToolCall, outcome: &ToolOutcome) {
    if call.name == "todo"
        && !outcome.is_error
        && let Ok(value) = serde_json::from_str::<Value>(&outcome.content)
        && let Some(items) = value.get("todos")
        && let Ok(list) = serde_json::from_value::<Vec<crate::core::types::TodoItem>>(items.clone())
    {
        ledger.set_plan_from_todos(&list);
    }
    let path = call.arguments.get("path").and_then(Value::as_str);
    if outcome.is_error {
        ledger.record_failed_attempt(
            step,
            summarize(&call.name, &call.arguments),
            preview(&outcome.content),
        );
        return;
    }
    match call.name.as_str() {
        "read" => {
            if let Some(path) = path {
                ledger.record_confirmed_fact(format!("{path}: read"));
            }
        }
        "write" | "edit" => {
            if let Some(path) = path {
                ledger.record_touched_file(path, format!("{} applied", call.name));
                ledger.record_confirmed_fact(format!("{path}: {} applied", call.name));
            }
        }
        "bash" => {
            let value: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
            let exit_code = value.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32;
            let command = value
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("bash")
                .to_string();
            if exit_code == 0 {
                ledger.set_verification(VerifyStatus::Passed, &command);
            } else {
                ledger.set_verification(VerifyStatus::Failed, &command);
                ledger.record_failed_attempt(
                    step,
                    format!("`{command}` failed"),
                    preview(&outcome.content),
                );
            }
        }
        _ => {}
    }
}

pub fn current_git_diff(root: &Path, max_lines: usize) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "--stat"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stat = String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string();
    let patch = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "-U2"])
        .output()
        .ok()?;
    if !patch.status.success() {
        return None;
    }
    let patch = String::from_utf8_lossy(&patch.stdout);
    if stat.is_empty() && patch.trim().is_empty() {
        return None;
    }
    let mut out = String::new();
    if !stat.is_empty() {
        out.push_str(&stat);
        out.push('\n');
    }
    for line in patch.lines().take(max_lines) {
        out.push_str(line);
        out.push('\n');
    }
    if patch.lines().count() > max_lines {
        out.push_str("… [diff truncated]\n");
    }
    Some(out)
}

async fn run_verify(command: &str, root: &Path) -> (i32, String) {
    let options = ExecOptions {
        artifact_dir: root.join(".trine/artifacts"),
        ..ExecOptions::default()
    };
    let wrapped = format!("cd -- {} && {command}", shell_quote(root));
    match exec::run(&wrapped, &options).await {
        Ok(output) => {
            let exit_code = output.exit_code.unwrap_or(-1);
            let tail = if output.stderr.trim().is_empty() {
                tail_chars(&output.stdout)
            } else {
                tail_chars(&format!("{}\n[stderr]\n{}", output.stdout, output.stderr))
            };
            (exit_code, tail)
        }
        Err(error) => (-1, tail_chars(&error.to_string())),
    }
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn tail_chars(text: &str) -> String {
    const LIMIT: usize = 2_000;
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= LIMIT {
        return trimmed.to_string();
    }
    let mut out = String::from("…");
    out.extend(trimmed.chars().skip(count - LIMIT));
    out
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemorySink {
        names: Mutex<Vec<String>>,
        switches: Mutex<Vec<(String, String)>>,
        sessions: Mutex<Vec<String>>,
    }

    impl EventSink for MemorySink {
        fn emit(&self, event: AgentEvent) {
            match event {
                AgentEvent::ProviderSwitched { from, to, .. } => {
                    self.switches.lock().unwrap().push((from, to));
                }
                AgentEvent::StepError { .. } => {
                    self.names.lock().unwrap().push("StepError".to_string());
                }
                AgentEvent::EpochCompacted { .. } => {
                    self.names
                        .lock()
                        .unwrap()
                        .push("EpochCompacted".to_string());
                }
                AgentEvent::SessionStarted { mode, .. } => {
                    self.sessions.lock().unwrap().push(mode);
                }
                _ => {}
            }
        }
    }

    fn assistant_with_thinking(text: &str, signature: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    text: "reasoning".to_string(),
                    signature: Some(signature.to_string()),
                },
                ContentBlock::Text {
                    text: text.to_string(),
                },
            ],
            tool_calls: None,
        }
    }

    fn tool_message(body: &str) -> Message {
        Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "c1".to_string(),
                name: "read".to_string(),
                content: body.to_string(),
                is_error: false,
            }],
            tool_calls: None,
        }
    }

    fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
            tool_calls: None,
        }
    }

    fn assistant_call(id: &str) -> Message {
        let call = ToolCall {
            id: id.to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "src/parser.rs"}),
            raw_arguments: None,
            thought_signature: None,
        };
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: id.to_string(),
                name: "read".to_string(),
                arguments: call.arguments.clone(),
                raw_arguments: None,
                thought_signature: None,
            }],
            tool_calls: Some(vec![call]),
        }
    }

    fn paired_tool_message(id: &str, body: &str) -> Message {
        Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: id.to_string(),
                name: "read".to_string(),
                content: body.to_string(),
                is_error: false,
            }],
            tool_calls: None,
        }
    }

    #[test]
    fn compaction_emits_structured_checkpoint_for_paired_history() {
        let dir = tempfile::tempdir().unwrap();
        let config = HybridConfig::new("m", dir.path());
        let mut epoch = Epoch::new(1, user("fix the parser"));
        epoch.push(assistant_call("c1"));
        epoch.push(paired_tool_message(
            "c1",
            "--- src/parser.rs (lines 1-2 of 2) ---\n1#AA:fn parse() {}\n2#AB:",
        ));
        let mut ledger = StateLedger::new("t", "fix the parser");
        ledger
            .plan
            .push(crate::core::ledger::PlanItem::new(1, "port the lexer"));
        let sink = MemorySink::default();
        compact_epoch(
            &mut epoch,
            &mut ledger,
            &sink,
            &config,
            config.max_context_tokens,
            "test",
        );
        let text = match &epoch.messages[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        assert!(text.contains("## CHECKPOINT"), "{text}");
        assert!(text.contains("## Goal\n- fix the parser"), "{text}");
        assert!(text.contains("## Pending\n- port the lexer"), "{text}");
        assert!(text.contains("## Identifiers\n- src/parser.rs"), "{text}");
        // The checkpoint is the rendered summary, and it round-trips.
        let checkpoint_text = text
            .split("## CHECKPOINT")
            .nth(1)
            .and_then(|rest| rest.split("Continue the task").next())
            .expect("checkpoint section");
        crate::core::checkpoint::Checkpoint::parse(&format!("## CHECKPOINT{checkpoint_text}"))
            .expect("checkpoint must validate");
    }

    #[test]
    fn checkpoint_falls_back_to_summary_for_unpaired_history() {
        let dir = tempfile::tempdir().unwrap();
        let config = HybridConfig::new("m", dir.path());
        let mut epoch = Epoch::new(1, user("goal"));
        // A tool result with no matching call: the checkpoint refuses, the
        // free-form summary is used instead.
        epoch.push(tool_message("orphan observation"));
        let mut ledger = StateLedger::new("t", "goal");
        let sink = MemorySink::default();
        compact_epoch(
            &mut epoch,
            &mut ledger,
            &sink,
            &config,
            config.max_context_tokens,
            "test",
        );
        let text = match &epoch.messages[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(!text.contains("## CHECKPOINT"), "{text}");
        assert!(text.contains("read result"), "{text}");
    }

    #[test]
    fn pruning_old_results_keeps_tool_pairs_valid() {
        let mut epoch = Epoch::new(1, user("goal"));
        for turn in 0..4 {
            let id = format!("c{turn}");
            epoch.push(assistant_call(&id));
            epoch.push(paired_tool_message(
                &id,
                &"1#AA:heavy observation line\n".repeat(400),
            ));
        }
        let before = epoch_tokens(&epoch.messages);
        let stats = crate::core::prune::prune_tool_messages(
            &mut epoch.messages,
            &crate::core::prune::PrunePolicy::default(),
            before / 2,
        );
        assert!(stats.pruned_blocks >= 1, "{stats:?}");
        assert!(epoch_tokens(&epoch.messages) < before);
        crate::core::cutpoint::validate_tool_pairs(&epoch.messages)
            .expect("pruning must never break a tool-call/result pair");
    }

    #[test]
    fn ledger_plan_syncs_from_todo_outcome() {
        let mut ledger = StateLedger::new("t", "goal");
        let call = ToolCall {
            id: "c1".into(),
            name: "todo".into(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
            thought_signature: None,
        };
        let outcome = ToolOutcome {
            tool_call_id: "c1".into(),
            name: "todo".into(),
            content: serde_json::json!({
                "summary": "2 todos: 0 completed, 1 in progress",
                "todos": [
                    {"content": "step alpha", "status": "in_progress"},
                    {"content": "step beta", "status": "pending"}
                ]
            })
            .to_string(),
            is_error: false,
            file_diff: None,
        };
        update_ledger(&mut ledger, 1, &call, &outcome);
        assert_eq!(ledger.plan.len(), 2);
        assert_eq!(
            ledger.plan[0].status,
            crate::core::ledger::PlanStatus::Active
        );
        assert!(ledger.render_compact().contains("[>] 1. step alpha"));
    }

    #[test]
    fn epoch_budget_is_percent_of_window() {
        let config = HybridConfig::new("m", "/tmp")
            .with_epoch_percent(20)
            .with_max_context_tokens(1_000);
        assert_eq!(config.epoch_budget(), 200);
        let clamped = HybridConfig::new("m", "/tmp").with_epoch_percent(200);
        assert_eq!(clamped.epoch_percent, 95);
    }

    #[test]
    fn effective_window_prefers_profile_until_user_pins_one() {
        let config = HybridConfig::new("gemini-2.5-pro", "/tmp");
        let profile =
            crate::core::model_profiles::builtin_profile("gemini-2.5-pro", false).unwrap();
        // Default 128k is just a placeholder — the 1M profile window wins.
        assert_eq!(config.effective_window(&profile), 1_000_000);

        let pinned = config.with_max_context_tokens(64_000);
        assert_eq!(pinned.effective_window(&profile), 64_000);

        let local = HybridConfig::new("qwen2.5-coder:7b", "/tmp");
        let small = crate::core::model_profiles::builtin_profile("qwen2.5-coder:7b", true).unwrap();
        assert_eq!(local.effective_window(&small), small.context_window);
    }

    #[test]
    fn auto_compress_history_summarizes_only_turns_outside_the_window() {
        let long = "x".repeat(900);
        let mut messages = Vec::new();
        for turn in 1..=11 {
            messages.push(Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: format!("turn {turn} task: {}", "keep this instruction ".repeat(20)),
                }],
                tool_calls: None,
            });
            messages.push(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: if turn == 1 {
                        format!("doing work {long} <summary>read the parser</summary>")
                    } else {
                        format!("still working turn {turn} {long}")
                    },
                }],
                tool_calls: None,
            });
        }
        let original_user = match &messages[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            _ => unreachable!(),
        };
        let mut epoch = Epoch::with_messages(1, messages);
        auto_compress_history(&mut epoch);

        let ContentBlock::Text { text } = &epoch.messages[1].content[0] else {
            panic!("expected text");
        };
        assert_eq!(text, "[summary] read the parser");
        let ContentBlock::Text { text } = &epoch.messages[0].content[0] else {
            panic!("expected text");
        };
        assert_eq!(text, &original_user, "a user prompt is never summarized");
        // The newest ten turns stay exact.
        let ContentBlock::Text { text } = &epoch.messages[3].content[0] else {
            panic!("expected text");
        };
        assert!(
            text.starts_with("still working turn 2"),
            "inside the window stays intact"
        );
        let ContentBlock::Text { text } = &epoch.messages[21].content[0] else {
            panic!("expected text");
        };
        assert!(text.starts_with("still working turn 11"));
    }

    #[test]
    fn auto_compress_history_keeps_ten_turns_verbatim() {
        let long = "x".repeat(900);
        let mut messages = Vec::new();
        for turn in 1..=10 {
            messages.push(Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: format!("turn {turn}"),
                }],
                tool_calls: None,
            });
            messages.push(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: format!("assistant {turn} {long} <summary>s{turn}</summary>"),
                }],
                tool_calls: None,
            });
        }
        let mut epoch = Epoch::with_messages(1, messages);
        auto_compress_history(&mut epoch);
        let ContentBlock::Text { text } = &epoch.messages[1].content[0] else {
            panic!("expected text");
        };
        assert!(text.starts_with("assistant 1"), "ten turns are untouched");
    }

    #[test]
    fn stale_thinking_blocks_are_dropped_but_the_newest_survives() {
        let user = Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "go".to_string(),
            }],
            tool_calls: None,
        };
        let thinking = |text: &str| Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    text: text.to_string(),
                    signature: Some(format!("sig-{text}")),
                },
                ContentBlock::Text {
                    text: format!("answer {text}"),
                },
            ],
            tool_calls: None,
        };
        let mut epoch = Epoch::new(1, user);
        epoch.messages.push(thinking("old"));
        epoch.messages.push(thinking("new"));
        drop_stale_thinking(&mut epoch);

        let has_thinking = |message: &Message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Thinking { .. }))
        };
        assert!(!has_thinking(&epoch.messages[1]), "old thinking must go");
        assert!(
            has_thinking(&epoch.messages[2]),
            "newest thinking must stay"
        );
        assert!(matches!(
            &epoch.messages[1].content[0],
            ContentBlock::Text { .. }
        ));
    }

    #[test]
    fn reply_reserve_never_eats_the_epoch_room() {
        // 80% of 128k threshold → 25.6k left for the reply.
        assert_eq!(reply_max_tokens(64_000, 128_000, 102_400), 25_600);
        // Small window: threshold 6.5k of 8k leaves ~1.6k.
        assert_eq!(reply_max_tokens(64_000, 8_192, 6_553), 1_639);
        // Degraded tiny window still gets a usable floor, never zero.
        assert_eq!(reply_max_tokens(64_000, 1_000, 2_000), 1_024);
    }

    #[test]
    fn replay_budget_scales_with_window_and_clamps() {
        // 128k remote → the historical 8k default.
        assert_eq!(replay_budget_chars(128_000), 8_000);
        // Tiny local windows hit the 2k floor.
        assert_eq!(replay_budget_chars(8_000), 2_000);
        // Huge windows scale up but stay capped.
        assert_eq!(replay_budget_chars(1_000_000), 62_500);
        assert_eq!(replay_budget_chars(4_000_000), 64_000);
    }

    #[test]
    fn epoch_tape_trims_old_tool_results_but_keeps_recent_and_errors() {
        let mut epoch = Epoch::new(1, user("goal"));
        let heavy = (0..20)
            .map(|_| format!("x{}", ".".repeat(100)))
            .collect::<Vec<_>>()
            .join("\n");
        // Three old heavy tool results…
        for id in 1..=3 {
            epoch.push(assistant_with_thinking("run", &format!("sig-{id}")));
            epoch.push(tool_message(&format!(
                "line one of {id}\n{heavy}\nlast line"
            )));
        }
        // …plus one error and two fresh results that must survive.
        epoch.push(assistant_with_thinking("fail", "sig-err"));
        epoch.push(Message {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "bash-err".into(),
                name: "bash".into(),
                content: (0..20)
                    .map(|_| "x".repeat(80))
                    .collect::<Vec<_>>()
                    .join("\n"),
                is_error: true,
            }],
            tool_calls: None,
        });
        epoch.push(assistant_with_thinking("read", "sig-read"));
        epoch.push(tool_message(&"1#AB:fresh content\n".repeat(80)));

        let before = epoch_tokens(&epoch.messages);
        // Threshold high enough to trigger trimming, low enough to bite.
        trim_epoch_tape(&mut epoch, before);
        let after = epoch_tokens(&epoch.messages);
        assert!(after < before, "tape must shrink: {before} -> {after}");

        let tool_bodies: Vec<&str> = epoch
            .messages
            .iter()
            .filter(|message| message.role == Role::Tool)
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        let error_body = tool_bodies.iter().find(|body| body.len() > 1_000);
        assert!(error_body.is_some(), "error result must stay intact");
        let fresh = tool_bodies.last().unwrap();
        assert!(
            fresh.contains("fresh content"),
            "recent results stay intact"
        );
        assert!(
            tool_bodies
                .iter()
                .any(|body| body.contains("trimmed to fit the epoch")),
            "old heavy results carry a trim marker"
        );
    }

    #[test]
    fn epoch_fill_includes_system_prompt_and_tool_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let config = HybridConfig::new("m", dir.path())
            .with_epoch_percent(50)
            .with_max_context_tokens(2_000);
        let header = default_hybrid_header(dir.path());
        let epoch = Epoch::new(1, user("fix the typo"));
        assert!(!needs_compaction(
            &epoch,
            &header,
            &[],
            config.epoch_budget()
        ));

        let tools = vec![crate::core::types::ToolDefinition {
            name: "edit".to_string(),
            description: "Apply hashline edits".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "ops": {"type": "array", "items": {"type": "object"}}
                },
                "required": ["path", "ops"]
            }),
        }];
        let mut heavy = tools[0].clone();
        heavy.description = "x".repeat(8_000);
        assert!(
            needs_compaction(&epoch, &header, &[heavy], config.epoch_budget()),
            "tool schemas go on the wire and must count toward epoch fill"
        );
        assert!(!needs_compaction(
            &epoch,
            &header,
            &tools,
            config.epoch_budget()
        ));
    }

    #[test]
    fn append_only_epoch_keeps_thinking_signature() {
        let mut epoch = Epoch::new(1, user("fix it"));
        epoch.push(assistant_with_thinking("read the file", "sig-1"));
        epoch.push(tool_message("1#AB:helo"));
        epoch.push(assistant_with_thinking("done", "sig-2"));
        assert_eq!(epoch.messages.len(), 4);
        assert_eq!(epoch.messages[0].role, Role::User);
        let signatures: Vec<&str> = epoch
            .messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Thinking { signature, .. } => signature.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(signatures, vec!["sig-1", "sig-2"]);
    }

    #[test]
    fn epoch_crossing_percent_drops_thinking_and_heavy_observations() {
        let dir = tempfile::tempdir().unwrap();
        let config = HybridConfig::new("m", dir.path())
            .with_epoch_percent(20)
            .with_max_context_tokens(5_000);
        assert_eq!(config.epoch_budget(), 1_000);
        let header = default_hybrid_header(dir.path());
        let tools = Vec::new();
        let mut epoch = Epoch::new(1, user("fix the typo"));
        assert!(!needs_compaction(
            &epoch,
            &header,
            &tools,
            config.epoch_budget()
        ));

        epoch.push(assistant_with_thinking("reading", "sig-heavy"));
        epoch.push(tool_message(&"1#AB:heavy observation line\n".repeat(200)));
        assert!(
            needs_compaction(&epoch, &header, &tools, config.epoch_budget()),
            "heavy epoch must cross the 20% threshold"
        );

        let mut ledger = StateLedger::new("task-1", "fix the typo");
        let sink = MemorySink::default();
        compact_epoch(
            &mut epoch,
            &mut ledger,
            &sink,
            &config,
            config.max_context_tokens,
            "test",
        );

        assert_eq!(epoch.number, 2);
        assert_eq!(
            epoch.messages.len(),
            1,
            "new epoch starts from one user message"
        );
        let start = &epoch.messages[0];
        assert_eq!(start.role, Role::User);
        let text = match &start.content[0] {
            ContentBlock::Text { text } => text,
            other => panic!("expected text, got {other:?}"),
        };
        assert!(text.contains("TASK: fix the typo"), "{text}");
        assert!(text.contains("Continue the task"), "{text}");
        for message in &epoch.messages {
            for block in &message.content {
                assert!(
                    !matches!(block, ContentBlock::Thinking { .. }),
                    "old thinking blocks must be dropped"
                );
                assert!(
                    !matches!(block, ContentBlock::ToolResult { .. }),
                    "heavy tool observations must be dropped"
                );
            }
        }
        assert!(
            text.len() < 8_000,
            "fresh epoch must not carry the heavy observation ({} bytes)",
            text.len()
        );
        assert!(ledger.current_phase.starts_with("epoch_"));
        assert!(
            ledger
                .confirmed_facts
                .iter()
                .any(|fact| fact.starts_with("epoch summary")),
            "{:?}",
            ledger.confirmed_facts
        );
        let names = sink.names.lock().unwrap();
        assert!(
            names.iter().any(|name| name == "EpochCompacted"),
            "compaction must emit EpochCompacted, got {names:?}"
        );

        assert!(!needs_compaction(
            &epoch,
            &header,
            &tools,
            config.epoch_budget()
        ));
    }

    #[cfg(feature = "memory")]
    #[test]
    fn compaction_writes_epoch_summary_to_memory_store() {
        let dir = tempfile::tempdir().unwrap();
        let config = HybridConfig::new("m", dir.path());
        let mut epoch = Epoch::new(1, user("goal"));
        epoch.push(assistant_with_thinking("read parse_response", "sig"));
        let mut ledger = StateLedger::new("run-epoch", "goal");
        let sink = MemorySink::default();
        compact_epoch(
            &mut epoch,
            &mut ledger,
            &sink,
            &config,
            config.max_context_tokens,
            "test",
        );

        let store = MemoryStore::open(dir.path()).unwrap();
        let hits = store.search_notes("parse_response", 5);
        assert!(
            hits.iter().any(|slice| matches!(
                slice,
                crate::core::context::ContextSlice::RagNote { source, .. }
                    if source.contains("epoch_summary")
            )),
            "{hits:?}"
        );
    }

    #[test]
    fn compaction_preserves_fresh_reads_within_budget() {
        let dir = tempfile::tempdir().unwrap();
        let config = HybridConfig::new("m", dir.path());
        let mut epoch = Epoch::new(1, user("fix the typo"));
        epoch.push(assistant_with_thinking("reading", "sig"));
        epoch.push(tool_message(
            "--- src/old.rs (lines 1-1 of 1) ---\n1#ZZ:old observation",
        ));
        epoch.push(tool_message(
            "--- src/a.rs (lines 1-2 of 2) ---\n1#AA:left value\n2#AB:right value",
        ));
        epoch.push(tool_message(
            "--- src/b.rs (lines 1-1 of 1) ---\n1#CD:unrelated",
        ));
        let mut ledger = StateLedger::new("t", "fix the typo");
        let sink = MemorySink::default();

        compact_epoch(
            &mut epoch,
            &mut ledger,
            &sink,
            &config,
            config.max_context_tokens,
            "test",
        );

        assert_eq!(epoch.messages.len(), 1);
        let text = match &epoch.messages[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        let fresh = text
            .split("## FRESHLY READ")
            .nth(1)
            .and_then(|rest| rest.split("## EPOCH").next())
            .unwrap_or("");
        assert!(text.contains("FRESHLY READ"), "{text}");
        assert!(
            fresh.contains("1#AA:left value"),
            "fresh read body must be carried into the new epoch: {text}"
        );
        assert!(!fresh.contains("old observation"), "{fresh}");
        for message in &epoch.messages {
            for block in &message.content {
                assert!(!matches!(block, ContentBlock::Thinking { .. }));
                assert!(!matches!(block, ContentBlock::ToolResult { .. }));
            }
        }
        let mut small = HybridConfig::new("m", dir.path());
        small.preserve_recent_reads_tokens = 1;
        let mut epoch2 = Epoch::new(1, user("goal"));
        epoch2.push(tool_message(&format!("1#AA:{}\n", "x".repeat(4_000))));
        let mut ledger2 = StateLedger::new("t", "goal");
        compact_epoch(
            &mut epoch2,
            &mut ledger2,
            &sink,
            &small,
            small.max_context_tokens,
            "test",
        );
        let text2 = match &epoch2.messages[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text2.len() < 9_000, "{}", text2.len());
    }

    #[test]
    fn handoff_starts_from_ledger_without_replaying_dialogue() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = HybridConfig::new("m", dir.path());
        config.start_new_epoch = true;
        let mut epoch = Epoch::with_messages(
            1,
            vec![
                user("look at src/a.rs"),
                assistant_with_thinking("it needs a timeout fix", "sig"),
                user("now fix it"),
            ],
        );
        let mut ledger = StateLedger::new("t", "fix the timeout");
        ledger.record_confirmed_fact("src/a.rs:42 has the timeout");
        let sink = MemorySink::default();
        compact_epoch(
            &mut epoch,
            &mut ledger,
            &sink,
            &config,
            config.max_context_tokens,
            "Handoff",
        );
        assert_eq!(epoch.number, 2);
        let text = match &epoch.messages[0].content[0] {
            ContentBlock::Text { text } => text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("TASK: fix the timeout"), "{text}");
        assert!(text.contains("src/a.rs:42"), "{text}");
        assert!(text.contains("epoch summary"), "{text}");
    }

    #[test]
    fn summary_never_leaks_thinking_text() {
        let mut epoch = Epoch::new(1, user("goal"));
        let mut message = assistant_with_thinking("visible answer", "sig");
        if let ContentBlock::Thinking { text, .. } = &mut message.content[0] {
            *text = "SECRET-CHAIN-OF-THOUGHT".to_string();
        }
        epoch.push(message);
        let summary = render_epoch_summary(&epoch);
        let compacted = compact_messages(&epoch.messages);
        assert!(!summary.contains("SECRET"));
        assert!(!compacted.contains("SECRET"));
        assert!(compacted.contains("visible answer"));
    }

    #[test]
    fn provider_switch_reason_is_documented_in_epoch_start() {
        let dir = tempfile::tempdir().unwrap();
        let config = HybridConfig::new("m", dir.path());
        let mut epoch = Epoch::new(1, user("goal"));
        epoch.push(assistant_with_thinking("x", "foreign-sig"));
        let mut ledger = StateLedger::new("t", "goal");
        let sink = MemorySink::default();
        compact_epoch(
            &mut epoch,
            &mut ledger,
            &sink,
            &config,
            config.max_context_tokens,
            "Provider switched: starting a clean epoch",
        );
        assert_eq!(epoch.messages.len(), 1);
        assert!(matches!(
            &epoch.messages[0].content[..],
            [ContentBlock::Text { .. }]
        ));
    }
    struct FailingProvider {
        caps: crate::providers::ProviderCapabilities,
    }

    impl FailingProvider {
        fn new() -> Self {
            Self {
                caps: crate::providers::ProviderCapabilities::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for FailingProvider {
        fn id(&self) -> &str {
            "failing"
        }

        fn capabilities(&self) -> &crate::providers::ProviderCapabilities {
            &self.caps
        }

        async fn stream(
            &self,
            _req: ProviderRequest,
        ) -> Result<crate::providers::ProviderStream, ProviderError> {
            Err(ProviderError::new(
                crate::core::types::ProviderErrorKind::TransportBroken,
                "boom",
            ))
        }
    }

    #[tokio::test]
    async fn persistent_provider_failure_stops_instead_of_looping() {
        let dir = tempfile::tempdir().unwrap();
        let provider = FailingProvider::new();
        let registry = ToolRegistry::new(dir.path());
        let sink = MemorySink::default();
        let mut transcript = JsonlTranscript::new("failing", dir.path()).unwrap();
        let mut config = HybridConfig::new("m", dir.path());
        config.max_steps = 100;
        let mut ledger = None;
        let outcome = run_hybrid_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "do it",
            &mut ledger,
        )
        .await;
        assert!(
            outcome.is_err(),
            "a permanently failing provider must abort, not consume every step: {outcome:?}"
        );
        let errors = sink.names.lock().unwrap();
        assert!(
            errors.len() < 20,
            "the failure must be bounded, got {} errors",
            errors.len()
        );
    }
    struct TextProvider {
        caps: crate::providers::ProviderCapabilities,
        requests: std::sync::Mutex<Vec<ProviderRequest>>,
    }

    impl TextProvider {
        fn new() -> Self {
            Self {
                caps: crate::providers::ProviderCapabilities::default(),
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for TextProvider {
        fn id(&self) -> &str {
            "text"
        }

        fn capabilities(&self) -> &crate::providers::ProviderCapabilities {
            &self.caps
        }

        async fn stream(
            &self,
            req: ProviderRequest,
        ) -> Result<crate::providers::ProviderStream, ProviderError> {
            self.requests.lock().unwrap().push(req);
            let message = Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "<summary>looks done</summary> done".to_string(),
                }],
                tool_calls: None,
            };
            Ok(Box::pin(futures_util::stream::iter(vec![
                crate::providers::StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    message,
                },
            ])))
        }
    }

    #[tokio::test]
    async fn failed_verify_is_repaired_only_a_bounded_number_of_times() {
        let dir = tempfile::tempdir().unwrap();
        let provider = TextProvider::new();
        let registry = ToolRegistry::new(dir.path());
        let sink = MemorySink::default();
        let mut transcript = JsonlTranscript::new("verify-cap", dir.path()).unwrap();
        let mut config = HybridConfig::new("m", dir.path());
        config.max_steps = 100;
        config.verify_cmd = Some("false".to_string());
        let mut ledger = None;
        let outcome = run_hybrid_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "do it",
            &mut ledger,
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            RunOutcome::VerifyFailed {
                command: "false".to_string(),
                exit_code: 1,
                attempts: 3,
            }
        );
    }
    struct RejectingProvider {
        caps: crate::providers::ProviderCapabilities,
        calls: std::sync::atomic::AtomicUsize,
        requests: std::sync::Mutex<Vec<ProviderRequest>>,
    }

    impl RejectingProvider {
        fn new() -> Self {
            Self {
                caps: crate::providers::ProviderCapabilities::default(),
                calls: std::sync::atomic::AtomicUsize::new(0),
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for RejectingProvider {
        fn id(&self) -> &str {
            "rejecting"
        }

        fn capabilities(&self) -> &crate::providers::ProviderCapabilities {
            &self.caps
        }

        async fn stream(
            &self,
            request: ProviderRequest,
        ) -> Result<crate::providers::ProviderStream, ProviderError> {
            self.requests.lock().unwrap().push(request);
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                return Err(ProviderError::new(
                    crate::core::types::ProviderErrorKind::InvalidRequest,
                    "registry.ollama.ai/library/gemma3:270m-it-bf16 does not support tools",
                ));
            }
            let message = Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "<trine_done>done</trine_done>".to_string(),
                }],
                tool_calls: None,
            };
            Ok(Box::pin(futures_util::stream::iter(vec![
                crate::providers::StreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                    message,
                },
            ])))
        }
    }

    #[tokio::test]
    async fn a_model_without_tool_support_falls_back_to_the_text_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let provider = RejectingProvider::new();
        let registry = ToolRegistry::new(dir.path());
        let sink = MemorySink::default();
        let mut transcript = JsonlTranscript::new("no-tools", dir.path()).unwrap();
        let config = HybridConfig::new("gemma3:270m-hybrid", dir.path()).with_max_steps(4);
        let mut ledger = None;
        let outcome = run_hybrid_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "say hello",
            &mut ledger,
        )
        .await
        .expect("the turn recovers after switching protocols");
        assert_eq!(outcome, RunOutcome::Completed);
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "one rejected attempt, one text attempt");
        assert!(
            !requests[0].tools.is_empty(),
            "the first attempt still uses native tools"
        );
        assert!(
            requests[1].tools.is_empty(),
            "the fallback must not send tool schemas"
        );
        assert!(
            requests[1].system_prompt.contains("<trine_action"),
            "the text protocol rules must be injected"
        );
    }
    #[tokio::test]
    async fn auto_reports_itself_as_auto_not_hybrid() {
        let dir = tempfile::tempdir().unwrap();
        let provider = TextProvider::new();
        let registry = ToolRegistry::new(dir.path());
        let sink = MemorySink::default();
        let mut transcript = JsonlTranscript::new("auto-label", dir.path()).unwrap();
        let config = HybridConfig::new("m", dir.path())
            .with_auto(true)
            .with_max_steps(1);
        let mut ledger = None;
        run_hybrid_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "do it",
            &mut ledger,
        )
        .await
        .expect("turn completes");
        assert_eq!(sink.sessions.lock().unwrap().as_slice(), ["auto"]);
    }
    #[test]
    fn auto_epoch_default_scales_with_the_window() {
        assert_eq!(default_auto_epoch_percent(4_000), 80);
        assert_eq!(default_auto_epoch_percent(8_000), 80);
        assert_eq!(default_auto_epoch_percent(8_192), 65);
        assert_eq!(default_auto_epoch_percent(32_000), 65);
        assert_eq!(default_auto_epoch_percent(32_768), 50);
        assert_eq!(default_auto_epoch_percent(200_000), 50);
    }
    #[test]
    fn local_compaction_yields_to_native_until_the_hard_ceiling() {
        assert!(should_try_compaction(
            false,
            false,
            MIN_EXCHANGES_BETWEEN_COMPACTIONS
        ));
        assert!(!should_try_compaction(
            true,
            false,
            MIN_EXCHANGES_BETWEEN_COMPACTIONS
        ));
        assert!(should_try_compaction(
            true,
            true,
            MIN_EXCHANGES_BETWEEN_COMPACTIONS
        ));
        assert!(!should_try_compaction(
            false,
            true,
            MIN_EXCHANGES_BETWEEN_COMPACTIONS - 1
        ));
        assert_eq!(epoch_hard_ceiling(10_000), 9_000);
    }
    fn packet_text(request: &ProviderRequest) -> String {
        request
            .messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[cfg(feature = "memory")]
    #[tokio::test]
    async fn relevant_memory_is_retrieved_at_the_start_of_a_turn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("net.rs"),
            "pub fn parse_response() -> u8 { 0 }\n",
        )
        .unwrap();
        let mut store = MemoryStore::open(dir.path()).unwrap();
        store.sync_workspace().unwrap();

        let provider = TextProvider::new();
        let registry = ToolRegistry::new(dir.path());
        let sink = MemorySink::default();
        let mut transcript = JsonlTranscript::new("memory-read", dir.path()).unwrap();
        let config = HybridConfig::new("m", dir.path()).with_max_steps(1);
        let mut ledger = None;
        run_hybrid_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "fix parse_response",
            &mut ledger,
        )
        .await
        .expect("turn completes");

        let requests = provider.requests.lock().unwrap();
        let first = packet_text(&requests[0]);
        assert!(first.contains("RETRIEVED CONTEXT"), "{first}");
        assert!(first.contains("net.rs"), "{first}");
    }

    struct FakeAdvisor;

    #[async_trait::async_trait]
    impl OracleAdvisor for FakeAdvisor {
        async fn advise(&self, _brief: &crate::oracle::OracleBrief) -> Option<String> {
            Some("ORACLE SAYS: look at the parser".to_string())
        }
    }

    #[tokio::test]
    async fn oracle_advice_is_injected_into_the_repair_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let provider = TextProvider::new();
        let registry = ToolRegistry::new(dir.path());
        let sink = MemorySink::default();
        let mut transcript = JsonlTranscript::new("oracle-repair", dir.path()).unwrap();
        let mut config = HybridConfig::new("m", dir.path()).with_max_steps(6);
        config.verify_cmd = Some("false".to_string());
        config.oracle = Some(OracleHandle::new(Arc::new(FakeAdvisor)));
        let mut ledger = None;
        let outcome = run_hybrid_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "do it",
            &mut ledger,
        )
        .await
        .expect("turn ends with a verify outcome");
        assert!(matches!(outcome, RunOutcome::VerifyFailed { .. }));

        let requests = provider.requests.lock().unwrap();
        assert!(requests.len() >= 2, "{}", requests.len());
        let second = packet_text(&requests[1]);
        assert!(second.contains("ORACLE ADVICE"), "{second}");
        assert!(second.contains("ORACLE SAYS"), "{second}");
    }
    #[tokio::test]
    async fn carried_reads_from_the_other_mode_reach_the_first_request() {
        let dir = tempfile::tempdir().unwrap();
        let provider = TextProvider::new();
        let registry = ToolRegistry::new(dir.path());
        let sink = MemorySink::default();
        let mut transcript = JsonlTranscript::new("carried", dir.path()).unwrap();
        let mut config = HybridConfig::new("m", dir.path()).with_max_steps(1);
        config.carried_reads = vec![ContextSlice::RagNote {
            source: "src/a.rs".to_string(),
            relevance: 0.9,
            text: "carried file body".to_string(),
        }];
        let mut ledger = None;
        run_hybrid_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "continue",
            &mut ledger,
        )
        .await
        .expect("turn completes");

        let requests = provider.requests.lock().unwrap();
        let first = packet_text(&requests[0]);
        assert!(first.contains("CARRIED CONTEXT"), "{first}");
        assert!(first.contains("carried file body"), "{first}");
    }
}
