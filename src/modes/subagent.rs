//! The `subagent` tool: a nested agent loop with its own context, mode and
//! model. The main agent gets back only the subagent's final report, so bulky
//! exploration stays out of its packet.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::events::{AgentEvent, EventSink};
use crate::core::transcript::JsonlTranscript;
use crate::oracle::{OracleBrief, OracleClient, OracleTaskKind};
use crate::providers::LlmProvider;
use crate::tools::dispatcher::{SubagentSpec, ToolRegistry};

/// Default cap for a nested run: a subagent must not be able to loop forever.
pub const DEFAULT_SUBAGENT_STEPS: usize = 12;
/// The report is handed back to the main model, so keep it small.
const MAX_REPORT_CHARS: usize = 12_000;

/// Collects the subagent's final text while forwarding only the events the
/// main session must react to (approvals and usage).
struct SubagentSink {
    main: Arc<dyn EventSink>,
    text: Mutex<String>,
    tools: Mutex<usize>,
}

impl SubagentSink {
    fn new(main: Arc<dyn EventSink>) -> Self {
        Self {
            main,
            text: Mutex::new(String::new()),
            tools: Mutex::new(0),
        }
    }

    fn take_text(&self) -> String {
        self.text
            .lock()
            .map(|mut text| std::mem::take(&mut *text))
            .unwrap_or_default()
    }

    fn tool_count(&self) -> usize {
        self.tools.lock().map(|count| *count).unwrap_or(0)
    }
}

impl EventSink for SubagentSink {
    fn emit(&self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(text) => {
                if let Ok(mut buffer) = self.text.lock() {
                    buffer.push_str(&text);
                }
            }
            AgentEvent::ToolStarted { .. } => {
                if let Ok(mut count) = self.tools.lock() {
                    *count += 1;
                }
            }
            AgentEvent::ApprovalRequired { .. } | AgentEvent::UsageUpdated { .. } => {
                self.main.emit(event)
            }
            AgentEvent::StepError { message } => self.main.emit(AgentEvent::StepError {
                message: format!("subagent: {message}"),
            }),
            _ => {}
        }
    }
}

pub struct SubagentExecutor {
    provider: Arc<dyn LlmProvider>,
    oracle: Option<Arc<OracleClient>>,
    workspace: PathBuf,
    sink: Arc<dyn EventSink>,
    main_model: String,
    session_prefix: String,
    approvals: bool,
    plan_mode: bool,
}

