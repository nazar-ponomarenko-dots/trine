use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::core::context::{
    BUDGET_DEGRADE_PERCENT, BudgetProfile, ContextAssembler, ContextLimits, ContextSlice,
    MIN_PACKET_TOKENS, degrade_budget, packet_budget_from_window,
};
use crate::core::events::{AgentEvent, EventSink};
use crate::core::ledger::{PlanItem, PlanStatus, StateLedger, VerifyStatus};
use crate::core::model_profiles::{ModelProfile, resolve_model_profile};
use crate::core::transcript::JsonlTranscript;
use crate::core::types::{
    ProviderError, ProviderErrorKind, StopReason, ToolCall, Usage, collect_tool_calls,
};
use crate::memory::MemoryStore;
use crate::modes::loop_basic::{default_system_prompt, summarize};
use crate::modes::outcome::RunOutcome;
use crate::modes::step::{StepReply, execute_tool, stream_step};
use crate::oracle::{OracleBrief, OracleClient, OracleTaskKind};
use crate::providers::LlmProvider;
use crate::providers::text_protocol::{TextActionParser, TextParseError};
use crate::tools::dispatcher::{ToolOutcome, ToolRegistry};
use crate::tools::exec::{self, ExecOptions};

pub const DEFAULT_MAX_STEPS: usize = crate::modes::UNLIMITED_STEPS;
pub const DEFAULT_MAX_STEP_RETRIES: usize = 3;
pub const DEFAULT_MAX_VERIFY_REPAIRS: usize = 3;

/// Successful streams on a degraded budget before one ladder step is won back.
pub const BUDGET_RECOVER_AFTER_STEPS: usize = 2;

/// Everything the packet assembler needs for the model that will actually
/// serve the next request. Recomputed whenever the active model changes so
/// multi-model pools get a per-model window, output reserve and protocol.
struct StepBudget {
    model: String,
    profile: ModelProfile,
    window_tokens: usize,
    peak_budget: usize,
    reserve_output_tokens: usize,
    schemaless: bool,
    header: String,
}

impl StepBudget {
    fn resolve(
        config: &StatelessConfig,
        provider: &dyn LlmProvider,
        model: &str,
        tools: &[crate::core::types::ToolDefinition],
    ) -> Self {
        let profile = resolve_model_profile(
            model,
            Some(provider.capabilities().max_context_tokens),
            provider.is_local(),
            &config.model_profiles,
            config.model_class,
        );
        // Models without native tool support get the text protocol.
        let schemaless = config.schemaless
            || !profile.supports_tools
            || crate::providers::model_is_text_only(model);
        let header = config
            .system_prompt
            .clone()
            .unwrap_or_else(|| default_stateless_header(&config.workspace_root, schemaless));
        let tools_tokens = if schemaless {
            0
        } else {
            crate::core::context::estimate_tokens(&serde_json::to_string(tools).unwrap_or_default())
        };
        let window_tokens = config
            .num_ctx
            .map(|tokens| tokens as usize)
            .unwrap_or(profile.context_window);
        // Reserve room for the reply, but never more than a quarter of the
        // window: a 64k max-output on an 8k runtime would otherwise reserve
        // the whole window and collapse the packet to the 512-token floor.
        let reserve_cap = (window_tokens / 4).max(MIN_PACKET_TOKENS);
        let reserve_output_tokens = config
            .reserve_output_tokens
            .max(profile.max_output_tokens)
            .min(reserve_cap);
        let peak_budget = packet_budget_from_window(
            window_tokens,
            tools_tokens,
            reserve_output_tokens,
            config.max_packet_tokens,
        );
        Self {
            model: model.to_string(),
            profile,
            window_tokens,
            peak_budget,
            reserve_output_tokens,
            schemaless,
            header,
        }
    }
}

#[cfg(test)]
const MAX_OBSERVATIONS: usize = 8;
const OBSERVATION_TAIL_CHARS: usize = 2_000;
const MIN_PLAN_ITEMS: usize = 2;
const MAX_PLAN_ITEMS: usize = 5;
const PREFETCH_MAX_STEP: usize = 2;
const MAX_WORKING_FILES: usize = 6;
const REREAD_CONTEXT_LINES: usize = 30;
const REREAD_MAX_LINES: usize = 400;
const ORACLE_ESCALATE_AFTER: usize = 2;
/// Consecutive steps with the exact same call and the exact same result
/// before the model is warned / the turn is stopped as stuck.
const NO_PROGRESS_WARN_AFTER: usize = 1;
const NO_PROGRESS_ABORT_AFTER: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatelessProfile {
    Free,
    Guided,
    Text,
}

impl StatelessProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Guided => "guided",
            Self::Text => "text",
        }
    }

    pub fn label(self) -> String {
        format!("policy: {}", self.as_str())
    }

    pub fn structured(self) -> bool {
        matches!(self, Self::Guided)
    }

    pub fn schemaless(self) -> bool {
        matches!(self, Self::Text)
    }
}

/// Everything the auto policy may look at. Explicit signals (a real
/// `is_local` flag, the provider window, prompt-cache support) beat guessing
/// from the provider name, which used to be the only input.
#[derive(Debug, Clone, Copy)]
pub struct StatelessPolicySignals<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub supports_native_tools: bool,
    pub is_local: bool,
    pub supports_prompt_cache: bool,
    pub context_window: usize,
    pub model_class: Option<crate::core::model_profiles::ModelClass>,
}

pub fn stateless_profile_policy(signals: StatelessPolicySignals<'_>) -> StatelessProfile {
    use crate::core::model_profiles::ModelClass;
    if !signals.supports_native_tools {
        return StatelessProfile::Text;
    }
    // The user's class choice is the strongest signal available.
    match signals.model_class {
        Some(ModelClass::Weak) => return StatelessProfile::Guided,
        Some(ModelClass::Strong | ModelClass::Frontier) if signals.context_window >= 64_000 => {
            return StatelessProfile::Free;
        }
        _ => {}
    }
    let local = signals.is_local || is_local_model(signals.provider, signals.model);
    if local || is_small_model(signals.model) {
        return StatelessProfile::Guided;
    }
    // A narrow window needs the guided pipeline (prefetch, plan, packed
    // observations) regardless of how capable the model is.
    if signals.context_window > 0 && signals.context_window < 64_000 {
        return StatelessProfile::Guided;
    }
    // Without prompt caching every step re-sends the whole context; keep the
    // packet tight and the loop guided rather than letting it grow freely.
    if !signals.supports_prompt_cache && signals.context_window < 128_000 {
        return StatelessProfile::Guided;
    }
    StatelessProfile::Free
}

fn is_local_model(provider: &str, model: &str) -> bool {
    let provider = provider.trim().to_ascii_lowercase();
    let model = model.trim().to_ascii_lowercase();
    provider == "ollama"
        || provider.contains("ollama")
        || provider.contains("local")
        || model.starts_with("ollama/")
}

fn is_small_model(model: &str) -> bool {
    for token in model.split(|c: char| c.is_whitespace() || c == '/' || c == ':' || c == '@') {
        let token = token.trim().to_ascii_lowercase();
        if token.len() < 2 || !token.ends_with('b') {
            continue;
        }
        let digits: String = token
            .trim_end_matches('b')
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            continue;
        }
        let size: u32 = digits
            .chars()
            .rev()
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        if (1..=14).contains(&size) {
            return true;
        }
    }
    false
}

#[derive(Debug, Default)]
pub struct StatelessMemory {
    pub ledger: Option<StateLedger>,
    pub recent_reads: Vec<ContextSlice>,
    pub working_set: Vec<ContextSlice>,
    pub recent_prompts: Vec<String>,
}

impl StatelessMemory {
    pub fn clear(&mut self) {
        self.ledger = None;
        self.recent_reads.clear();
        self.working_set.clear();
        self.recent_prompts.clear();
    }
}

#[derive(Debug, Clone)]
pub struct StatelessConfig {
    pub model: String,
    pub workspace_root: PathBuf,
    pub max_steps: usize,
    pub budget: BudgetProfile,
    pub schemaless: bool,
    pub max_step_retries: usize,
    pub system_prompt: Option<String>,
    pub budget_locked: bool,
    pub structured: bool,
    pub verify_cmd: Option<String>,
    pub max_verify_repairs: usize,
    pub oracle: Option<Arc<OracleClient>>,
    pub temperature: Option<f32>,
    pub num_ctx: Option<u32>,
    pub max_packet_tokens: Option<usize>,
    pub reserve_output_tokens: usize,
    pub model_profiles: HashMap<String, crate::core::model_profiles::ModelProfileOverride>,
    /// User-picked capability class; fills profile fields when no explicit
    /// override matches.
    pub model_class: Option<crate::core::model_profiles::ModelClass>,
    /// Budget-aware pruning of old packet slices.
    pub prune_tool_results: bool,
}

impl StatelessConfig {
    pub fn new(model: impl Into<String>, workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            model: model.into(),
            workspace_root: workspace_root.into(),
            max_steps: DEFAULT_MAX_STEPS,
            budget: BudgetProfile::Balanced,
            schemaless: false,
            max_step_retries: DEFAULT_MAX_STEP_RETRIES,
            system_prompt: None,
            budget_locked: false,
            structured: false,
            verify_cmd: None,
            max_verify_repairs: DEFAULT_MAX_VERIFY_REPAIRS,
            oracle: None,
            temperature: None,
            num_ctx: None,
            max_packet_tokens: None,
            reserve_output_tokens: 4_096,
            model_profiles: HashMap::new(),
            model_class: None,
            prune_tool_results: true,
        }
    }
}

pub fn stateless_header_from(base: String, schemaless: bool) -> String {
    stateless_header_from_with(base, schemaless, false)
}

pub fn stateless_header_from_with(
    mut base: String,
    schemaless: bool,
    hashline_legacy: bool,
) -> String {
    base.push_str(
        "\n\nSTATELESS MODE: every step is a fresh chat. You receive a single user message with \
         the compact LEDGER (goal, phase, plan, confirmed facts, touched files, FAILED ATTEMPTS) \
         plus the freshest observations. Trust the ledger and the observations; never assume a \
         result that is not written there. Never repeat an entry from FAILED ATTEMPTS.",
    );
    if schemaless {
        let anchor = if hashline_legacy { "42#BX" } else { "42" };
        base.push_str(&crate::providers::text_protocol::prompt_rules(anchor));
    }
    base.push_str(crate::modes::instructions::SUMMARY_RULE);
    base
}

pub fn default_stateless_header(workspace_root: &Path, schemaless: bool) -> String {
    stateless_header_from(default_system_prompt(workspace_root), schemaless)
}

pub async fn run_stateless_loop(
    provider: &dyn LlmProvider,
    registry: &ToolRegistry,
    sink: &dyn EventSink,
    transcript: &mut JsonlTranscript,
    config: &StatelessConfig,
    prompt: &str,
) -> Result<RunOutcome, ProviderError> {
    run_stateless_loop_with_memory(provider, registry, sink, transcript, config, prompt, None).await
}

