pub mod chaos;
pub mod metrics;
pub mod report;
pub mod task;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::core::context::BudgetProfile;
use crate::core::transcript::JsonlTranscript;
use crate::memory::{BenchRunRow, MemoryStore};
use crate::modes::hybrid::{HybridConfig, run_hybrid_loop};
use crate::modes::loop_basic::{BasicLoopConfig, run_basic_loop};
use crate::modes::stateless::{StatelessConfig, run_stateless_loop};
use crate::providers::LlmProvider;
use crate::tools::dispatcher::ToolRegistry;
use crate::tools::exec::{self, ExecOptions};

pub use chaos::ChaosProvider;
pub use metrics::{MetricsEventSink, ModelPricing, RunMetrics};
pub use report::{BenchResult, render_csv, render_json, render_markdown, write_report};
pub use task::{
    BenchTask, Difficulty, SetupFile, builtin_tasks, load_tasks_from_path, load_tasks_from_toml,
    prepare_sandbox,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchMode {
    Basic,
    Stateless,
    StatelessStructured,
    StatelessSchemaless,
    Hybrid(u8),
}

impl BenchMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim().to_lowercase();
        match s.as_str() {
            "basic" | "baseline" => Ok(Self::Basic),
            "stateless" => Ok(Self::Stateless),
            "stateless-structured" | "stateless_structured" => Ok(Self::StatelessStructured),
            "stateless-schemaless" | "stateless_schemaless" => Ok(Self::StatelessSchemaless),
            "hybrid" => Ok(Self::Hybrid(50)),
            _ => {
                let pct = s
                    .strip_prefix("hybrid@")
                    .or_else(|| s.strip_prefix("hybrid-"))
                    .or_else(|| s.strip_prefix("hybrid:"))
                    .ok_or_else(|| format!("unknown bench mode `{raw}`"))?;
                let pct: u8 = pct
                    .parse()
                    .map_err(|_| format!("invalid hybrid epoch percent in `{raw}`"))?;
                if !(1..=95).contains(&pct) {
                    return Err(format!("hybrid epoch percent must be 1..=95, got {pct}"));
                }
                Ok(Self::Hybrid(pct))
            }
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Basic => "baseline".to_string(),
            Self::Stateless => "stateless".to_string(),
            Self::StatelessStructured => "stateless-structured".to_string(),
            Self::StatelessSchemaless => "stateless-schemaless".to_string(),
            Self::Hybrid(pct) => format!("hybrid@{pct}"),
        }
    }

    fn is_cumulative_usage(self) -> bool {
        matches!(self, Self::Basic)
    }
}

#[derive(Clone)]
pub struct BenchModelSpec {
    pub preset_name: String,
    pub model: String,
    pub provider: Arc<dyn LlmProvider>,
    pub pricing: ModelPricing,
    pub max_context_tokens: usize,
    pub temperature: f32,
    pub num_ctx: Option<u32>,
}

impl BenchModelSpec {
    pub fn new(preset_name: String, model: String, provider: Arc<dyn LlmProvider>) -> Self {
        let pricing = ModelPricing::builtin_for_model(&model).unwrap_or_default();
        Self {
            preset_name,
            model,
            provider,
            pricing,
            max_context_tokens: 128_000,
            temperature: 0.0,
            num_ctx: None,
        }
    }
}

pub struct BenchConfig {
    pub tasks: Vec<BenchTask>,
    pub modes: Vec<BenchMode>,
    pub models: Vec<BenchModelSpec>,
    pub db_workspace: Option<PathBuf>,
}

pub async fn run_benchmark(config: &BenchConfig) -> Vec<BenchResult> {
    let mut results = Vec::new();
    let mut store = config
        .db_workspace
        .as_deref()
        .and_then(|ws| MemoryStore::open(ws).ok());

    for model in &config.models {
        let _ = warmup_model(model).await;

        for task in &config.tasks {
            for &mode in &config.modes {
                let result = run_single(task, mode, model).await;
                if let Some(db) = store.as_mut() {
                    let row = BenchRunRow {
                        run_id: result.run_id.clone(),
                        mode: result.mode.clone(),
                        model_preset: result.model_preset.clone(),
                        task_id: result.task_id.clone(),
                        passed: result.passed,
                        wall_clock_ms: result.wall_clock_ms,
                        uncached_in: result.uncached_in,
                        cached_in: result.cached_in,
                        output_tokens: result.output_tokens,
                        cost_usd: result.cost_usd,
                        steps: result.steps,
                        loops_detected: result.loops_detected,
                        epoch_compactions: result.epoch_compactions,
                        created_at: now_secs(),
                    };
                    let _ = db.save_bench_run(&row);
                }
                results.push(result);
            }
        }
    }
    results
}

