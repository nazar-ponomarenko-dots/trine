use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::memory::BenchRunRow;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchResult {
    pub run_id: String,
    pub task_id: String,
    pub mode: String,
    pub model_preset: String,
    pub passed: bool,
    pub wall_clock_ms: u64,
    pub uncached_in: u64,
    pub cached_in: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub steps: usize,
    pub tool_calls: usize,
    pub failed_edits: usize,
    pub loops_detected: usize,
    pub provider_switches: usize,
    pub epoch_compactions: u32,
    /// Mean assembled packet size in tokens (0 for runs without ContextStats).
    #[serde(default)]
    pub avg_packet_tokens: u64,
    /// Largest assembled packet observed in the run.
    #[serde(default)]
    pub peak_packet_tokens: u64,
    /// Steps that ran on a degraded (sub-peak) packet budget.
    #[serde(default)]
    pub budget_degraded_steps: u32,
    pub error: Option<String>,
}

impl From<&BenchRunRow> for BenchResult {
    fn from(row: &BenchRunRow) -> Self {
        Self {
            run_id: row.run_id.clone(),
            task_id: row.task_id.clone(),
            mode: row.mode.clone(),
            model_preset: row.model_preset.clone(),
            passed: row.passed,
            wall_clock_ms: row.wall_clock_ms,
            uncached_in: row.uncached_in,
            cached_in: row.cached_in,
            output_tokens: row.output_tokens,
            cost_usd: row.cost_usd,
            steps: row.steps,
            tool_calls: 0,
            failed_edits: 0,
            loops_detected: row.loops_detected,
            provider_switches: 0,
            epoch_compactions: row.epoch_compactions,
            avg_packet_tokens: 0,
            peak_packet_tokens: 0,
            budget_degraded_steps: 0,
            error: None,
        }
    }
}

fn scenario(mode: &str) -> &'static str {
    match mode {
        "stateless-schemaless" => "protocol-ablation",
        "stateless-structured" => "pipeline",
        _ => "context-ablation",
    }
}

pub fn render_markdown(results: &[BenchResult]) -> String {
    if results.is_empty() {
        return "No benchmark runs recorded.\n".to_string();
    }
    let mut groups: BTreeMap<(&str, &str, &str), Vec<&BenchResult>> = BTreeMap::new();
    for r in results {
        groups
            .entry((scenario(&r.mode), r.model_preset.as_str(), r.mode.as_str()))
            .or_default()
            .push(r);
    }

    let mut out = String::from(
        "| Scenario | Model | Mode | Runs | Pass% | Avg Time (ms) | Uncached In | Cached In | Out | Cache% | Cost $ | Steps | Loops | Epoch↺ | Ctx avg/peak | Degraded |\n\
         |---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    for ((scene, model, mode), rows) in groups {
        let count = rows.len() as f64;
        let passed = rows.iter().filter(|r| r.passed).count() as f64;
        let pass_pct = (passed / count) * 100.0;
        let avg_ms = rows.iter().map(|r| r.wall_clock_ms).sum::<u64>() as f64 / count;
        let uncached: u64 = rows.iter().map(|r| r.uncached_in).sum();
        let cached: u64 = rows.iter().map(|r| r.cached_in).sum();
        let output: u64 = rows.iter().map(|r| r.output_tokens).sum();
        let cost: f64 = rows.iter().map(|r| r.cost_usd).sum();
        let steps: usize = rows.iter().map(|r| r.steps).sum();
        let loops: usize = rows.iter().map(|r| r.loops_detected).sum();
        let epochs: u32 = rows.iter().map(|r| r.epoch_compactions).sum();
        let packet_sum: u64 = rows.iter().map(|r| r.avg_packet_tokens).sum();
        let packet_runs: u64 = rows
            .iter()
            .map(|r| u64::from(r.peak_packet_tokens > 0))
            .sum();
        let peak = rows.iter().map(|r| r.peak_packet_tokens).max().unwrap_or(0);
        let ctx = packet_sum
            .checked_div(packet_runs)
            .map(|avg| format!("~{avg}/{peak}"))
            .unwrap_or_else(|| "—".to_string());
        let degraded: u32 = rows.iter().map(|r| r.budget_degraded_steps).sum();
        let cache_pct = if uncached + cached == 0 {
            0.0
        } else {
            100.0 * cached as f64 / (uncached + cached) as f64
        };
        out.push_str(&format!(
            "| {scene} | {model} | {mode} | {} | {pass_pct:.1}% | {avg_ms:.0} | {uncached} | {cached} | {output} | {cache_pct:.1}% | {cost:.4} | {steps} | {loops} | {epochs} | {ctx} | {degraded} |\n",
            rows.len()
        ));
    }
    out
}