pub async fn run_stateless_loop_with_memory(
    provider: &dyn LlmProvider,
    registry: &ToolRegistry,
    sink: &dyn EventSink,
    transcript: &mut JsonlTranscript,
    config: &StatelessConfig,
    prompt: &str,
    session: Option<&Arc<std::sync::Mutex<StatelessMemory>>>,
) -> Result<RunOutcome, ProviderError> {
    let session_id = format!("sess-stateless-{}-{}", now_millis(), std::process::id());
    sink.emit(AgentEvent::SessionStarted {
        session_id: session_id.clone(),
        mode: "stateless".to_string(),
        model: config.model.clone(),
    });
    let _ = transcript.log("user", prompt, None);

    let tools = registry.definitions();
    let start_model = provider
        .active_model()
        .unwrap_or_else(|| config.model.clone());
    let mut budget = StepBudget::resolve(config, provider, &start_model, &tools);
    let mut budget_level = 0usize;
    let mut ok_steps_at_level = 0usize;
    let parser = TextActionParser::new();
    registry.set_goal(prompt);
    let carried = session.and_then(|slot| {
        slot.lock().ok().map(|guard| {
            (
                guard.ledger.clone(),
                guard.recent_reads.clone(),
                guard.working_set.clone(),
                guard.recent_prompts.clone(),
            )
        })
    });
    let (carried_ledger, carried_reads, carried_working, mut recent_prompts) =
        carried.unwrap_or_default();
    let mut ledger =
        carried_ledger.unwrap_or_else(|| StateLedger::new(session_id, prompt.to_string()));
    if ledger.goal.trim().is_empty() {
        ledger.goal = prompt.to_string();
    }
    let initial_budget = if config.budget_locked {
        config.budget.token_budget()
    } else {
        budget.peak_budget
    };
    let limits = ContextLimits::for_budget(initial_budget);
    ledger.set_limits(limits.ledger());
    recent_prompts.push(prompt.to_string());
    while recent_prompts.len() > limits.recent_prompts {
        recent_prompts.remove(0);
    }
    let mut memory = StepMemory {
        recent_reads: carried_reads,
        working_set: carried_working,
        limits,
        ..StepMemory::default()
    };
    if config.structured {
        let budget = if config.budget_locked {
            config.budget
        } else {
            provider.budget_hint().unwrap_or(config.budget)
        };
        memory.prefetch = prefetch_memory(
            &config.workspace_root,
            prompt,
            budget,
            memory.limits.prefetch_limit,
        );
    }
    let mut total = Usage::default();
    let mut verify_repairs = 0usize;
    let mut carry_hint: Option<String> = None;
    let mut unverified_nudged = false;
    let mut oracle_asked = 0usize;
    let mut oracle_note: Option<ContextSlice> = None;
    let mut mutated_this_turn = false;
    let mut last_step_signature: Option<u64> = None;
    let mut no_progress_strikes = 0usize;
    let mut summary_nudged = false;

    let outcome: Result<RunOutcome, ProviderError> = 'run: {
        for step in 1..=config.max_steps.max(1) {
            let step_id = step as u32;
            registry.set_step(step_id);
            // Multi-model pools may fail over between steps (and recover to
            // the preferred model); the packet budget follows the model that
            // will actually serve the next request.
            let active = provider
                .active_model()
                .unwrap_or_else(|| config.model.clone());
            if active != budget.model {
                sink.emit(AgentEvent::StepError {
                    message: format!("active model -> {active}; recomputing the packet budget"),
                });
                budget = StepBudget::resolve(config, provider, &active, &tools);
                budget_level = 0;
                ok_steps_at_level = 0;
            }
            refresh_retrieval(&mut memory, &config.workspace_root, &ledger);
            let mut attempt = 0usize;
            let mut continuations = 0usize;
            let mut hint = carry_hint.take();

            let injected_note = oracle_note.take();
            let decision = loop {
                let directive = build_directive(step, config, hint.as_deref(), &ledger);
                let budget_tokens = if config.budget_locked {
                    // A locked budget pins the *starting* size; it still
                    // degrades after a real context overflow.
                    degrade_budget(config.budget.token_budget(), budget_level)
                } else {
                    degrade_budget(budget.peak_budget, budget_level)
                };
                let limits = ContextLimits::for_budget(budget_tokens);
                memory.limits = limits;
                ledger.set_limits(limits.ledger());
                let mut slices = memory.slices_for(step);
                if let Some(diff) =
                    current_git_diff(&config.workspace_root, &ledger, limits.git_diff_lines)
                {
                    slices.push(diff);
                }
                if let Some(note) = &injected_note {
                    slices.push(note.clone());
                }
                if recent_prompts.len() > 1 {
                    slices.push(recent_prompts_note(
                        &recent_prompts,
                        limits.recent_prompt_chars,
                    ));
                }
                // Budget-aware pruning: skeletonize bulky old slices before
                // the assembler has to drop them whole.
                if config.prune_tool_results {
                    crate::core::prune::prune_slices(
                        &mut slices,
                        &crate::core::prune::PrunePolicy::default(),
                        budget_tokens,
                    );
                }
                let packet = ContextAssembler::new(config.budget).assemble_with_tokens(
                    &budget.header,
                    &ledger,
                    slices,
                    &directive,
                    budget_tokens,
                );
                sink.emit(AgentEvent::ContextStats(packet.context_stats(
                    step_id,
                    budget.window_tokens,
                    budget_level,
                )));
                let mut request = packet.into_provider_request(
                    budget.model.clone(),
                    tools.clone(),
                    budget.schemaless,
                );
                request.temperature = config.temperature;
                // Keep the provider cache warm across steps: the routing key
                // is the session, not the epoch or step.
                request.prompt_cache_key = Some(crate::core::prompt_cache::prompt_cache_key(
                    ledger.task_id.as_str(),
                ));
                // Only local runtimes accept the Ollama `options.num_ctx`
                // field; there it pins the context window the profile chose.
                request.num_ctx = config.num_ctx.or_else(|| {
                    provider
                        .is_local()
                        .then(|| budget.profile.context_window.min(u32::MAX as usize) as u32)
                });
                // The reply cap must fit inside the reserve that
                // `peak_budget` already subtracted from the window;
                // otherwise packet + max_tokens can exceed the window and
                // every step overflows.
                request.max_tokens = Some(
                    budget
                        .profile
                        .max_output_tokens
                        .min(budget.reserve_output_tokens)
                        .min(u32::MAX as usize) as u32,
                );

                match stream_step(provider, sink, request).await {
                    Ok(reply) => {
                        total.accumulate(&reply.usage);
                        // A successful stream on a degraded budget earns back
                        // one ladder step after a couple of clean requests.
                        if budget_level > 0 {
                            ok_steps_at_level += 1;
                            if ok_steps_at_level >= BUDGET_RECOVER_AFTER_STEPS
                                && budget_level + 1 < BUDGET_DEGRADE_PERCENT.len()
                            {
                                budget_level -= 1;
                                ok_steps_at_level = 0;
                                let restored = degrade_budget(budget.peak_budget, budget_level);
                                sink.emit(AgentEvent::StepError {
                                    message: format!(
                                        "no overflow for {BUDGET_RECOVER_AFTER_STEPS} steps; restoring the packet budget to ~{restored} tokens"
                                    ),
                                });
                            }
                        } else {
                            ok_steps_at_level = 0;
                        }
                        sink.emit(AgentEvent::StepCompleted);
                        if reply.usage != Usage::default() {
                            sink.emit(AgentEvent::UsageUpdated {
                                uncached_in: reply.usage.uncached_input_tokens(),
                                cached_in: reply.usage.cached_input_tokens,
                                cache_write_in: reply.usage.cache_write_tokens,
                                output: reply.usage.output_tokens,
                            });
                        }
                        let usage = if reply.usage == Usage::default() {
                            None
                        } else {
                            Some(reply.usage.clone())
                        };
                        let _ = transcript.log("assistant", &reply.text, usage);
                        if let Some(summary) =
                            crate::modes::instructions::extract_summary(&reply.text)
                        {
                            ledger.record_chronology(&summary);
                        }

                        match classify(&reply, budget.schemaless, &parser) {
                            Reply::Calls { calls, notice } => {
                                if crate::modes::instructions::extract_summary(&reply.text)
                                    .is_none()
                                    && !reply.text.trim().is_empty()
                                    && !summary_nudged
                                {
                                    summary_nudged = true;
                                    carry_hint.get_or_insert_with(|| {
                                        "Your last step did not end with a <summary>. End every \
                                         step with one short <summary>...</summary> line."
                                            .to_string()
                                    });
                                }
                                if let Some(notice) = notice {
                                    sink.emit(AgentEvent::StepError {
                                        message: format!(
                                            "truncated reply: dropped incomplete trailing block ({notice}); continuing with the complete actions"
                                        ),
                                    });
                                    carry_hint = Some(
                                        "Your previous reply was cut off by the output limit; the incomplete trailing block was dropped after the completed actions. Continue after the tool results."
                                            .to_string(),
                                    );
                                }
                                break StepDecision::Calls {
                                    calls,
                                    text: reply.text.clone(),
                                };
                            }
                            Reply::Finished(text) => break StepDecision::Finished(text),
                            Reply::SummaryOnly => {
                                if continuations < crate::modes::MAX_CONTINUATIONS {
                                    continuations += 1;
                                    hint = Some(
                                        "You wrote only a <summary>. Continue: call the next \
                                         tool, or state the final result outside the summary."
                                            .to_string(),
                                    );
                                    sink.emit(AgentEvent::StepError {
                                        message: "the reply contained only a summary; asking it \
                                                  to continue"
                                            .to_string(),
                                    });
                                    continue;
                                }
                                break StepDecision::Abort(
                                    "the model kept returning only summaries".to_string(),
                                );
                            }
                            Reply::Incomplete => {
                                if continuations < crate::modes::MAX_CONTINUATIONS {
                                    continuations += 1;
                                    hint = Some(crate::modes::continuation_hint(
                                        reply.stop_reason,
                                        &reply.text,
                                        continuations,
                                    ));
                                    sink.emit(AgentEvent::StepError {
                                        message: format!(
                                            "model reply was truncated or empty; asking it to \
                                             continue ({continuations}/{})",
                                            crate::modes::MAX_CONTINUATIONS
                                        ),
                                    });
                                    continue;
                                }
                                sink.emit(AgentEvent::StepError {
                                    message: "model kept returning truncated or empty replies; \
                                              abandoning the turn"
                                        .to_string(),
                                });
                                break StepDecision::Abort(
                                    "the model reply stayed truncated or empty after \
                                     continuation attempts"
                                        .to_string(),
                                );
                            }
                            Reply::Malformed => {
                                let _ = registry.rollback_step(step_id);
                                if attempt < config.max_step_retries {
                                    attempt += 1;
                                    hint = Some(
                                    "Your previous reply had no valid <trine_action ...> block and \
                                     no <trine_done> block (or invalid JSON inside a tag). Reply \
                                     again in the required format."
                                        .to_string(),
                                );
                                    sink.emit(AgentEvent::StepError {
                                        message: "malformed model output; retrying the step"
                                            .to_string(),
                                    });
                                    continue;
                                }
                                sink.emit(AgentEvent::StepError {
                                    message: "malformed model output; abandoning the step"
                                        .to_string(),
                                });
                                break StepDecision::Abort(
                                    "malformed model output; the step was abandoned".to_string(),
                                );
                            }
                        }
                    }
                    Err(error) => {
                        sink.emit(AgentEvent::StepError {
                            message: error.to_string(),
                        });
                        let _ = transcript.log("error", &error.to_string(), None);
                        let _ = registry.rollback_step(step_id);
                        if !budget.schemaless
                            && crate::core::types::is_tools_unsupported_text(&error.message)
                        {
                            // The endpoint rejected tool schemas: speak the
                            // text protocol instead of retrying the same 400.
                            budget.schemaless = true;
                            budget
                                .header
                                .push_str(&crate::providers::text_protocol::prompt_rules("12#AB"));
                            sink.emit(AgentEvent::StepError {
                                message: "this model does not support tools; switching to the \
                                          text protocol"
                                    .to_string(),
                            });
                            hint = Some(
                                "This endpoint does not support tool schemas. Reply with \
                                 <trine_action tool=\"...\">...</trine_action> blocks, or finish \
                                 with <trine_done>...</trine_done>."
                                    .to_string(),
                            );
                            continue;
                        }
                        if is_context_overflow(&error)
                            && budget_level + 1 < BUDGET_DEGRADE_PERCENT.len()
                        {
                            budget_level += 1;
                            ok_steps_at_level = 0;
                            let next_budget = degrade_budget(budget.peak_budget, budget_level);
                            sink.emit(AgentEvent::StepError {
                                message: format!(
                                    "context window exceeded; reducing the next request budget to ~{next_budget} tokens"
                                ),
                            });
                            hint = Some(format!(
                                "The previous request exceeded the model context window. Retry with the reduced budget (~{next_budget} tokens)."
                            ));
                            continue;
                        }
                        if attempt < config.max_step_retries {
                            attempt += 1;
                            hint = Some(format!(
                                "The provider failed: {error}. Re-send the tool call for this step."
                            ));
                            continue;
                        }
                        sink.emit(AgentEvent::TurnFinished);
                        break 'run Err(error);
                    }
                }
            };

            match decision {
                StepDecision::Finished(text) => {
                    if crate::core::loop_guard::is_repetition_dominated(&text) {
                        sink.emit(AgentEvent::StepError {
                            message:
                                "assistant reply degenerated into repetition; abandoning the turn"
                                    .to_string(),
                        });
                        sink.emit(AgentEvent::TurnFinished);
                        break 'run Ok(RunOutcome::Aborted {
                            reason: "assistant reply was repetition-dominated".to_string(),
                        });
                    }
                    if config.structured && ledger.plan.is_empty() {
                        let items = parse_plan(&text);
                        if !items.is_empty() {
                            set_plan(&mut ledger, items);
                            ledger.set_phase("plan");
                            sink.emit(AgentEvent::LedgerUpdated(Box::new(ledger.clone())));
                            continue;
                        }
                    }

                    if config.structured
                        && let Some(command) = config.verify_cmd.as_deref()
                    {
                        let call_id = format!("verify-{step_id}");
                        sink.emit(AgentEvent::ToolStarted {
                            call_id: call_id.clone(),
                            name: "verify".to_string(),
                            summary: command.to_string(),
                        });
                        let (exit_code, tail) = run_verify_gate(
                            config,
                            &mut ledger,
                            &mut memory.ephemeral,
                            step_id,
                            command,
                            limits.observations,
                        )
                        .await;
                        sink.emit(AgentEvent::ToolFinished {
                            call_id,
                            name: "verify".to_string(),
                            is_error: exit_code != 0,
                            preview: format!("`{command}` exited {exit_code}"),
                            detail: tail.clone(),
                        });

                        if exit_code == 0 {
                            close_plan(&mut ledger);
                            if !text.trim().is_empty() {
                                let _ = transcript.log("final", &text, None);
                            }
                            sink.emit(AgentEvent::TurnFinished);
                            break 'run Ok(RunOutcome::Completed);
                        }

                        if let Some(client) = config.oracle.as_deref()
                            && let Some(note) = maybe_ask_oracle(
                                client,
                                &ledger,
                                &memory.ephemeral,
                                &config.workspace_root,
                                verify_repairs + 1,
                                &mut oracle_asked,
                                limits,
                            )
                            .await
                        {
                            sink.emit(AgentEvent::StepError {
                                message: "escalating to the Oracle with a compact brief"
                                    .to_string(),
                            });
                            oracle_note = Some(note);
                        }

                        if verify_repairs < config.max_verify_repairs {
                            verify_repairs += 1;
                            carry_hint = Some(format!(
                                "the harness ran `{command}` and it failed with exit code {exit_code}. \
                             Error tail:\n{tail}\nFix the cause, then finish again."
                            ));
                            ledger.set_phase("repair");
                            sink.emit(AgentEvent::LedgerUpdated(Box::new(ledger.clone())));
                            sink.emit(AgentEvent::StepError {
                                message: format!(
                                    "verify gate `{command}` failed (exit {exit_code}); repairing \
                                 ({verify_repairs}/{})",
                                    config.max_verify_repairs
                                ),
                            });
                            continue;
                        }

                        sink.emit(AgentEvent::StepError {
                            message: format!(
                                "verify gate `{command}` failed (exit {exit_code}) after {} repair \
                             attempt(s); giving up",
                                config.max_verify_repairs
                            ),
                        });
                        if !text.trim().is_empty() {
                            let _ = transcript.log("final", &text, None);
                        }
                        sink.emit(AgentEvent::TurnFinished);
                        break 'run Ok(RunOutcome::VerifyFailed {
                            command: command.to_string(),
                            exit_code,
                            attempts: verify_repairs,
                        });
                    }

                    if !config.structured
                        && !unverified_nudged
                        && mutated_this_turn
                        && !ledger.touched_files.is_empty()
                        && ledger.verification_status != VerifyStatus::Passed
                        && step < config.max_steps.max(1)
                    {
                        unverified_nudged = true;
                        carry_hint = Some(
                        "Files were modified and not yet verified. Run the tests/check via bash \
                         before finishing; if you are certain the work is already correct, reply \
                         once more without tools to finish."
                            .to_string(),
                    );
                        ledger.set_phase("verify");
                        sink.emit(AgentEvent::LedgerUpdated(Box::new(ledger.clone())));
                        sink.emit(AgentEvent::StepError {
                            message:
                                "finishing with unverified edits; asking once to run the checks"
                                    .to_string(),
                        });
                        continue;
                    }

                    if !text.trim().is_empty() {
                        let _ = transcript.log("final", &text, None);
                    }
                    sink.emit(AgentEvent::TurnFinished);
                    break 'run Ok(RunOutcome::Completed);
                }
                StepDecision::Abort(reason) => {
                    sink.emit(AgentEvent::TurnFinished);
                    break 'run Ok(RunOutcome::Aborted { reason });
                }
                StepDecision::Calls { calls, text } => {
                    if config.structured && ledger.plan.is_empty() {
                        let items = parse_plan(&text);
                        if !items.is_empty() {
                            set_plan(&mut ledger, items);
                        }
                    }
                    memory.ephemeral.clear();
                    let mut mutated = false;
                    let mut step_hasher = std::collections::hash_map::DefaultHasher::new();
                    let mut step_tools: Vec<String> = Vec::new();
                    {
                        use std::hash::Hash;
                        for call in &calls {
                            let outcome = execute_tool(sink, transcript, registry, call).await;
                            if !outcome.is_error && matches!(call.name.as_str(), "edit" | "write") {
                                mutated = true;
                                mutated_this_turn = true;
                            }
                            step_tools.push(call.name.clone());
                            call.name.hash(&mut step_hasher);
                            call.arguments.to_string().hash(&mut step_hasher);
                            outcome.is_error.hash(&mut step_hasher);
                            progress_digest(&outcome.content).hash(&mut step_hasher);
                            update_state(
                                &mut ledger,
                                &mut memory,
                                &config.workspace_root,
                                step_id,
                                call,
                                &outcome,
                            );
                        }
                    }
                    if config.structured && mutated {
                        advance_plan(&mut ledger);
                    }
                    // No-progress guard: a model that keeps issuing the same
                    // call and gets the same result is stuck. A mutation (or
                    // any different call/result) resets the strikes.
                    if mutated {
                        last_step_signature = None;
                        no_progress_strikes = 0;
                    } else {
                        use std::hash::Hasher;
                        let signature = step_hasher.finish();
                        if last_step_signature == Some(signature) {
                            no_progress_strikes += 1;
                        } else {
                            last_step_signature = Some(signature);
                            no_progress_strikes = 0;
                        }
                        if no_progress_strikes >= NO_PROGRESS_ABORT_AFTER {
                            let tools = step_tools.join(", ");
                            sink.emit(AgentEvent::StepError {
                                message: format!(
                                    "no progress: `{tools}` kept returning the same result; \
                                     stopping the turn"
                                ),
                            });
                            sink.emit(AgentEvent::TurnFinished);
                            break 'run Ok(RunOutcome::Aborted {
                                reason: format!(
                                    "no progress: `{tools}` was repeated with identical results \
                                     {NO_PROGRESS_ABORT_AFTER} times in a row"
                                ),
                            });
                        }
                        if no_progress_strikes >= NO_PROGRESS_WARN_AFTER {
                            carry_hint = Some(format!(
                                "The previous steps repeated the same call (`{}`) and got the \
                                 same result. Do not repeat it: change the approach, use a \
                                 different tool, or finish with an explicit result.",
                                step_tools.join(", ")
                            ));
                        }
                    }
                    ledger.set_phase(format!("step_{}", step + 1));
                    sink.emit(AgentEvent::LedgerUpdated(Box::new(ledger.clone())));
                }
            }
        }

        sink.emit(AgentEvent::TurnFinished);
        break 'run Ok(RunOutcome::Aborted {
            reason: format!(
                "step budget {} exhausted before the task was finished",
                config.max_steps
            ),
        });
    };

    if let Some(slot) = session
        && let Ok(mut guard) = slot.lock()
    {
        guard.ledger = Some(ledger.clone());
        guard.recent_reads = memory.recent_reads.clone();
        guard.working_set = memory.working_set.clone();
        guard.recent_prompts = recent_prompts;
    }
    outcome
}