async fn run_single(task: &BenchTask, mode: BenchMode, model: &BenchModelSpec) -> BenchResult {
    let mode_label = mode.label();
    let run_id = format!("bench-{}-{}-{}", task.id, mode_label, now_millis());
    let started = Instant::now();

    let sandbox = match prepare_sandbox(task) {
        Ok(dir) => dir,
        Err(e) => {
            return BenchResult {
                run_id,
                task_id: task.id.clone(),
                mode: mode_label,
                model_preset: model.preset_name.clone(),
                passed: false,
                wall_clock_ms: started.elapsed().as_millis() as u64,
                uncached_in: 0,
                cached_in: 0,
                output_tokens: 0,
                cost_usd: 0.0,
                steps: 0,
                tool_calls: 0,
                failed_edits: 0,
                loops_detected: 0,
                provider_switches: 0,
                epoch_compactions: 0,
                avg_packet_tokens: 0,
                peak_packet_tokens: 0,
                budget_degraded_steps: 0,
                error: Some(format!("sandbox setup failed: {e}")),
            };
        }
    };

    let ws = sandbox.path();
    let sessions_dir = crate::core::config::data_dir().join("sessions");
    let mut transcript = match JsonlTranscript::new(&run_id, &sessions_dir) {
        Ok(t) => t,
        Err(e) => {
            return BenchResult {
                run_id,
                task_id: task.id.clone(),
                mode: mode_label,
                model_preset: model.preset_name.clone(),
                passed: false,
                wall_clock_ms: started.elapsed().as_millis() as u64,
                uncached_in: 0,
                cached_in: 0,
                output_tokens: 0,
                cost_usd: 0.0,
                steps: 0,
                tool_calls: 0,
                failed_edits: 0,
                loops_detected: 0,
                provider_switches: 0,
                epoch_compactions: 0,
                avg_packet_tokens: 0,
                peak_packet_tokens: 0,
                budget_degraded_steps: 0,
                error: Some(format!("transcript failed: {e}")),
            };
        }
    };

    let registry = ToolRegistry::new(ws);
    let sink = MetricsEventSink::new(mode.is_cumulative_usage());
    let max_steps = task.max_steps.max(1);
    let temperature = Some(model.temperature);
    let verify_cmd = if task.verify_cmd.trim().is_empty() {
        None
    } else {
        Some(task.verify_cmd.clone())
    };

    let run_err: Option<String> = match mode {
        BenchMode::Basic => {
            let mut cfg = BasicLoopConfig::new(&model.model, ws).with_max_steps(max_steps);
            cfg.temperature = temperature;
            cfg.num_ctx = model.num_ctx;
            run_basic_loop(
                model.provider.as_ref(),
                &registry,
                &sink,
                &mut transcript,
                &cfg,
                &task.prompt,
            )
            .await
            .err()
            .map(|e| e.to_string())
        }
        BenchMode::Stateless | BenchMode::StatelessStructured | BenchMode::StatelessSchemaless => {
            let structured = matches!(mode, BenchMode::StatelessStructured);
            let cfg = StatelessConfig {
                model: model.model.clone(),
                workspace_root: ws.to_path_buf(),
                max_steps,
                budget: BudgetProfile::Balanced,
                schemaless: matches!(mode, BenchMode::StatelessSchemaless),
                max_step_retries: 3,
                system_prompt: None,
                budget_locked: false,
                structured,
                verify_cmd: verify_cmd.clone(),
                max_verify_repairs: 2,
                oracle: None,
                temperature,
                num_ctx: model.num_ctx,
                max_packet_tokens: None,
                reserve_output_tokens: 4_096,
                model_profiles: crate::core::config::Config::load().model_profiles,
                model_class: None,
                prune_tool_results: true,
            };
            run_stateless_loop(
                model.provider.as_ref(),
                &registry,
                &sink,
                &mut transcript,
                &cfg,
                &task.prompt,
            )
            .await
            .err()
            .map(|e| e.to_string())
        }
        BenchMode::Hybrid(pct) => {
            let cfg = HybridConfig::new(&model.model, ws)
                .with_epoch_percent(pct)
                .with_max_context_tokens(model.max_context_tokens)
                .with_max_steps(max_steps)
                .with_verify_cmd(verify_cmd.clone())
                .with_temperature(temperature)
                .with_num_ctx(model.num_ctx);
            run_hybrid_loop(
                model.provider.as_ref(),
                &registry,
                &sink,
                &mut transcript,
                &cfg,
                &task.prompt,
                &mut None,
            )
            .await
            .err()
            .map(|e| e.to_string())
        }
    };

    let exec_opts = ExecOptions {
        artifact_dir: ws.join(".trine/artifacts"),
        ..ExecOptions::default()
    };
    let quoted = format!("'{}'", ws.to_string_lossy().replace('\'', "'\\''"));
    let wrapped = format!("cd -- {quoted} && {}", task.verify_cmd);
    let passed = match exec::run(&wrapped, &exec_opts).await {
        Ok(res) => res.exit_code == Some(0),
        Err(_) => false,
    };

    let wall_clock_ms = started.elapsed().as_millis() as u64;
    let metrics = sink.snapshot();
    let cost_usd = model.pricing.estimate_cost_usd(
        metrics.uncached_in,
        metrics.cached_in,
        metrics.output_tokens,
    );

    BenchResult {
        run_id,
        task_id: task.id.clone(),
        mode: mode_label,
        model_preset: model.preset_name.clone(),
        passed,
        wall_clock_ms,
        uncached_in: metrics.uncached_in,
        cached_in: metrics.cached_in,
        output_tokens: metrics.output_tokens,
        cost_usd,
        steps: metrics.steps,
        tool_calls: metrics.tool_calls,
        failed_edits: metrics.failed_edits,
        loops_detected: metrics.loops_detected,
        provider_switches: metrics.provider_switches,
        epoch_compactions: metrics.epoch_compactions,
        avg_packet_tokens: if metrics.packet_samples > 0 {
            metrics.packet_tokens_sum / u64::from(metrics.packet_samples)
        } else {
            0
        },
        peak_packet_tokens: metrics.peak_packet_tokens,
        budget_degraded_steps: metrics.budget_degraded_steps,
        error: run_err,
    }
}