impl SubagentExecutor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        oracle: Option<Arc<OracleClient>>,
        workspace: PathBuf,
        sink: Arc<dyn EventSink>,
        main_model: impl Into<String>,
        session_prefix: impl Into<String>,
        approvals: bool,
        plan_mode: bool,
    ) -> Self {
        Self {
            provider,
            oracle,
            workspace,
            sink,
            main_model: main_model.into(),
            session_prefix: session_prefix.into(),
            approvals,
            plan_mode,
        }
    }

    fn session_id(&self) -> String {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        format!("{}-sub-{millis}", self.session_prefix)
    }

    fn sub_prompt(&self, task: &str) -> String {
        format!(
            "You are a SUBAGENT of the main trine agent. Work only on the task below, in the \
             same workspace. You cannot ask the user: make reasonable decisions and return a \
             concise final report (what you found, what you changed, what is left). Do not try \
             to spawn further subagents.\n\nTASK:\n{task}"
        )
    }

    async fn run_inner(&self, spec: &SubagentSpec) -> Result<String, String> {
        if spec.model.eq_ignore_ascii_case("oracle") {
            let Some(oracle) = self.oracle.as_ref() else {
                return Err("oracle is not configured".to_string());
            };
            let brief = OracleBrief::new(
                OracleTaskKind::Plan,
                format!(
                    "Subagent task (answer directly, no tools):\n{}",
                    spec.prompt
                ),
            );
            let answer = oracle
                .ask_blocking(&brief)
                .await
                .map_err(|error| error.to_string())?;
            return Ok(format!(
                "[subagent via oracle {}]\n{answer}",
                oracle.model().unwrap_or_else(|| "default".to_string())
            ));
        }

        let model = if spec.model.is_empty() || spec.model == "default" {
            self.main_model.clone()
        } else {
            spec.model.clone()
        };
        let mode = spec.mode.trim().to_ascii_lowercase();
        let max_steps = spec.max_steps.unwrap_or(DEFAULT_SUBAGENT_STEPS).max(1);
        let session_id = self.session_id();
        let sessions_dir = crate::core::config::data_dir().join("sessions");
        let mut transcript = JsonlTranscript::new(&session_id, &sessions_dir)
            .map_err(|error| format!("cannot open subagent transcript: {error}"))?;
        let sink = SubagentSink::new(self.sink.clone());
        let mut registry = ToolRegistry::new(&self.workspace);
        registry.set_approvals(self.approvals);
        // Plan mode must stay read-only in nested runs too.
        registry.set_plan_mode(self.plan_mode);
        registry.set_session(&session_id);
        if let Some(oracle) = self.oracle.clone() {
            registry.set_oracle(oracle);
        }
        let model_class =
            crate::core::preferences::Preferences::load(&self.workspace).model_class(&model);
        let base_prompt = crate::modes::instructions::build_turn_prompt_with(
            &self.workspace,
            false,
            &session_id,
            false,
        );
        let prompt = format!("{base_prompt}\n\n{}", self.sub_prompt(&spec.prompt));

        let outcome = match mode.as_str() {
            "basic" => {
                let config = crate::modes::loop_basic::BasicLoopConfig {
                    model: model.clone(),
                    workspace_root: self.workspace.clone(),
                    max_steps,
                    system_prompt: Some(prompt),
                    temperature: None,
                    num_ctx: None,
                };
                crate::modes::loop_basic::run_basic_loop(
                    self.provider.as_ref(),
                    &registry,
                    &sink,
                    &mut transcript,
                    &config,
                    &spec.prompt,
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
            }
            "hybrid" => {
                let mut config =
                    crate::modes::hybrid::HybridConfig::new(model.clone(), &self.workspace)
                        .with_max_steps(max_steps)
                        .with_epoch_percent(
                            spec.epoch_percent
                                .unwrap_or(crate::modes::hybrid::DEFAULT_EPOCH_PERCENT),
                        );
                config.system_prompt =
                    Some(format!("{prompt}{}", crate::modes::hybrid::HYBRID_SUFFIX));
                config.model_profiles = crate::core::config::Config::load().model_profiles;
                config.model_class = model_class;
                crate::modes::hybrid::run_hybrid_loop(
                    self.provider.as_ref(),
                    &registry,
                    &sink,
                    &mut transcript,
                    &config,
                    &spec.prompt,
                    &mut None,
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
            }
            _ => {
                let mut config =
                    crate::modes::stateless::StatelessConfig::new(model.clone(), &self.workspace);
                config.max_steps = max_steps;
                config.system_prompt = Some(crate::modes::stateless::stateless_header_from(
                    prompt, false,
                ));
                config.model_profiles = crate::core::config::Config::load().model_profiles;
                config.model_class = model_class;
                config.oracle = self.oracle.clone();
                crate::modes::stateless::run_stateless_loop(
                    self.provider.as_ref(),
                    &registry,
                    &sink,
                    &mut transcript,
                    &config,
                    &spec.prompt,
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
            }
        };

        let mut report = sink.take_text();
        if report.trim().is_empty() {
            report = "[no final text from the subagent]".to_string();
        }
        let report: String = report.chars().take(MAX_REPORT_CHARS).collect();
        let tools = sink.tool_count();
        match outcome {
            Ok(()) => Ok(format!(
                "[subagent mode={mode} model={model} tools={tools}]\n{report}"
            )),
            Err(error) => Ok(format!(
                "[subagent mode={mode} model={model} tools={tools} FAILED: {error}]\n{report}"
            )),
        }
    }
}

#[async_trait::async_trait]
impl crate::tools::dispatcher::SubagentRunner for SubagentExecutor {
    async fn run_subagent(&self, spec: SubagentSpec) -> Result<String, String> {
        self.run_inner(&spec).await
    }
}
