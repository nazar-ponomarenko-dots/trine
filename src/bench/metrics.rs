use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::core::events::{AgentEvent, EventSink};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ModelPricing {
    pub input_per_1m: f64,
    pub cached_per_1m: f64,
    pub output_per_1m: f64,
}

impl ModelPricing {
    pub fn estimate_cost_usd(&self, uncached_in: u64, cached_in: u64, output: u64) -> f64 {
        (uncached_in as f64 * self.input_per_1m
            + cached_in as f64 * self.cached_per_1m
            + output as f64 * self.output_per_1m)
            / 1_000_000.0
    }

    pub fn builtin_for_model(model: &str) -> Option<Self> {
        let lower = model.trim().to_lowercase();
        let short = lower
            .rsplit('/')
            .next()
            .unwrap_or(lower.as_str())
            .to_string();

        if lower == "ollama" || lower.starts_with("ollama/") {
            return Some(Self::free());
        }
        if short.starts_with("deepseek-chat") || short.starts_with("deepseek-v3") {
            return Some(Self {
                input_per_1m: 0.27,
                cached_per_1m: 0.07,
                output_per_1m: 1.10,
            });
        }
        if short.starts_with("deepseek-reasoner") {
            return Some(Self {
                input_per_1m: 0.55,
                cached_per_1m: 0.07,
                output_per_1m: 2.19,
            });
        }
        if short.starts_with("claude-opus") {
            return Some(Self {
                input_per_1m: 15.0,
                cached_per_1m: 1.5,
                output_per_1m: 75.0,
            });
        }
        if short.starts_with("claude-haiku") {
            return Some(Self {
                input_per_1m: 1.0,
                cached_per_1m: 0.1,
                output_per_1m: 5.0,
            });
        }
        if short.starts_with("claude-") {
            return Some(Self {
                input_per_1m: 3.0,
                cached_per_1m: 0.3,
                output_per_1m: 15.0,
            });
        }
        if short.starts_with("gemini-") {
            if short.contains("flash-lite") {
                return Some(Self::free());
            }
            if short.contains("pro") {
                return Some(Self {
                    input_per_1m: 1.25,
                    cached_per_1m: 0.31,
                    output_per_1m: 10.0,
                });
            }
            return Some(Self {
                input_per_1m: 0.30,
                cached_per_1m: 0.075,
                output_per_1m: 2.50,
            });
        }
        None
    }

    pub fn free() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunMetrics {
    pub uncached_in: u64,
    pub cached_in: u64,
    pub output_tokens: u64,
    pub steps: usize,
    pub tool_calls: usize,
    pub failed_edits: usize,
    pub failed_tools: usize,
    pub loops_detected: usize,
    pub provider_switches: usize,
    pub epoch_compactions: u32,
}

#[derive(Debug, Default)]
struct MetricsState {
    metrics: RunMetrics,
    in_flight: HashMap<String, (String, String)>,
    last_call: Option<(String, String)>,
    same_call_streak: usize,
    last_error: Option<(String, String)>,
    same_error_streak: usize,
}

pub struct MetricsEventSink {
    cumulative_usage: bool,
    inner: Option<Arc<dyn EventSink>>,
    state: Mutex<MetricsState>,
}

impl MetricsEventSink {
    pub fn new(cumulative_usage: bool) -> Self {
        Self {
            cumulative_usage,
            inner: None,
            state: Mutex::new(MetricsState::default()),
        }
    }

    pub fn with_forward(mut self, inner: Arc<dyn EventSink>) -> Self {
        self.inner = Some(inner);
        self
    }

    pub fn snapshot(&self) -> RunMetrics {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics
            .clone()
    }
}

impl EventSink for MetricsEventSink {
    fn emit(&self, event: AgentEvent) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &event {
                AgentEvent::StepCompleted => {
                    st.metrics.steps += 1;
                }
                AgentEvent::UsageUpdated {
                    uncached_in,
                    cached_in,
                    output,
                } => {
                    if self.cumulative_usage {
                        st.metrics.uncached_in = *uncached_in;
                        st.metrics.cached_in = *cached_in;
                        st.metrics.output_tokens = *output;
                    } else {
                        st.metrics.uncached_in += *uncached_in;
                        st.metrics.cached_in += *cached_in;
                        st.metrics.output_tokens += *output;
                    }
                }
                AgentEvent::ToolStarted {
                    call_id,
                    name,
                    summary,
                } => {
                    st.metrics.tool_calls += 1;
                    st.in_flight
                        .insert(call_id.clone(), (name.clone(), summary.clone()));
                    let sig = (name.clone(), summary.clone());
                    if st.last_call.as_ref() == Some(&sig) {
                        st.same_call_streak += 1;
                        if st.same_call_streak >= 2 {
                            st.metrics.loops_detected += 1;
                        }
                    } else {
                        st.last_call = Some(sig);
                        st.same_call_streak = 1;
                    }
                }
                AgentEvent::ToolFinished {
                    call_id,
                    name,
                    is_error,
                    preview,
                } => {
                    st.in_flight.remove(call_id);
                    if *is_error {
                        st.metrics.failed_tools += 1;
                        if name == "edit" {
                            st.metrics.failed_edits += 1;
                        }
                        let err_sig = (name.clone(), preview.clone());
                        if st.last_error.as_ref() == Some(&err_sig) {
                            st.same_error_streak += 1;
                            if st.same_error_streak >= 2 {
                                st.metrics.loops_detected += 1;
                            }
                        } else {
                            st.last_error = Some(err_sig);
                            st.same_error_streak = 1;
                        }
                    } else {
                        st.last_error = None;
                        st.same_error_streak = 0;
                    }
                }
                AgentEvent::ProviderSwitched { .. } => {
                    st.metrics.provider_switches += 1;
                }
                AgentEvent::EpochCompacted { .. } => {
                    st.metrics.epoch_compactions += 1;
                }
                _ => {}
            }
        }