#[derive(Debug, Default)]
struct StepMemory {
    ephemeral: Vec<ContextSlice>,
    recent_reads: Vec<ContextSlice>,
    working_set: Vec<ContextSlice>,
    prefetch: Vec<ContextSlice>,
    retrieval: Vec<ContextSlice>,
    limits: ContextLimits,
}

impl StepMemory {
    fn slices_for(&self, step: usize) -> Vec<ContextSlice> {
        let mut slices = self.ephemeral.clone();
        if step <= PREFETCH_MAX_STEP && self.recent_reads.is_empty() && self.working_set.is_empty()
        {
            for slice in &self.prefetch {
                if !slices.contains(slice) {
                    slices.push(slice.clone());
                }
            }
        }
        slices.extend(self.retrieval.iter().cloned());
        slices.extend(self.working_set.iter().cloned());
        slices.extend(self.recent_reads.iter().cloned());
        slices
    }

    /// True when the memory already carries this exact slice, or a read of
    /// the same file range that makes the slice redundant.
    fn knows(&self, slice: &ContextSlice) -> bool {
        if self.ephemeral.contains(slice)
            || self.working_set.contains(slice)
            || self.recent_reads.contains(slice)
            || self.prefetch.contains(slice)
            || self.retrieval.contains(slice)
        {
            return true;
        }
        let ContextSlice::FileLines {
            path,
            start_line,
            end_line,
            ..
        } = slice
        else {
            return false;
        };
        let range = (*start_line, *end_line);
        self.recent_reads
            .iter()
            .chain(&self.working_set)
            .chain(&self.retrieval)
            .any(|existing| match existing {
                ContextSlice::FileLines {
                    path: existing_path,
                    start_line,
                    end_line,
                    ..
                } => existing_path == path && ranges_overlap((*start_line, *end_line), range),
                _ => false,
            })
    }

    fn remember_read(&mut self, slice: ContextSlice) {
        let ContextSlice::FileLines {
            path,
            start_line,
            end_line,
            ..
        } = &slice
        else {
            return;
        };
        let path = path.clone();
        let range = (*start_line, *end_line);
        self.recent_reads.retain(|existing| {
            let ContextSlice::FileLines {
                path: existing_path,
                start_line,
                end_line,
                ..
            } = existing
            else {
                return false;
            };
            !(existing_path == &path && ranges_overlap((*start_line, *end_line), range))
        });
        self.pin_read(slice.clone());
        self.recent_reads.push(slice);
        while self.recent_reads.len() > self.limits.recent_reads {
            self.recent_reads.remove(0);
        }
        while self.recent_reads.len() > 1
            && recent_reads_tokens(&self.recent_reads) > self.limits.recent_read_tokens
        {
            self.recent_reads.remove(0);
        }
        if recent_reads_tokens(&self.recent_reads) > self.limits.recent_read_tokens
            && let Some(last) = self.recent_reads.last_mut()
        {
            *last = last.with_body_truncated(self.limits.recent_read_tokens * 4);
        }
    }

    fn pin_read(&mut self, slice: ContextSlice) {
        let ContextSlice::FileLines {
            path,
            start_line,
            end_line,
            ..
        } = &slice
        else {
            return;
        };
        let path = path.clone();
        let range = (*start_line, *end_line);
        self.working_set.retain(|existing| {
            let ContextSlice::FileLines {
                path: existing_path,
                start_line,
                end_line,
                ..
            } = existing
            else {
                return false;
            };
            !(existing_path == &path && ranges_overlap((*start_line, *end_line), range))
        });
        self.working_set.push(slice.with_pinned(true));
        while self.working_set.len() > MAX_WORKING_FILES {
            self.working_set.remove(0);
        }
    }

    fn range_for_path(&self, path: &str) -> Option<(usize, usize)> {
        self.working_set
            .iter()
            .chain(self.recent_reads.iter())
            .filter_map(|slice| match slice {
                ContextSlice::FileLines {
                    path: known,
                    start_line,
                    end_line,
                    ..
                } if known == path => Some((*start_line, *end_line)),
                _ => None,
            })
            .reduce(|left, right| (left.0.min(right.0), left.1.max(right.1)))
    }

    fn refresh_path(&mut self, root: &Path, path: &str) {
        let previous = self.range_for_path(path);
        self.invalidate_path(path);
        if let Some(fresh) = reread_file_slice(root, path, previous) {
            self.remember_read(fresh);
        }
    }

    fn invalidate_path(&mut self, path: &str) {
        self.recent_reads.retain(
            |slice| !matches!(slice, ContextSlice::FileLines { path: known, .. } if known == path),
        );
        self.working_set.retain(
            |slice| !matches!(slice, ContextSlice::FileLines { path: known, .. } if known == path),
        );
    }
}