async fn warmup_model(model: &BenchModelSpec) {
    use crate::core::types::{ContentBlock, Message, Role};
    let req = crate::providers::ProviderRequest::new(
        &model.model,
        "You are a warmup probe.",
        vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "ping".to_string(),
            }],
            tool_calls: None,
        }],
    );
    if let Ok(mut stream) = model.provider.stream(req).await {
        use futures_util::StreamExt;
        while stream.next().await.is_some() {}
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bench_mode_parses_all_variants() {
        assert_eq!(BenchMode::parse("basic").unwrap(), BenchMode::Basic);
        assert_eq!(BenchMode::parse("baseline").unwrap(), BenchMode::Basic);
        assert_eq!(BenchMode::parse("stateless").unwrap(), BenchMode::Stateless);
        assert_eq!(
            BenchMode::parse("stateless-structured").unwrap(),
            BenchMode::StatelessStructured
        );
        assert_eq!(
            BenchMode::parse("stateless-schemaless").unwrap(),
            BenchMode::StatelessSchemaless
        );
        assert_eq!(
            BenchMode::parse("hybrid@20").unwrap(),
            BenchMode::Hybrid(20)
        );
        assert_eq!(
            BenchMode::parse("hybrid-50").unwrap(),
            BenchMode::Hybrid(50)
        );
        assert_eq!(
            BenchMode::parse("hybrid:80").unwrap(),
            BenchMode::Hybrid(80)
        );
        assert!(BenchMode::parse("hybrid@0").is_err());
        assert!(BenchMode::parse("nope").is_err());
    }
}