        if let Some(inner) = &self.inner {
            inner.emit(event);
        } else if let AgentEvent::ApprovalRequired { reply, .. } = event {
            let _ = reply.send(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_sink_tracks_deltas_edits_and_loops() {
        let sink = MetricsEventSink::new(false);
        sink.emit(AgentEvent::StepCompleted);
        sink.emit(AgentEvent::UsageUpdated {
            uncached_in: 100,
            cached_in: 20,
            output: 30,
        });
        sink.emit(AgentEvent::StepCompleted);
        sink.emit(AgentEvent::UsageUpdated {
            uncached_in: 50,
            cached_in: 40,
            output: 10,
        });

        for i in 1..=2 {
            sink.emit(AgentEvent::ToolStarted {
                call_id: format!("c{i}"),
                name: "edit".to_string(),
                summary: "src/lib.rs".to_string(),
            });
            sink.emit(AgentEvent::ToolFinished {
                call_id: format!("c{i}"),
                name: "edit".to_string(),
                is_error: true,
                preview: "hash mismatch".to_string(),
            });
        }
        sink.emit(AgentEvent::ProviderSwitched {
            from: "a".to_string(),
            to: "b".to_string(),
            reason: "rate_limited".to_string(),
        });

        let m = sink.snapshot();
        assert_eq!(m.steps, 2);
        assert_eq!(m.uncached_in, 150);
        assert_eq!(m.cached_in, 60);
        assert_eq!(m.output_tokens, 40);
        assert_eq!(m.tool_calls, 2);
        assert_eq!(m.failed_tools, 2);
        assert_eq!(m.failed_edits, 2);
        assert!(m.loops_detected >= 1);
        assert_eq!(m.provider_switches, 1);
    }

    #[test]
    fn metrics_sink_handles_cumulative_baseline_usage() {
        let sink = MetricsEventSink::new(true);
        sink.emit(AgentEvent::StepCompleted);
        sink.emit(AgentEvent::UsageUpdated {
            uncached_in: 100,
            cached_in: 0,
            output: 20,
        });
        sink.emit(AgentEvent::StepCompleted);
        sink.emit(AgentEvent::UsageUpdated {
            uncached_in: 250,
            cached_in: 50,
            output: 45,
        });
        let m = sink.snapshot();
        assert_eq!(m.steps, 2);
        assert_eq!((m.uncached_in, m.cached_in, m.output_tokens), (250, 50, 45));
    }

    #[test]
    fn metrics_sink_counts_steps_without_usage() {
        let sink = MetricsEventSink::new(false);
        sink.emit(AgentEvent::StepCompleted);
        sink.emit(AgentEvent::StepCompleted);
        sink.emit(AgentEvent::StepCompleted);
        let m = sink.snapshot();
        assert_eq!(m.steps, 3);
        assert_eq!(m.uncached_in, 0);
    }

    #[test]
    fn different_read_ranges_do_not_count_as_loops() {
        let sink = MetricsEventSink::new(false);
        for (i, start) in [1u64, 101, 201].iter().enumerate() {
            sink.emit(AgentEvent::ToolStarted {
                call_id: format!("c{i}"),
                name: "read".to_string(),
                summary: format!("src/lib.rs [start={start} limit=100]"),
            });
        }
        assert_eq!(sink.snapshot().loops_detected, 0);
    }

    #[test]
    fn deepseek_chat_has_non_zero_cost() {
        let pricing = ModelPricing::builtin_for_model("deepseek/deepseek-chat")
            .expect("deepseek-chat has a built-in price");
        let cost = pricing.estimate_cost_usd(1_000_000, 1_000_000, 1_000_000);
        assert!((cost - 1.44).abs() < 1e-9, "cost was {cost}");
        assert!(pricing.estimate_cost_usd(10_000, 2_000, 500) > 0.0);

        let local = ModelPricing::builtin_for_model("ollama/nemotron-3.5-bolt:e4b")
            .expect("ollama is priced as free");
        assert_eq!(local.estimate_cost_usd(5_000, 5_000, 5_000), 0.0);
    }

    #[test]
    fn metrics_sink_counts_epoch_compactions() {
        let sink = MetricsEventSink::new(false);
        sink.emit(AgentEvent::EpochCompacted {
            epoch: 0,
            reason: "threshold".to_string(),
        });
        sink.emit(AgentEvent::EpochCompacted {
            epoch: 1,
            reason: "provider_switch".to_string(),
        });
        let m = sink.snapshot();
        assert_eq!(m.epoch_compactions, 2);
    }
}