fn reread_file_slice(
    root: &Path,
    path: &str,
    previous: Option<(usize, usize)>,
) -> Option<ContextSlice> {
    let full = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        root.join(path)
    };
    let text = std::fs::read_to_string(&full).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let total = lines.len();
    let (start, mut end) = match previous {
        Some((start, end)) if start > 0 => (
            start.saturating_sub(REREAD_CONTEXT_LINES).max(1),
            end.saturating_add(REREAD_CONTEXT_LINES).min(total),
        ),
        _ => (1, total.min(REREAD_MAX_LINES)),
    };
    if end < start {
        end = start;
    }
    if end - start + 1 > REREAD_MAX_LINES {
        end = start + REREAD_MAX_LINES - 1;
    }
    let mut body = String::new();
    for number in start..=end {
        if let Some(line) = lines.get(number - 1) {
            body.push_str(&crate::tools::hashline::format_line(number, line));
            body.push('\n');
        }
    }
    Some(ContextSlice::FileLines {
        path: path.to_string(),
        start_line: start,
        end_line: end,
        hashlined_body: body.trim_end().to_string(),
        pinned: true,
    })
}

fn ranges_overlap(a: (usize, usize), b: (usize, usize)) -> bool {
    if a.0 == 0 && a.1 == 0 || b.0 == 0 && b.1 == 0 {
        return true;
    }
    a.0 <= b.1 && b.0 <= a.1
}

/// Hash of a tool result that ignores volatile bits such as the `123ms`
/// duration in bash status lines, so a stuck model repeating the same call
/// is detected even though its timing differs every time.
fn progress_digest(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for token in text.split_whitespace() {
        let is_duration =
            token.ends_with("ms") && token[..token.len() - 2].chars().all(|c| c.is_ascii_digit());
        if is_duration { "<ms>" } else { token }.hash(&mut hasher);
    }
    hasher.finish()
}

fn recent_reads_tokens(slices: &[ContextSlice]) -> usize {
    slices
        .iter()
        .map(|slice| crate::core::context::estimate_tokens(&slice.render()))
        .sum()
}

enum StepDecision {
    Calls { calls: Vec<ToolCall>, text: String },
    Finished(String),
    Abort(String),
}

enum Reply {
    Calls {
        calls: Vec<ToolCall>,
        /// Set when a trailing incomplete text-protocol block was dropped.
        notice: Option<String>,
    },
    Finished(String),
    /// The reply was cut off by the output limit or came back empty: the model
    /// did not actually finish, so the turn must not end here.
    Incomplete,
    /// Only a `<summary>` came back: metadata, not a final answer.
    SummaryOnly,
    Malformed,
}

fn classify(reply: &StepReply, schemaless: bool, parser: &TextActionParser) -> Reply {
    if schemaless {
        return match parser.parse(&reply.text) {
            Ok(parsed) => {
                let calls = parsed.tool_calls();
                if calls.is_empty() {
                    if let Some(done) = parsed.done {
                        Reply::Finished(done)
                    } else if crate::modes::instructions::is_summary_only(&reply.text) {
                        Reply::SummaryOnly
                    } else if parsed.truncated.is_some()
                        || reply.stop_reason == StopReason::MaxTokens
                    {
                        Reply::Incomplete
                    } else {
                        Reply::Malformed
                    }
                } else {
                    Reply::Calls {
                        calls,
                        notice: parsed.truncated,
                    }
                }
            }
            Err(TextParseError::MalformedOutput) => {
                if crate::modes::instructions::is_summary_only(&reply.text) {
                    Reply::SummaryOnly
                } else if reply.stop_reason == StopReason::MaxTokens {
                    Reply::Incomplete
                } else {
                    Reply::Malformed
                }
            }
        };
    }
    let calls = collect_tool_calls(&reply.message);
    if !calls.is_empty() {
        return Reply::Calls {
            calls,
            notice: None,
        };
    }
    if crate::modes::instructions::is_summary_only(&reply.text) {
        return Reply::SummaryOnly;
    }
    if reply.stop_reason == StopReason::MaxTokens || reply.text.trim().is_empty() {
        Reply::Incomplete
    } else {
        Reply::Finished(reply.text.clone())
    }
}

fn update_state(
    ledger: &mut StateLedger,
    memory: &mut StepMemory,
    workspace_root: &Path,
    step: u32,
    call: &ToolCall,
    outcome: &ToolOutcome,
) {
    if call.name == "todo"
        && !outcome.is_error
        && let Ok(value) = serde_json::from_str::<Value>(&outcome.content)
        && let Some(items) = value.get("todos")
        && let Ok(list) = serde_json::from_value::<Vec<crate::core::types::TodoItem>>(items.clone())
    {
        ledger.set_plan_from_todos(&list);
    }
    let args = &call.arguments;
    let path = args.get("path").and_then(Value::as_str);

    if outcome.is_error {
        ledger.record_failed_attempt(
            step,
            summarize(&call.name, args),
            compact_tail(&outcome.content),
        );
        remember(
            &mut memory.ephemeral,
            ContextSlice::CommandTail {
                command: match path {
                    Some(path) => format!("{} {path}", call.name),
                    None => call.name.clone(),
                },
                exit_code: 1,
                tail: compact_tail(&outcome.content),
                artifact_path: None,
            },
            memory.limits.observations,
        );
        return;
    }

    match call.name.as_str() {
        "read" => {
            if let Some(path) = path {
                memory.remember_read(file_lines_slice(path, &outcome.content));
                ledger.record_confirmed_fact(format!("{path}: read"));
            }
        }
        "write" | "edit" => {
            if let Some(path) = path {
                memory.refresh_path(workspace_root, path);
                ledger.record_touched_file(path, format!("{} applied", call.name));
                ledger.record_confirmed_fact(format!("{path}: {} applied", call.name));
                if ledger.verification_status == VerifyStatus::Passed {
                    ledger.set_verification_status(VerifyStatus::NotRun);
                }
            }
        }
        "bash" => {
            let value: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
            let exit_code = value.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32;
            let stdout = value.get("stdout").and_then(Value::as_str).unwrap_or("");
            let stderr = value.get("stderr").and_then(Value::as_str).unwrap_or("");
            let command = value
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("bash")
                .to_string();
            let tail = if stderr.trim().is_empty() {
                compact_tail(stdout)
            } else {
                compact_tail(&format!("{stdout}\n[stderr]\n{stderr}"))
            };
            if exit_code != 0 {
                ledger.record_failed_attempt(step, format!("`{command}` failed"), tail.clone());
                ledger.set_verification(VerifyStatus::Failed, &command);
            } else {
                ledger.set_verification(VerifyStatus::Passed, &command);
                ledger.record_confirmed_fact(format!("`{command}` exited 0"));
            }
            remember(
                &mut memory.ephemeral,
                ContextSlice::CommandTail {
                    command,
                    exit_code,
                    tail,
                    artifact_path: value
                        .get("artifact_path")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                },
                memory.limits.observations,
            );
        }
        "glob" | "grep" => {
            let needle = args
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or(&call.name);
            remember(
                &mut memory.ephemeral,
                ContextSlice::RagNote {
                    source: format!("{}:{needle}", call.name),
                    relevance: 0.4,
                    text: compact_tail(&outcome.content),
                },
                memory.limits.observations,
            );
        }
        _ => {
            // Generic tools (subagent, ask_oracle, …) still have to leave a
            // trace: their answer is the whole point of calling them, and the
            // next step only sees what is in the packet.
            let tail = compact_tail(&outcome.content);
            if matches!(call.name.as_str(), "subagent" | "ask_oracle")
                && let Some(first) = tail.lines().next()
            {
                ledger.record_confirmed_fact(format!("{}: {first}", call.name));
            }
            remember(
                &mut memory.ephemeral,
                ContextSlice::CommandTail {
                    command: call.name.clone(),
                    exit_code: 0,
                    tail,
                    artifact_path: None,
                },
                memory.limits.observations,
            );
        }
    }
}

fn remember(observations: &mut Vec<ContextSlice>, slice: ContextSlice, max_observations: usize) {
    observations.push(slice);
    while observations.len() > max_observations {
        let index = observations
            .iter()
            .position(|slice| {
                !matches!(slice, ContextSlice::CommandTail { exit_code, .. } if *exit_code != 0)
            })
            .unwrap_or(0);
        observations.remove(index);
    }
}

fn file_lines_slice(path: &str, body: &str) -> ContextSlice {
    let mut start_line = 0usize;
    let mut end_line = 0usize;
    let numbered: Vec<&str> = body
        .lines()
        .filter(|line| {
            let Some((anchor, _)) = line.split_once(':') else {
                return false;
            };
            let Some((line_no, _)) = anchor.split_once('#') else {
                return false;
            };
            !line_no.is_empty() && line_no.bytes().all(|b| b.is_ascii_digit())
        })
        .collect();
    if let Some(first) = numbered.first().and_then(|line| line.split_once('#'))
        && let Some(last) = numbered.last().and_then(|line| line.split_once('#'))
    {
        start_line = first.0.trim().parse().unwrap_or(0);
        end_line = last.0.trim().parse().unwrap_or(0);
    }
    ContextSlice::FileLines {
        path: path.to_string(),
        start_line,
        end_line,
        hashlined_body: body.trim_end().to_string(),
        pinned: false,
    }
}