pub fn render_csv(results: &[BenchResult]) -> String {
    let mut out = String::from(
        "run_id,task_id,mode,model_preset,passed,wall_clock_ms,uncached_in,cached_in,output_tokens,cost_usd,steps,tool_calls,failed_edits,loops_detected,provider_switches,epoch_compactions,avg_packet_tokens,peak_packet_tokens,budget_degraded_steps\n",
    );
    for r in results {
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{:.6},{},{},{},{},{},{},{},{},{}\n",
            csv_cell(&r.run_id),
            csv_cell(&r.task_id),
            csv_cell(&r.mode),
            csv_cell(&r.model_preset),
            r.passed,
            r.wall_clock_ms,
            r.uncached_in,
            r.cached_in,
            r.output_tokens,
            r.cost_usd,
            r.steps,
            r.tool_calls,
            r.failed_edits,
            r.loops_detected,
            r.provider_switches,
            r.epoch_compactions,
            r.avg_packet_tokens,
            r.peak_packet_tokens,
            r.budget_degraded_steps,
        ));
    }
    out
}

fn csv_cell(value: &str) -> String {
    if value.contains([',', '"', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

pub fn render_json(results: &[BenchResult]) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(results)
}

pub fn write_report(path: &Path, results: &[BenchResult]) -> Result<(), String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("md");
    let body = match ext {
        "json" => render_json(results).map_err(|e| format!("json report: {e}"))?,
        "csv" => render_csv(results),
        _ => render_markdown(results),
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, body).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(mode: &str, passed: bool) -> BenchResult {
        BenchResult {
            run_id: format!("r-{mode}"),
            task_id: "t1".to_string(),
            mode: mode.to_string(),
            model_preset: "mock/model".to_string(),
            passed,
            wall_clock_ms: 120,
            uncached_in: 500,
            cached_in: 100,
            output_tokens: 80,
            cost_usd: 0.0012,
            steps: 3,
            tool_calls: 2,
            failed_edits: 0,
            loops_detected: 0,
            provider_switches: 0,
            epoch_compactions: 0,
            avg_packet_tokens: 0,
            peak_packet_tokens: 0,
            budget_degraded_steps: 0,
            error: None,
        }
    }

    #[test]
    fn renders_markdown_csv_and_json() {
        let rows = vec![sample("basic", true), sample("stateless", false)];
        let md = render_markdown(&rows);
        assert!(md.contains("| Scenario | Model | Mode | Runs | Pass% |"));
        assert!(md.contains("| context-ablation | mock/model | basic | 1 | 100.0% |"));
        assert!(md.contains("| context-ablation | mock/model | stateless | 1 | 0.0% |"));
        let scenarios = render_markdown(&[
            sample("basic", true),
            sample("stateless-schemaless", true),
            sample("stateless-structured", true),
        ]);
        assert!(scenarios.contains("| protocol-ablation | mock/model | stateless-schemaless |"));
        assert!(scenarios.contains("| pipeline | mock/model | stateless-structured |"));

        let csv = render_csv(&rows);
        assert!(csv.starts_with("run_id,task_id,mode,"));
        assert_eq!(csv.lines().count(), 3);

        let json = render_json(&rows).unwrap();
        let parsed: Vec<BenchResult> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.len(), 2);
    }
}