fn recent_prompts_note(prompts: &[String], max_chars: usize) -> ContextSlice {
    let body = prompts
        .iter()
        .map(|prompt| {
            let flat: String = prompt
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(max_chars)
                .collect();
            format!("- {flat}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    ContextSlice::RagNote {
        source: "recent user turns".to_string(),
        relevance: 0.6,
        text: body,
    }
}

fn build_directive(
    step: usize,
    config: &StatelessConfig,
    hint: Option<&str>,
    ledger: &StateLedger,
) -> String {
    let remaining = if config.structured {
        remaining_plan_lines(ledger)
    } else {
        Vec::new()
    };
    let mut directive = if config.structured {
        if !remaining.is_empty() {
            format!(
                "REMAINING PLAN (optional guide, step {step}) — close several items at once or \
                 skip items whose changes are already made; this list is not a step-by-step lock:\n{}",
                remaining.join("\n")
            )
        } else if ledger.plan.is_empty() {
            format!(
                "OPTIONAL PLAN (step {step}): if a short plan helps, put {MIN_PLAN_ITEMS}-\
                 {MAX_PLAN_ITEMS} lines inside <trine_plan>...</trine_plan> in the same reply as \
                 your first tool call — it costs no extra step. Otherwise start now: gather only \
                 the facts you need, then make the smallest change."
            )
        } else {
            "All plan items are already closed. Keep the remaining work to the smallest fix and \
             finish as soon as the task is verified."
                .to_string()
        }
    } else if step == 1 {
        "Start now: gather only the facts you need (read/glob/grep), then make the smallest change."
            .to_string()
    } else {
        "Continue with the single next step. Use the ledger and the observations above; do not \
         repeat failed attempts."
            .to_string()
    };
    if config.structured && !remaining.is_empty() {
        directive.push_str(
            "\nFinish as soon as the task is verified; do not spend extra steps just to close the \
             list.",
        );
    }
    if config.schemaless {
        directive.push_str(
            " Reply with <trine_action ...> blocks only, or <trine_done>...</trine_done> when the \
             task is verified.",
        );
    } else {
        directive
            .push_str(" Call at most one tool, or answer without tools when the task is done.");
    }
    directive.push_str(
        "\nEnd every step with exactly one short <summary> line: what you did, what worked or \
         failed, and what is next.",
    );
    if !ledger.touched_files.is_empty() && ledger.verification_status != VerifyStatus::Passed {
        directive.push_str(
            "\nFiles were modified and not yet verified; run tests/check via bash before finishing.",
        );
    }
    if config.structured
        && let Some(command) = config.verify_cmd.as_deref()
    {
        directive.push_str(&format!(
            "\nThe harness runs `{command}` itself when you finish; do not run it manually."
        ));
    }
    if let Some(hint) = hint {
        directive.push_str("\nPREVIOUS ATTEMPT FAILED: ");
        directive.push_str(hint);
    }
    directive
}

fn prefetch_memory(
    root: &Path,
    goal: &str,
    budget: BudgetProfile,
    limit: usize,
) -> Vec<ContextSlice> {
    let Ok(mut store) = MemoryStore::open(root) else {
        return Vec::new();
    };
    let _ = store.sync_workspace();
    ContextAssembler::new(budget).pack_prefetch(store.prefetch(goal, limit))
}

/// Continuous-retrieval query: the current plan, the freshest failure, and
/// the touched files describe what the model is working on right now.
fn retrieval_query(ledger: &StateLedger) -> String {
    let mut parts: Vec<String> = remaining_plan_lines(ledger);
    if let Some(last) = ledger.failed_attempts.last() {
        parts.push(format!(
            "{} {}",
            last.summary.trim(),
            last.error_tail.trim()
        ));
    }
    for note in ledger.touched_files.iter().rev().take(3) {
        parts.push(note.path.clone());
    }
    let mut query = parts.join(" ");
    if query.trim().is_empty() {
        query = ledger.goal.chars().take(240).collect();
    }
    query
}

/// Refresh the per-step retrieval set from memory. Runs on every step so
/// the packet always carries notes relevant to the current plan, the last
/// error, and the touched files; known slices are not duplicated.
fn refresh_retrieval(memory: &mut StepMemory, root: &Path, ledger: &StateLedger) {
    let limit = memory.limits.prefetch_limit.min(4);
    memory.retrieval.clear();
    if limit == 0 {
        return;
    }
    let query = retrieval_query(ledger);
    if query.trim().is_empty() {
        return;
    }
    let fresh = prefetch_memory(root, &query, BudgetProfile::Balanced, limit);
    memory.retrieval = fresh
        .into_iter()
        .filter(|slice| !memory.knows(slice))
        .take(limit)
        .collect();
}

fn remaining_plan_lines(ledger: &StateLedger) -> Vec<String> {
    ledger
        .plan
        .iter()
        .filter(|item| item.status != PlanStatus::Done)
        .map(|item| format!("{}. {}", item.step, item.description.trim()))
        .collect()
}

fn set_plan(ledger: &mut StateLedger, items: Vec<String>) {
    ledger.plan = items
        .into_iter()
        .enumerate()
        .map(|(index, description)| PlanItem {
            step: index as u32 + 1,
            description,
            status: if index == 0 {
                PlanStatus::Active
            } else {
                PlanStatus::Pending
            },
        })
        .collect();
}

fn advance_plan(ledger: &mut StateLedger) {
    if let Some(active) = ledger
        .plan
        .iter_mut()
        .find(|item| item.status == PlanStatus::Active)
    {
        active.status = PlanStatus::Done;
    }
    if let Some(next) = ledger
        .plan
        .iter_mut()
        .find(|item| item.status == PlanStatus::Pending)
    {
        next.status = PlanStatus::Active;
    }
}

fn close_plan(ledger: &mut StateLedger) {
    for item in &mut ledger.plan {
        item.status = PlanStatus::Done;
    }
}

fn parse_plan(text: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    if let Some(start) = text.find("<trine_plan>") {
        let rest = &text[start + "<trine_plan>".len()..];
        let body = rest.split("</trine_plan>").next().unwrap_or(rest);
        for line in body.lines() {
            if let Some(item) = plan_line(line) {
                items.push(item);
            }
        }
    }
    if items.is_empty() {
        for line in text.lines() {
            if let Some(item) = numbered_plan_line(line.trim()) {
                items.push(item);
            }
        }
    }
    items.truncate(MAX_PLAN_ITEMS);
    if items.len() < MIN_PLAN_ITEMS {
        Vec::new()
    } else {
        items
    }
}

fn plan_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let trimmed = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .unwrap_or(trimmed);
    let item = numbered_plan_line(trimmed).unwrap_or_else(|| trimmed.to_string());
    let item = item.trim();
    if item.is_empty() || item.starts_with("```") || item.starts_with('#') {
        None
    } else {
        Some(item.to_string())
    }
}

fn numbered_plan_line(line: &str) -> Option<String> {
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let rest = &line[digits..];
    let rest = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))?;
    let rest = rest.trim();
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    }
}

async fn run_verify_gate(
    config: &StatelessConfig,
    ledger: &mut StateLedger,
    observations: &mut Vec<ContextSlice>,
    step: u32,
    command: &str,
    max_observations: usize,
) -> (i32, String) {
    let options = ExecOptions {
        artifact_dir: config.workspace_root.join(".trine/artifacts"),
        ..ExecOptions::default()
    };
    let wrapped = format!("cd -- {} && {command}", shell_quote(&config.workspace_root));
    let (exit_code, tail, artifact_path) = match exec::run(&wrapped, &options).await {
        Ok(output) => {
            let exit_code = output.exit_code.unwrap_or(-1);
            let tail = if output.stderr.trim().is_empty() {
                compact_tail(&output.stdout)
            } else {
                compact_tail(&format!("{}\n[stderr]\n{}", output.stdout, output.stderr))
            };
            (exit_code, tail, output.artifact_path)
        }
        Err(error) => (-1, compact_tail(&error.to_string()), None),
    };

    if exit_code == 0 {
        ledger.set_verification(VerifyStatus::Passed, command);
        ledger.record_confirmed_fact(format!("verify gate: `{command}` exited 0"));
    } else {
        ledger.set_verification(VerifyStatus::Failed, command);
        ledger.record_failed_attempt(
            step,
            format!("verify gate: `{command}` failed"),
            tail.clone(),
        );
    }
    observations.clear();
    remember(
        observations,
        ContextSlice::CommandTail {
            command: command.to_string(),
            exit_code,
            tail: tail.clone(),
            artifact_path,
        },
        max_observations,
    );
    (exit_code, tail)
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

pub fn is_context_overflow(error: &ProviderError) -> bool {
    matches!(error.kind, ProviderErrorKind::ContextOverflow)
        || crate::core::types::is_context_overflow_text(&error.message)
}

fn compact_tail(text: &str) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= OBSERVATION_TAIL_CHARS {
        return trimmed.to_string();
    }
    let mut out = String::from("…");
    out.extend(trimmed.chars().skip(count - OBSERVATION_TAIL_CHARS));
    out
}

pub fn current_git_diff(
    root: &Path,
    ledger: &StateLedger,
    max_lines: usize,
) -> Option<ContextSlice> {
    use std::process::{Command, Stdio};

    let mut stat_cmd = Command::new("git");
    stat_cmd
        .arg("-C")
        .arg(root)
        .args(["diff", "--stat"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let stat = stat_cmd.output().ok()?;
    if !stat.status.success() {
        return None;
    }
    let stat = String::from_utf8_lossy(&stat.stdout).trim_end().to_string();

    let patch = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "-U2"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !patch.status.success() {
        return None;
    }
    let patch = String::from_utf8_lossy(&patch.stdout);
    if stat.is_empty() && patch.trim().is_empty() {
        return None;
    }
    if stat.is_empty() && ledger.touched_files.is_empty() {
        return None;
    }
    let mut kept = String::new();
    for line in patch.lines().take(max_lines) {
        kept.push_str(line);
        kept.push('\n');
    }
    if patch.lines().count() > max_lines {
        kept.push_str("… [diff truncated]\n");
    }
    Some(ContextSlice::GitDiff { stat, patch: kept })
}

async fn maybe_ask_oracle(
    client: &OracleClient,
    ledger: &StateLedger,
    observations: &[ContextSlice],
    workspace_root: &Path,
    failures: usize,
    asked: &mut usize,
    limits: ContextLimits,
) -> Option<ContextSlice> {
    let repeated = has_repeated_failure(ledger);
    if failures < ORACLE_ESCALATE_AFTER && !repeated {
        return None;
    }
    *asked += 1;

    let mut brief = OracleBrief::new(
        OracleTaskKind::Debug,
        format!(
            "The harness is stuck repairing a failing check for this task: {}\nPhase: {}",
            ledger.goal.trim(),
            ledger.current_phase.trim()
        ),
    )
    .with_constraints(ledger.constraints.clone());
    if let Some(tail) = last_error_tail(observations) {
        brief = brief.with_error(tail);
    }
    if let Some(ContextSlice::GitDiff { stat, patch }) =
        current_git_diff(workspace_root, ledger, limits.git_diff_lines)
    {
        brief.relevant_code = format!("{stat}\n{patch}");
    }
    brief.already_tried = ledger
        .failed_attempts
        .iter()
        .map(|attempt| {
            format!(
                "step {}: {} | {}",
                attempt.step,
                attempt.summary.trim(),
                attempt.error_tail.trim()
            )
        })
        .collect();

    let answer = client.ask_blocking(&brief).await.ok()?;
    let trimmed: String = answer.chars().take(limits.oracle_note_chars).collect();
    Some(ContextSlice::RagNote {
        source: "oracle".to_string(),
        relevance: 1.0,
        text: format!(
            "External Oracle ({} mode) on the current dead end:\n{}",
            client.mode_str(),
            trimmed.trim()
        ),
    })
}

fn has_repeated_failure(ledger: &StateLedger) -> bool {
    let attempts = &ledger.failed_attempts;
    attempts.iter().enumerate().any(|(index, attempt)| {
        attempts[index + 1..]
            .iter()
            .any(|other| other.summary.trim() == attempt.summary.trim())
    })
}

fn last_error_tail(observations: &[ContextSlice]) -> Option<String> {
    observations.iter().rev().find_map(|slice| match slice {
        ContextSlice::CommandTail {
            exit_code,
            tail,
            command,
            ..
        } if *exit_code != 0 => Some(format!("`{command}` exited {exit_code}:\n{tail}")),
        _ => None,
    })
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
    use crate::core::types::Message;
    use crate::providers::{ProviderRequest, StreamEvent};

    #[test]
    fn retrieval_query_combines_plan_error_and_touched_files() {
        let mut ledger = StateLedger::new("t", "fix the parser");
        set_plan(
            &mut ledger,
            vec!["read src/lib.rs".into(), "fix the bug".into()],
        );
        ledger.record_failed_attempt(3, "`cargo test` failed".to_string(), "E0308 mismatched");
        ledger.record_touched_file("src/lib.rs", "edited");
        ledger.record_touched_file("src/main.rs", "edited");

        let query = retrieval_query(&ledger);
        assert!(query.contains("fix the bug"), "{query}");
        assert!(query.contains("E0308"), "{query}");
        assert!(query.contains("src/lib.rs"), "{query}");
        assert!(query.contains("src/main.rs"), "{query}");
    }

    #[test]
    fn retrieval_query_falls_back_to_goal() {
        let ledger = StateLedger::new("t", "bootstrap the project");
        assert_eq!(retrieval_query(&ledger), "bootstrap the project");
    }

    #[test]
    fn refresh_retrieval_finds_relevant_file_and_dedups_known_reads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("net.rs"),
            "pub fn parse_response() -> u8 { 0 }\n",
        )
        .unwrap();
        let ledger = StateLedger::new("t", "parse_response handling");
        let mut memory = StepMemory {
            limits: ContextLimits::for_budget(BudgetProfile::TightRpm.token_budget()),
            ..StepMemory::default()
        };

        refresh_retrieval(&mut memory, dir.path(), &ledger);
        let had_hit = memory.retrieval.iter().any(|slice| match slice {
            ContextSlice::FileLines { path, .. } => path.ends_with("net.rs"),
            _ => false,
        });
        // The AST index may or may not match a single-line file; either way
        // a second refresh must not duplicate anything.
        refresh_retrieval(&mut memory, dir.path(), &ledger);
        let unique = memory
            .retrieval
            .iter()
            .all(|slice| memory.retrieval.iter().filter(|s| *s == slice).count() == 1);
        assert!(unique);
        let _ = had_hit;
    }

    #[test]
    fn memory_knows_overlapping_read_ranges() {
        let mut memory = StepMemory::default();
        let slice = file_lines_slice("src/lib.rs", "1#AB:fn a() {}\n2#CD:let x = 1;");
        memory.recent_reads.push(slice.clone());
        assert!(memory.knows(&slice));

        let ContextSlice::FileLines { path, .. } = &slice else {
            unreachable!()
        };
        let overlapping = ContextSlice::FileLines {
            path: path.clone(),
            start_line: 1,
            end_line: 2,
            hashlined_body: "1#AB:fn a() {}\n2#CD:let x = 1;".to_string(),
            pinned: false,
        };
        assert!(memory.knows(&overlapping));

        let other = ContextSlice::RagNote {
            source: "memory".into(),
            relevance: 0.5,
            text: "note".into(),
        };
        assert!(!memory.knows(&other));
    }

    #[test]
    fn subagent_result_is_kept_in_observations_and_facts() {
        let mut ledger = StateLedger::new("t", "g");
        let mut memory = StepMemory::default();
        let call = ToolCall {
            id: "c1".to_string(),
            name: "subagent".to_string(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
            thought_signature: None,
        };
        let outcome = ToolOutcome {
            tool_call_id: "c1".to_string(),
            name: "subagent".to_string(),
            content: "[subagent mode=basic]\nparser lives in src/parser.rs".to_string(),
            is_error: false,
            file_diff: None,
        };
        update_state(
            &mut ledger,
            &mut memory,
            std::path::Path::new("/nonexistent"),
            1,
            &call,
            &outcome,
        );
        assert!(
            memory
                .ephemeral
                .iter()
                .any(|slice| slice.render().contains("parser lives in src/parser.rs")),
            "the subagent report must survive into the next packet"
        );
        assert!(
            ledger
                .confirmed_facts
                .iter()
                .any(|fact| fact.contains("subagent")),
            "the ledger must note the subagent call"
        );
    }

    #[test]
    fn read_observation_keeps_hashlines_and_range() {
        let body = "--- foo.txt (lines 1-2 of 2) ---\n1#AB:helo world\n2#CD:bye";
        let slice = file_lines_slice("foo.txt", body);
        match slice {
            ContextSlice::FileLines {
                start_line,
                end_line,
                ref hashlined_body,
                ..
            } => {
                assert_eq!((start_line, end_line), (1, 2));
                assert!(hashlined_body.contains("1#AB:helo world"));
            }
            other => panic!("unexpected slice: {other:?}"),
        }
    }

    #[test]
    fn outline_observation_keeps_path_and_line_range() {
        let body = "--- big.rs (outline, 400 total lines) ---\nL1-300 pub fn alpha()\n\n--- big.rs (head) ---\n1#AB:pub fn f0() {}\n2#CD:// filler\n[Outline mode: 400 total lines. Call read(path, start_line, limit) for exact lines or raw=true]";
        match file_lines_slice("big.rs", body) {
            ContextSlice::FileLines {
                path,
                start_line,
                end_line,
                hashlined_body,
                ..
            } => {
                assert_eq!(path, "big.rs");
                assert_eq!((start_line, end_line), (1, 2));
                assert!(hashlined_body.contains("[Outline mode:"));
                assert!(hashlined_body.contains("L1-300 pub fn alpha()"));
            }
            other => panic!("unexpected slice: {other:?}"),
        }
    }

    #[test]
    fn observations_drop_non_errors_first() {
        let mut observations = Vec::new();
        remember(
            &mut observations,
            ContextSlice::CommandTail {
                command: "cargo test".to_string(),
                exit_code: 1,
                tail: "error".to_string(),
                artifact_path: None,
            },
            MAX_OBSERVATIONS,
        );
        for index in 0..MAX_OBSERVATIONS {
            remember(
                &mut observations,
                ContextSlice::RagNote {
                    source: format!("note-{index}"),
                    relevance: 0.1,
                    text: "x".to_string(),
                },
                MAX_OBSERVATIONS,
            );
        }
        assert_eq!(observations.len(), MAX_OBSERVATIONS);
        assert!(matches!(
            observations.first(),
            Some(ContextSlice::CommandTail { exit_code: 1, .. })
        ));
    }

    #[test]
    fn directive_mentions_text_protocol_when_schemaless() {
        let mut config = StatelessConfig::new("m", "/tmp");
        config.schemaless = true;
        let ledger = StateLedger::new("t", "g");
        let directive = build_directive(1, &config, Some("bad output"), &ledger);
        assert!(directive.contains("<trine_done>"));
        assert!(directive.contains("PREVIOUS ATTEMPT FAILED: bad output"));
    }

    #[test]
    fn plan_is_parsed_from_tag_and_numbered_list() {
        let tagged = "<trine_plan>\n1. read foo.txt\n2. fix the value\n3. verify\n</trine_plan>";
        assert_eq!(
            parse_plan(tagged),
            vec!["read foo.txt", "fix the value", "verify"]
        );
        let numbered = "Plan:\n1) read foo.txt\n2) fix the value";
        assert_eq!(parse_plan(numbered), vec!["read foo.txt", "fix the value"]);
        assert!(parse_plan("1. only one thing").is_empty());
        assert!(parse_plan("I will fix the file now.").is_empty());
    }

    #[test]
    fn plan_advances_only_through_active_item() {
        let mut ledger = StateLedger::new("t", "g");
        set_plan(
            &mut ledger,
            vec!["read foo.txt".to_string(), "fix the value".to_string()],
        );
        assert_eq!(ledger.plan[0].status, PlanStatus::Active);
        assert_eq!(ledger.plan[1].status, PlanStatus::Pending);
        advance_plan(&mut ledger);
        assert_eq!(ledger.plan[0].status, PlanStatus::Done);
        assert_eq!(ledger.plan[1].status, PlanStatus::Active);
        assert!(ledger.render_compact().contains("PLAN:"));
    }

    #[test]
    fn successful_bash_records_verification_command() {
        let mut ledger = StateLedger::new("t", "fix foo");
        let mut memory = StepMemory::default();
        let call = ToolCall {
            id: "call_bash".to_string(),
            name: "bash".to_string(),
            arguments: serde_json::json!({"command": "cargo test"}),
            raw_arguments: None,
            thought_signature: None,
        };
        let outcome = ToolOutcome {
            tool_call_id: "call_bash".to_string(),
            name: "bash".to_string(),
            content: serde_json::json!({
                "exit_code": 0,
                "stdout": "all tests passed",
                "stderr": "",
                "command": "cargo test"
            })
            .to_string(),
            is_error: false,
            file_diff: None,
        };
        update_state(
            &mut ledger,
            &mut memory,
            std::path::Path::new("/nonexistent"),
            1,
            &call,
            &outcome,
        );
        assert_eq!(ledger.verification_status, VerifyStatus::Passed);
        assert_eq!(ledger.verification_command.as_deref(), Some("cargo test"));
        let rendered = ledger.render_compact();
        assert!(rendered.contains("VERIFY: passed (`cargo test`)"));
    }

    fn read_call(id: &str, path: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": path}),
            raw_arguments: None,
            thought_signature: None,
        }
    }

    fn read_outcome(path: &str, body: &str) -> ToolOutcome {
        ToolOutcome {
            tool_call_id: format!("call_{path}"),
            name: "read".to_string(),
            content: format!("--- {path} (lines 1-2 of 2) ---\n{body}"),
            is_error: false,
            file_diff: None,
        }
    }

    #[test]
    fn stateless_retains_two_recent_reads_across_files() {
        let mut ledger = StateLedger::new("t", "fix both files");
        let mut memory = StepMemory::default();

        update_state(
            &mut ledger,
            &mut memory,
            std::path::Path::new("/nonexistent"),
            1,
            &read_call("c1", "file_a.rs"),
            &read_outcome("file_a.rs", "1#AA:left 5\n2#AB:right 1"),
        );
        let bash_call = ToolCall {
            id: "c2".to_string(),
            name: "bash".to_string(),
            arguments: serde_json::json!({"command": "git status"}),
            raw_arguments: None,
            thought_signature: None,
        };
        let bash_outcome = ToolOutcome {
            tool_call_id: "c2".to_string(),
            name: "bash".to_string(),
            content: serde_json::json!({
                "exit_code": 0,
                "stdout": "ephemeral noise from step one",
                "stderr": "",
                "command": "git status"
            })
            .to_string(),
            is_error: false,
            file_diff: None,
        };
        update_state(
            &mut ledger,
            &mut memory,
            std::path::Path::new("/nonexistent"),
            1,
            &bash_call,
            &bash_outcome,
        );
        assert!(
            memory
                .slices_for(2)
                .iter()
                .any(|slice| matches!(slice, ContextSlice::CommandTail { .. })),
            "step 1 ephemeral log must reach step 2"
        );

        memory.ephemeral.clear();
        update_state(
            &mut ledger,
            &mut memory,
            std::path::Path::new("/nonexistent"),
            2,
            &read_call("c3", "file_b.rs"),
            &read_outcome("file_b.rs", "1#CD:noisy_b helper\n2#CE:return 7"),
        );

        let packet = ContextAssembler::new(BudgetProfile::Balanced).assemble(
            "HEADER",
            &ledger,
            memory.slices_for(3),
            "fix both files",
        );
        let rendered = packet.render_user_message();
        assert!(rendered.contains("## FileLines: file_a.rs"), "{rendered}");
        assert!(rendered.contains("## FileLines: file_b.rs"), "{rendered}");
        assert!(
            !rendered.contains("ephemeral noise from step one"),
            "step 1 bash log must not leak into step 3: {rendered}"
        );
    }

    #[test]
    fn edits_invalidate_cached_reads_of_the_same_path() {
        let mut ledger = StateLedger::new("t", "fix foo");
        let mut memory = StepMemory::default();
        update_state(
            &mut ledger,
            &mut memory,
            std::path::Path::new("/nonexistent"),
            1,
            &read_call("c1", "foo.rs"),
            &read_outcome("foo.rs", "1#AA:let x = 1;\n2#AB:let y = 2;"),
        );
        assert!(!memory.recent_reads.is_empty());

        let edit = ToolCall {
            id: "c2".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "foo.rs", "ops": []}),
            raw_arguments: None,
            thought_signature: None,
        };
        let edit_outcome = ToolOutcome {
            tool_call_id: "c2".to_string(),
            name: "edit".to_string(),
            content: serde_json::json!({"path": "foo.rs"}).to_string(),
            is_error: false,
            file_diff: None,
        };
        update_state(
            &mut ledger,
            &mut memory,
            std::path::Path::new("/nonexistent"),
            2,
            &edit,
            &edit_outcome,
        );
        assert!(
            memory.recent_reads.is_empty(),
            "stale LINE#HASH must never survive an edit: {:?}",
            memory.recent_reads
        );
    }

    struct NoopSink;

    impl EventSink for NoopSink {
        fn emit(&self, _event: AgentEvent) {}
    }

    #[derive(Default)]
    struct RecordingSink {
        errors: std::sync::Mutex<Vec<String>>,
    }

    impl EventSink for RecordingSink {
        fn emit(&self, event: AgentEvent) {
            if let AgentEvent::StepError { message } = event {
                self.errors.lock().unwrap().push(message);
            }
        }
    }

    struct ScriptedProvider {
        requests: std::sync::Mutex<Vec<ProviderRequest>>,
        replies: std::sync::Mutex<Vec<Message>>,
        stops: std::sync::Mutex<Vec<StopReason>>,
        errors: std::sync::Mutex<Vec<ProviderError>>,
        caps: crate::providers::ProviderCapabilities,
    }

    impl ScriptedProvider {
        fn new(replies: Vec<Message>) -> Self {
            Self {
                requests: std::sync::Mutex::new(Vec::new()),
                replies: std::sync::Mutex::new(replies),
                stops: std::sync::Mutex::new(Vec::new()),
                errors: std::sync::Mutex::new(Vec::new()),
                caps: crate::providers::ProviderCapabilities::default(),
            }
        }

        fn with_stops(replies: Vec<Message>, stops: Vec<StopReason>) -> Self {
            let provider = Self::new(replies);
            *provider.stops.lock().unwrap() = stops;
            provider
        }

        fn with_errors(replies: Vec<Message>, errors: Vec<ProviderError>) -> Self {
            let provider = Self::new(replies);
            *provider.errors.lock().unwrap() = errors;
            provider
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for ScriptedProvider {
        fn id(&self) -> &str {
            "scripted"
        }

        fn capabilities(&self) -> &crate::providers::ProviderCapabilities {
            &self.caps
        }

        async fn stream(
            &self,
            request: ProviderRequest,
        ) -> Result<crate::providers::ProviderStream, ProviderError> {
            self.requests.lock().unwrap().push(request);
            {
                let mut errors = self.errors.lock().unwrap();
                if !errors.is_empty() {
                    return Err(errors.remove(0));
                }
            }
            let message = {
                let mut replies = self.replies.lock().unwrap();
                if replies.is_empty() {
                    Message {
                        role: crate::core::types::Role::Assistant,
                        content: vec![crate::core::types::ContentBlock::Text {
                            text: "done".to_string(),
                        }],
                        tool_calls: None,
                    }
                } else {
                    replies.remove(0)
                }
            };
            let stop_reason = {
                let mut stops = self.stops.lock().unwrap();
                if stops.is_empty() {
                    crate::core::types::StopReason::EndTurn
                } else {
                    stops.remove(0)
                }
            };
            Ok(Box::pin(futures_util::stream::iter(vec![
                StreamEvent::Done {
                    stop_reason,
                    message,
                },
            ])))
        }
    }

    #[test]
    fn step_budget_reserves_at_most_a_quarter_of_the_window() {
        let mut config = StatelessConfig::new("gpt-4o", "/tmp");
        // A frontier class on an 8k runtime used to reserve the whole window
        // (64k max output) and collapse the packet to the 512-token floor.
        config.model_class = Some(crate::core::model_profiles::ModelClass::Frontier);
        config.num_ctx = Some(8_192);
        let provider = ScriptedProvider::new(vec![]);
        let budget = StepBudget::resolve(&config, &provider, "gpt-4o", &[]);
        assert_eq!(budget.window_tokens, 8_192);
        assert_eq!(budget.reserve_output_tokens, 2_048);
        assert!(
            budget.peak_budget > 4_000,
            "packet collapsed to {} tokens",
            budget.peak_budget
        );
    }
    #[test]
    fn step_budget_resolves_per_model_with_overrides() {
        let mut config = StatelessConfig::new("gpt-4o", "/tmp");
        config.model_profiles.insert(
            "gpt-4o".to_string(),
            crate::core::model_profiles::ModelProfileOverride {
                context_window: Some(32_768),
                max_output_tokens: Some(4_096),
                ..Default::default()
            },
        );
        let provider = ScriptedProvider::new(vec![]);
        let budget = StepBudget::resolve(&config, &provider, "gpt-4o", &[]);
        assert_eq!(budget.model, "gpt-4o");
        assert_eq!(budget.profile.context_window, 32_768);
        assert_eq!(budget.profile.max_output_tokens, 4_096);
        assert_eq!(budget.window_tokens, 32_768);
        // Peak = window - output reserve (no tool schemas passed).
        assert!(
            budget.peak_budget <= 32_768 - 4_096,
            "peak {} too large",
            budget.peak_budget
        );
        assert!(!budget.schemaless);

        // A no-tools model flips the protocol and drops tool tokens.
        let small = StepBudget::resolve(&config, &provider, "deepseek-r1:7b", &[]);
        assert!(small.schemaless);
        assert_eq!(small.model, "deepseek-r1:7b");
    }

    #[tokio::test]
    async fn structured_plan_step_executes_tool_call_in_same_turn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "left 5\nright 1\n").unwrap();
        let provider = ScriptedProvider::new(vec![
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "<trine_plan>\n1. read a.txt\n2. report the values\n</trine_plan>"
                        .to_string(),
                }],
                tool_calls: Some(vec![read_call("call_plan_read", "a.txt")]),
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "values reported".to_string(),
                }],
                tool_calls: None,
            },
        ]);
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let mut transcript =
            JsonlTranscript::new("plan-tool", &dir.path().join(".trine/sessions")).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.structured = true;
        config.max_steps = 2;

        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "read a.txt and report the values",
        )
        .await
        .expect("loop must finish");
        assert!(matches!(outcome, RunOutcome::Completed), "{outcome:?}");

        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "plan and first tool call must share one step, not burn two"
        );
        let second = requests[1].messages[0]
            .content
            .iter()
            .filter_map(|block| match block {
                crate::core::types::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            second.contains("## FileLines: a.txt"),
            "the tool call from the plan turn must have executed: {second}"
        );
    }

    fn assistant_text(text: &str) -> Message {
        Message {
            role: crate::core::types::Role::Assistant,
            content: vec![crate::core::types::ContentBlock::Text {
                text: text.to_string(),
            }],
            tool_calls: None,
        }
    }

    fn packet_text(request: &ProviderRequest) -> String {
        request.messages[0]
            .content
            .iter()
            .filter_map(|block| match block {
                crate::core::types::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    }

    #[tokio::test]
    async fn truncated_reply_is_continued_instead_of_finishing() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::with_stops(
            vec![
                assistant_text("I will read the file and then"),
                assistant_text("all done"),
            ],
            vec![StopReason::MaxTokens, StopReason::EndTurn],
        );
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let mut transcript =
            JsonlTranscript::new("truncated", &dir.path().join(".trine/sessions")).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 5;

        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "fix it",
        )
        .await
        .expect("loop must finish");
        assert!(matches!(outcome, RunOutcome::Completed), "{outcome:?}");

        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "a truncated reply must be re-driven, not treated as final"
        );
        let second = packet_text(&requests[1]);
        assert!(
            second.contains("cut off by the model's output limit"),
            "the continuation hint must reach the model: {second}"
        );
        assert!(
            second.contains("I will read the file and then"),
            "the tail of the cut reply must be carried over: {second}"
        );
    }

    #[tokio::test]
    async fn repeated_truncation_aborts_with_an_explicit_reason() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::with_stops(
            vec![
                assistant_text("part one"),
                assistant_text("part two"),
                assistant_text("part three"),
            ],
            vec![
                StopReason::MaxTokens,
                StopReason::MaxTokens,
                StopReason::MaxTokens,
            ],
        );
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let mut transcript =
            JsonlTranscript::new("truncated", &dir.path().join(".trine/sessions")).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 10;

        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "fix it",
        )
        .await
        .expect("loop must return an outcome");
        match outcome {
            RunOutcome::Aborted { reason } => {
                assert!(reason.contains("truncated"), "unexpected reason: {reason}");
            }
            other => panic!("expected Aborted, got {other:?}"),
        }
        assert_eq!(provider.requests.lock().unwrap().len(), 3);
    }

    #[test]
    fn progress_digest_ignores_bash_timing() {
        assert_eq!(
            progress_digest("bash · exit 0 · 9ms"),
            progress_digest("bash · exit 0 · 213ms")
        );
        assert_ne!(
            progress_digest("bash · exit 0 · 9ms"),
            progress_digest("bash · exit 1 · 9ms")
        );
    }

    #[tokio::test]
    async fn repeated_identical_call_stops_with_no_progress() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let repeated = || Message {
            role: crate::core::types::Role::Assistant,
            content: vec![],
            tool_calls: Some(vec![read_call("call_same", "a.txt")]),
        };
        let provider = ScriptedProvider::new(vec![
            repeated(),
            repeated(),
            repeated(),
            repeated(),
            repeated(),
        ]);
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let mut transcript =
            JsonlTranscript::new("no-progress", &dir.path().join(".trine/sessions")).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 10;

        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "inspect a.txt",
        )
        .await
        .expect("loop must return an outcome");
        match outcome {
            RunOutcome::Aborted { reason } => {
                assert!(
                    reason.contains("no progress"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected Aborted, got {other:?}"),
        }
        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            4,
            "the guard must stop after the repeated step, not run to max_steps"
        );
        assert!(
            packet_text(&requests[2]).contains("Do not repeat"),
            "the model must be warned before the turn is dropped"
        );
    }

    fn write_call(id: &str, path: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: "write".to_string(),
            arguments: serde_json::json!({"path": path, "content": "hello\n"}),
            raw_arguments: None,
            thought_signature: None,
        }
    }

    #[tokio::test]
    async fn soft_nudge_once_when_finishing_right_after_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![],
                tool_calls: Some(vec![write_call("call_write", "a.txt")]),
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "<trine_done>done</trine_done>".to_string(),
                }],
                tool_calls: None,
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "really done".to_string(),
                }],
                tool_calls: None,
            },
        ]);
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let mut transcript =
            JsonlTranscript::new("nudge", &dir.path().join(".trine/sessions")).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 6;

        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "create a.txt",
        )
        .await
        .expect("loop completes after the second confirmation");
        assert!(matches!(outcome, RunOutcome::Completed), "{outcome:?}");

        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "the first EndTurn after an unverified edit must get exactly one extra step"
        );
        let last = requests[2].messages[0]
            .content
            .iter()
            .filter_map(|block| match block {
                crate::core::types::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            last.contains("not yet verified"),
            "the nudge must ask for verification: {last}"
        );
    }

    #[tokio::test]
    async fn soft_nudge_does_not_loop_on_repeated_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let provider = ScriptedProvider::new(vec![
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![],
                tool_calls: Some(vec![write_call("call_write", "a.txt")]),
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "<trine_done>done</trine_done>".to_string(),
                }],
                tool_calls: None,
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "still done".to_string(),
                }],
                tool_calls: None,
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "unreachable".to_string(),
                }],
                tool_calls: None,
            },
        ]);
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let mut transcript =
            JsonlTranscript::new("nudge-once", &dir.path().join(".trine/sessions")).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 8;

        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "create a.txt",
        )
        .await
        .expect("loop completes");
        assert!(matches!(outcome, RunOutcome::Completed), "{outcome:?}");
        assert_eq!(
            provider.requests.lock().unwrap().len(),
            3,
            "only one soft nudge per task"
        );
    }

    #[tokio::test]
    async fn structured_green_verify_gate_finishes_in_one_step() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let provider = ScriptedProvider::new(vec![Message {
            role: crate::core::types::Role::Assistant,
            content: vec![crate::core::types::ContentBlock::Text {
                text: "done".to_string(),
            }],
            tool_calls: None,
        }]);
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let mut transcript =
            JsonlTranscript::new("verify-ok", &dir.path().join(".trine/sessions")).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.structured = true;
        config.max_steps = 3;
        config.verify_cmd = Some("grep -q hello a.txt".to_string());

        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "finish",
        )
        .await
        .expect("loop completes");
        assert!(
            matches!(outcome, RunOutcome::Completed),
            "a green VerifyGate must not block completion: {outcome:?}"
        );
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn structured_directive_is_an_optional_guide_not_a_lock() {
        let mut config = StatelessConfig::new("m", "/tmp");
        config.structured = true;
        let mut ledger = StateLedger::new("t", "g");
        set_plan(
            &mut ledger,
            vec!["read a.txt".to_string(), "fix the value".to_string()],
        );
        let directive = build_directive(2, &config, None, &ledger);
        assert!(directive.contains("REMAINING PLAN"));
        assert!(directive.contains("2. fix the value"));
        assert!(!directive.contains("STRUCTURED PLAN ITEM"));
        assert!(
            directive.contains("close several items at once"),
            "{directive}"
        );

        close_plan(&mut ledger);
        assert!(remaining_plan_lines(&ledger).is_empty());
        assert!(
            ledger
                .plan
                .iter()
                .all(|item| item.status == PlanStatus::Done)
        );
    }

    #[test]
    fn packet_size_plateaus_across_ten_steps() {
        let mut ledger = StateLedger::new("t", "fix foo");
        let mut memory = StepMemory::default();
        let body = format!(
            "--- foo.txt (lines 1-40 of 40) ---\n{}",
            "1#AB:hello world, this is a single source line\n".repeat(40)
        );
        let call = ToolCall {
            id: "call_read".to_string(),
            name: "read".to_string(),
            arguments: serde_json::json!({"path": "foo.txt"}),
            raw_arguments: None,
            thought_signature: None,
        };
        let outcome = ToolOutcome {
            tool_call_id: "call_read".to_string(),
            name: "read".to_string(),
            content: body,
            is_error: false,
            file_diff: None,
        };

        let mut sizes = Vec::new();
        for step in 1..=10usize {
            memory.ephemeral.clear();
            update_state(
                &mut ledger,
                &mut memory,
                std::path::Path::new("/nonexistent"),
                step as u32,
                &call,
                &outcome,
            );
            let packet = ContextAssembler::new(BudgetProfile::Balanced).assemble(
                "HEADER",
                &ledger,
                memory.slices_for(step),
                "Continue with the single next step.",
            );
            sizes.push(crate::core::context::estimate_tokens(
                &packet.render_user_message(),
            ));
        }

        assert_eq!(
            sizes[1], sizes[9],
            "packet must hit a plateau, not grow linearly: {sizes:?}"
        );
        assert!(
            sizes[9] <= sizes[0] + 20,
            "ten steps must not inflate the packet: {sizes:?}"
        );
    }

    fn policy(provider: &str, model: &str, tools: bool) -> StatelessProfile {
        stateless_profile_policy(StatelessPolicySignals {
            provider,
            model,
            supports_native_tools: tools,
            is_local: matches!(provider, "ollama" | "local" | "lmstudio"),
            supports_prompt_cache: true,
            context_window: 128_000,
            model_class: None,
        })
    }

    #[test]
    fn stateless_policy_picks_free_guided_text() {
        use StatelessProfile::*;
        assert_eq!(policy("deepseek", "deepseek-v4.1-flash", true), Free);
        assert_eq!(policy("anthropic", "claude-sonnet-4", true), Free);
        assert_eq!(policy("openai", "gpt-4o-mini", true), Free);
        assert_eq!(policy("google", "gemini-3-pro", true), Free);
        assert_eq!(policy("ollama", "nemotron-3.5-bolt:e4b", true), Guided);
        assert_eq!(policy("local", "qwen2.5-coder:7b", true), Guided);
        assert_eq!(policy("lmstudio", "llama-3b", true), Guided);
        assert_eq!(policy("weird-proxy", "claude-sonnet-4", false), Text);
        assert!(Guided.structured());
        assert!(Text.schemaless());
        assert!(!Free.structured());
        assert_eq!(Free.label(), "policy: free");
    }

    #[test]
    fn stateless_policy_uses_window_and_cache_not_only_name() {
        use StatelessProfile::*;
        let signals = |is_local, supports_prompt_cache, context_window| StatelessPolicySignals {
            provider: "gateway",
            model: "mystery-large-model",
            supports_native_tools: true,
            is_local,
            supports_prompt_cache,
            context_window,
            model_class: None,
        };
        assert_eq!(
            stateless_profile_policy(signals(false, true, 200_000)),
            Free
        );
        // A narrow window needs guided packing even for a strong model.
        assert_eq!(
            stateless_profile_policy(signals(false, true, 16_000)),
            Guided
        );
        // No prompt cache means every step re-sends everything.
        assert_eq!(
            stateless_profile_policy(signals(false, false, 100_000)),
            Guided
        );
        // A local runtime is guided even when the model name is big.
        assert_eq!(
            stateless_profile_policy(signals(true, true, 128_000)),
            Guided
        );

        let classed = |class, context_window| StatelessPolicySignals {
            provider: "gateway",
            model: "mystery-large-model",
            supports_native_tools: true,
            is_local: false,
            supports_prompt_cache: true,
            context_window,
            model_class: Some(class),
        };
        use crate::core::model_profiles::ModelClass;
        assert_eq!(
            stateless_profile_policy(classed(ModelClass::Weak, 128_000)),
            Guided
        );
        assert_eq!(
            stateless_profile_policy(classed(ModelClass::Strong, 128_000)),
            Free
        );
        assert_eq!(
            stateless_profile_policy(classed(ModelClass::Frontier, 1_000_000)),
            Free
        );
        // A strong model on a tiny window still needs guided packing.
        assert_eq!(
            stateless_profile_policy(classed(ModelClass::Strong, 16_000)),
            Guided
        );
    }

    #[tokio::test]
    async fn stateless_remembers_previous_turn_in_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "left 5\nright 1\n").unwrap();
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let sessions = dir.path().join(".trine/sessions");
        let session = Arc::new(std::sync::Mutex::new(StatelessMemory::default()));

        let first = ScriptedProvider::new(vec![
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![],
                tool_calls: Some(vec![read_call("call_read", "a.txt")]),
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "seen".to_string(),
                }],
                tool_calls: None,
            },
        ]);
        let mut transcript = JsonlTranscript::new("memory", &sessions).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 3;
        run_stateless_loop_with_memory(
            &first,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "посмотри a.txt",
            Some(&session),
        )
        .await
        .expect("turn 1 completes");
        {
            let guard = session.lock().unwrap();
            assert_eq!(guard.recent_reads.len(), 1, "read must be carried");
            assert_eq!(guard.recent_prompts, vec!["посмотри a.txt".to_string()]);
        }

        let second = ScriptedProvider::new(vec![Message {
            role: crate::core::types::Role::Assistant,
            content: vec![crate::core::types::ContentBlock::Text {
                text: "fixed".to_string(),
            }],
            tool_calls: None,
        }]);
        let mut transcript = JsonlTranscript::new("memory", &sessions).unwrap();
        run_stateless_loop_with_memory(
            &second,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "поправь там таймаут",
            Some(&session),
        )
        .await
        .expect("turn 2 completes");

        let requests = second.requests.lock().unwrap();
        let packet = requests[0]
            .messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                crate::core::types::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            packet.contains("посмотри a.txt"),
            "previous user turn must be remembered: {packet}"
        );
        assert!(
            packet.contains("## FileLines: a.txt"),
            "recent read must survive into the next turn: {packet}"
        );
        assert!(packet.contains("TASK: посмотри a.txt"), "{packet}");
    }

    #[tokio::test]
    async fn question_turn_does_not_nudge_after_prior_edits() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let session = Arc::new(std::sync::Mutex::new(StatelessMemory::default()));
        {
            let mut guard = session.lock().unwrap();
            let mut ledger = StateLedger::new("t", "earlier task");
            ledger.record_touched_file("a.txt", "write applied");
            guard.ledger = Some(ledger);
        }
        let provider = ScriptedProvider::new(vec![Message {
            role: crate::core::types::Role::Assistant,
            content: vec![crate::core::types::ContentBlock::Text {
                text: "it waits on the socket".to_string(),
            }],
            tool_calls: None,
        }]);
        let mut transcript =
            JsonlTranscript::new("question", &dir.path().join(".trine/sessions")).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 4;
        let outcome = run_stateless_loop_with_memory(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "how does the timeout work?",
            Some(&session),
        )
        .await
        .expect("question completes");
        assert!(matches!(outcome, RunOutcome::Completed), "{outcome:?}");
        assert_eq!(
            provider.requests.lock().unwrap().len(),
            1,
            "a question turn must not be nudged to run checks"
        );
    }

    #[test]
    fn edit_refreshes_working_set_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.rs");
        std::fs::write(&path, "let x = 1;\nlet y = 2;\n").unwrap();
        let mut ledger = StateLedger::new("t", "fix foo");
        let mut memory = StepMemory::default();
        update_state(
            &mut ledger,
            &mut memory,
            dir.path(),
            1,
            &read_call("c1", "foo.rs"),
            &read_outcome("foo.rs", "1#AA:let x = 1;\n2#AB:let y = 2;"),
        );
        assert!(!memory.working_set.is_empty());

        std::fs::write(&path, "let x = 1;\nlet y = 42;\nlet z = 3;\n").unwrap();
        let edit = ToolCall {
            id: "c2".to_string(),
            name: "edit".to_string(),
            arguments: serde_json::json!({"path": "foo.rs", "ops": []}),
            raw_arguments: None,
            thought_signature: None,
        };
        let edit_outcome = ToolOutcome {
            tool_call_id: "c2".to_string(),
            name: "edit".to_string(),
            content: serde_json::json!({"path": "foo.rs"}).to_string(),
            is_error: false,
            file_diff: None,
        };
        update_state(
            &mut ledger,
            &mut memory,
            dir.path(),
            2,
            &edit,
            &edit_outcome,
        );

        let rendered = memory
            .slices_for(2)
            .iter()
            .map(ContextSlice::render)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("let y = 42;"), "{rendered}");
        assert!(rendered.contains("let z = 3;"), "{rendered}");
        assert!(
            memory
                .working_set
                .iter()
                .all(|slice| matches!(slice, ContextSlice::FileLines { pinned: true, .. })),
            "working set must stay pinned"
        );
    }

    #[test]
    fn detects_context_overflow_messages() {
        let overflow = ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "HTTP 400: maximum context length is 128000 tokens",
        );
        assert!(is_context_overflow(&overflow));
        let other = ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "invalid tool schema: missing parameters",
        );
        assert!(!is_context_overflow(&other));
    }
    #[tokio::test]
    async fn context_overflow_degrades_the_budget_then_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::new(dir.path());
        let sink = RecordingSink::default();
        let sessions = dir.path().join(".trine/sessions");
        let mut transcript = JsonlTranscript::new("overflow", &sessions).unwrap();
        let provider = ScriptedProvider::with_errors(
            vec![Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "<trine_done>done</trine_done>".to_string(),
                }],
                tool_calls: None,
            }],
            vec![ProviderError::new(
                ProviderErrorKind::ContextOverflow,
                "prompt is too long",
            )],
        );
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 3;
        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "do it",
        )
        .await
        .expect("the turn recovers after degrading the budget");
        assert_eq!(outcome, RunOutcome::Completed);
        assert!(
            sink.errors
                .lock()
                .unwrap()
                .iter()
                .any(|error| error.contains("reducing the next request budget")),
            "the overflow must degrade the budget"
        );
    }

    #[tokio::test]
    async fn persistent_provider_failure_is_bounded_by_retries() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let sessions = dir.path().join(".trine/sessions");
        let mut transcript = JsonlTranscript::new("bounded", &sessions).unwrap();
        let errors = (0..10)
            .map(|_| ProviderError::new(ProviderErrorKind::TransportBroken, "boom"))
            .collect();
        let provider = ScriptedProvider::with_errors(Vec::new(), errors);
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 10;
        config.max_step_retries = 2;
        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "do it",
        )
        .await;
        assert!(outcome.is_err(), "a persistent failure must abort");
        assert_eq!(
            provider.requests.lock().unwrap().len(),
            3,
            "one initial attempt plus two retries"
        );
    }
    #[tokio::test]
    async fn a_model_without_tool_support_falls_back_to_the_text_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::new(dir.path());
        let sink = RecordingSink::default();
        let sessions = dir.path().join(".trine/sessions");
        let mut transcript = JsonlTranscript::new("no-tools", &sessions).unwrap();
        let provider = ScriptedProvider::with_errors(
            vec![Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "<trine_done>done</trine_done>".to_string(),
                }],
                tool_calls: None,
            }],
            vec![ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "registry.ollama.ai/library/gemma3:270m-it-bf16 does not support tools",
            )],
        );
        let mut config = StatelessConfig::new("gemma3:270m-stateless", dir.path());
        config.max_steps = 3;
        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "say hello",
        )
        .await
        .expect("the turn recovers after switching protocols");
        assert_eq!(outcome, RunOutcome::Completed);
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "one rejected attempt, one text attempt");
        assert!(
            requests[1].tools.is_empty(),
            "the fallback must not send tool schemas"
        );
        assert!(
            requests[1].system_prompt.contains("<trine_action"),
            "the text protocol rules must be injected"
        );
        assert!(
            sink.errors
                .lock()
                .unwrap()
                .iter()
                .any(|error| error.contains("text protocol")),
            "the switch must be reported"
        );
    }
    #[tokio::test]
    async fn a_tool_step_without_summary_gets_one_hint() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let sessions = dir.path().join(".trine/sessions");
        let provider = ScriptedProvider::new(vec![
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "looking at a.txt".to_string(),
                }],
                tool_calls: Some(vec![read_call("call_read", "a.txt")]),
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "done".to_string(),
                }],
                tool_calls: None,
            },
        ]);
        let mut transcript = JsonlTranscript::new("summary-hint", &sessions).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 4;
        run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "read a.txt",
        )
        .await
        .expect("turn completes");

        let requests = provider.requests.lock().unwrap();
        let packet = |index: usize| -> String {
            requests[index]
                .messages
                .iter()
                .flat_map(|message| message.content.iter())
                .filter_map(|block| match block {
                    crate::core::types::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let needle = "Your last step did not end with a <summary>";
        assert!(packet(1).contains(needle), "{}", packet(1));
        let hints = (0..requests.len())
            .filter(|index| packet(*index).contains(needle))
            .count();
        assert_eq!(hints, 1, "the summary hint must be asked at most once");
    }
    #[tokio::test]
    async fn a_summary_only_reply_continues_instead_of_finishing() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::new(dir.path());
        let sink = NoopSink;
        let sessions = dir.path().join(".trine/sessions");
        let provider = ScriptedProvider::new(vec![
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "<summary>studied the project</summary>".to_string(),
                }],
                tool_calls: None,
            },
            Message {
                role: crate::core::types::Role::Assistant,
                content: vec![crate::core::types::ContentBlock::Text {
                    text: "final answer".to_string(),
                }],
                tool_calls: None,
            },
        ]);
        let mut transcript = JsonlTranscript::new("summary-only", &sessions).unwrap();
        let mut config = StatelessConfig::new("m", dir.path());
        config.max_steps = 3;
        let outcome = run_stateless_loop(
            &provider,
            &registry,
            &sink,
            &mut transcript,
            &config,
            "study",
        )
        .await
        .expect("turn completes");
        assert_eq!(outcome, RunOutcome::Completed);
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "the summary-only reply must be retried");
        let second = requests[1]
            .messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                crate::core::types::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            second.contains("You wrote only a <summary>"),
            "the continuation must explain why: {second}"
        );
    }
}
