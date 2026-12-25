use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::oneshot;

use crate::core::ledger::StateLedger;

#[derive(Debug)]
pub enum AgentEvent {
    SessionStarted {
        session_id: String,
        mode: String,
        model: String,
    },
    TextDelta(String),
    ThinkingDelta(String),
    ToolStarted {
        call_id: String,
        name: String,
        summary: String,
    },
    ToolFinished {
        call_id: String,
        name: String,
        is_error: bool,
        /// One-line status shown in the collapsed tool block.
        preview: String,
        /// Full tool output, available to frontends that show expandable details.
        detail: String,
    },
    FileChanged {
        path: String,
        added: usize,
        removed: usize,
        patch: String,
    },
    TodosUpdated {
        items: Vec<crate::core::types::TodoItem>,
    },
    ProviderSwitched {
        from: String,
        to: String,
        reason: String,
    },
    UsageUpdated {
        uncached_in: u64,
        cached_in: u64,
        cache_write_in: u64,
        output: u64,
    },
    ApprovalRequired {
        id: String,
        command: String,
        /// Optional preview of what will change (e.g. a unified diff for
        /// write/edit), shown in the approval dialog before deciding.
        detail: Option<String>,
        reply: oneshot::Sender<bool>,
    },
    StepError {
        message: String,
    },
    LedgerUpdated(Box<StateLedger>),
    TurnFinished,
    EpochCompacted {
        epoch: usize,
        reason: String,
    },
    StepCompleted,
    ContextStats(crate::core::context::ContextStats),
}

pub trait EventSink: Send + Sync {
    fn emit(&self, event: AgentEvent);
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct UsageTotals {
    uncached_in: u64,
    cached_in: u64,
    cache_write_in: u64,
    output: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum UsageSource {
    #[default]
    Unknown,
    Unconfirmed,
    Cumulative,
}

impl UsageSource {
    fn classify(first: UsageTotals) -> Self {
        if first.uncached_in >= 10_000 {
            UsageSource::Cumulative
        } else {
            UsageSource::Unconfirmed
        }
    }
}

#[derive(Debug, Default)]
pub struct CliEventSink {
    auto_approve: bool,
    open_line: AtomicBool,
    usage: Mutex<UsageTotals>,
    usage_source: Mutex<UsageSource>,
    usage_lines: AtomicU64,
}

impl CliEventSink {
    pub fn new(auto_approve: bool) -> Self {
        Self {
            auto_approve,
            open_line: AtomicBool::new(false),
            usage: Mutex::new(UsageTotals::default()),
            usage_source: Mutex::new(UsageSource::Unknown),
            usage_lines: AtomicU64::new(0),
        }
    }

    pub fn auto_approve(&self) -> bool {
        self.auto_approve
    }

    pub fn usage_totals(&self) -> (u64, u64, u64) {
        let totals = *self.usage.lock().unwrap_or_else(|e| e.into_inner());
        (totals.uncached_in, totals.cached_in, totals.output)
    }

    pub fn usage_lines(&self) -> u64 {
        self.usage_lines.load(Ordering::Relaxed)
    }

    fn close_open_line(&self) {
        if self.open_line.swap(false, Ordering::Relaxed) {
            println!();
        }
    }

    fn report_usage(&self, uncached_in: u64, cached_in: u64, cache_write_in: u64, output: u64) {
        let (step, total) = {
            let mut totals = self.usage.lock().unwrap_or_else(|e| e.into_inner());
            let mut source = self.usage_source.lock().unwrap_or_else(|e| e.into_inner());
            let reported = UsageTotals {
                uncached_in,
                cached_in,
                cache_write_in,
                output,
            };
            if *source == UsageSource::Unknown {
                *source = UsageSource::classify(reported);
            }
            let step = match *source {
                UsageSource::Cumulative => UsageTotals {
                    uncached_in: uncached_in.saturating_sub(totals.uncached_in),
                    cached_in: cached_in.saturating_sub(totals.cached_in),
                    cache_write_in: cache_write_in.saturating_sub(totals.cache_write_in),
                    output: output.saturating_sub(totals.output),
                },
                UsageSource::Unconfirmed | UsageSource::Unknown => reported,
            };
            let summed = UsageTotals {
                uncached_in: totals.uncached_in.saturating_add(step.uncached_in),
                cached_in: totals.cached_in.saturating_add(step.cached_in),
                cache_write_in: totals.cache_write_in.saturating_add(step.cache_write_in),
                output: totals.output.saturating_add(step.output),
            };
            if *source == UsageSource::Unconfirmed && summed.uncached_in > 60_000 {
                *source = UsageSource::Cumulative;
            }
            let next = match *source {
                UsageSource::Cumulative => UsageTotals {
                    uncached_in: summed.uncached_in.max(uncached_in),
                    cached_in: summed.cached_in.max(cached_in),
                    cache_write_in: summed.cache_write_in.max(cache_write_in),
                    output: summed.output.max(output),
                },
                UsageSource::Unconfirmed | UsageSource::Unknown => summed,
            };
            *totals = next;
            (step, next)
        };
        self.usage_lines.fetch_add(1, Ordering::Relaxed);
        self.close_open_line();
        println!(
            "[usage] step +{}/+{} (total in={} cached={} write={} out={})",
            step.uncached_in,
            step.output,
            total.uncached_in,
            total.cached_in,
            total.cache_write_in,
            total.output
        );
    }
}

impl EventSink for CliEventSink {
    fn emit(&self, event: AgentEvent) {
        match event {
            AgentEvent::SessionStarted {
                session_id,
                mode,
                model,
            } => println!("[session {session_id}] mode={mode} model={model}"),
            AgentEvent::TextDelta(text) => {
                use std::io::Write;
                print!("{text}");
                let _ = std::io::stdout().flush();
                if !text.is_empty() {
                    self.open_line
                        .store(!text.ends_with('\n'), Ordering::Relaxed);
                }
            }
            AgentEvent::ThinkingDelta(text) => {
                use std::io::Write;
                eprint!("{text}");
                let _ = std::io::stderr().flush();
            }
            AgentEvent::ToolStarted {
                call_id,
                name,
                summary,
            } => {
                self.close_open_line();
                println!("[tool {call_id}] {name} ... {summary}");
            }
            AgentEvent::ToolFinished {
                call_id,
                name,
                is_error,
                preview,
                ..
            } => {
                let status = if is_error { "error" } else { "ok" };
                println!("[tool {call_id}] {name} {status}: {preview}");
            }
            AgentEvent::ProviderSwitched { from, to, reason } => {
                println!("[provider] {from} -> {to} ({reason})");
            }
            AgentEvent::UsageUpdated {
                uncached_in,
                cached_in,
                cache_write_in,
                output,
            } => self.report_usage(uncached_in, cached_in, cache_write_in, output),
            AgentEvent::ApprovalRequired {
                id,
                command,
                detail,
                reply,
            } => {
                println!(
                    "[approval {id}] {command} -> auto_approve={}",
                    self.auto_approve
                );
                if let Some(preview) = detail {
                    for line in preview.lines().take(20) {
                        println!("  {line}");
                    }
                }
                let _ = reply.send(self.auto_approve);
            }
            AgentEvent::StepError { message } => eprintln!("[step error] {message}"),
            AgentEvent::LedgerUpdated(_) => {}
            AgentEvent::FileChanged { .. } | AgentEvent::TodosUpdated { .. } => {}
            AgentEvent::EpochCompacted { epoch, reason } => {
                eprintln!("[epoch {epoch}] compacted ({reason})");
            }
            AgentEvent::StepCompleted => {}
            AgentEvent::ContextStats(_) => {}
            AgentEvent::TurnFinished => {
                self.close_open_line();
                println!("[turn finished]");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approval(auto_approve: bool) -> (bool, CliEventSink) {
        let sink = CliEventSink::new(auto_approve);
        let (tx, rx) = oneshot::channel();
        sink.emit(AgentEvent::ApprovalRequired {
            id: "call_1".to_string(),
            command: "rm -rf target".to_string(),
            detail: None,
            reply: tx,
        });
        (rx.blocking_recv().expect("reply channel is open"), sink)
    }

    #[test]
    fn default_sink_declines_approval() {
        assert!(!CliEventSink::default().auto_approve());
        assert!(!approval(false).0);
    }

    #[test]
    fn auto_approve_sink_approves() {
        assert!(approval(true).0);
    }

    #[test]
    fn non_approval_events_do_not_panic() {
        let sink = CliEventSink::new(false);
        sink.emit(AgentEvent::SessionStarted {
            session_id: "s1".to_string(),
            mode: "stateless".to_string(),
            model: "test".to_string(),
        });
        sink.emit(AgentEvent::ThinkingDelta("thought".to_string()));
        sink.emit(AgentEvent::ToolStarted {
            call_id: "c1".to_string(),
            name: "read".to_string(),
            summary: "src/lib.rs".to_string(),
        });
        sink.emit(AgentEvent::ToolFinished {
            call_id: "c1".to_string(),
            name: "read".to_string(),
            is_error: false,
            preview: "ok".to_string(),
            detail: "ok".to_string(),
        });
        sink.emit(AgentEvent::ProviderSwitched {
            from: "a".to_string(),
            to: "b".to_string(),
            reason: "429".to_string(),
        });
        sink.emit(AgentEvent::UsageUpdated {
            uncached_in: 1,
            cached_in: 2,
            cache_write_in: 0,
            output: 3,
        });
        sink.emit(AgentEvent::StepError {
            message: "boom".to_string(),
        });
        sink.emit(AgentEvent::LedgerUpdated(Box::new(
            crate::core::ledger::StateLedger::new("t", "goal"),
        )));
        sink.emit(AgentEvent::TurnFinished);
    }

    #[test]
    fn usage_reports_step_delta_and_session_total() {
        let sink = CliEventSink::new(false);
        sink.emit(AgentEvent::UsageUpdated {
            uncached_in: 1_351,
            cached_in: 0,
            cache_write_in: 0,
            output: 66,
        });
        sink.emit(AgentEvent::UsageUpdated {
            uncached_in: 678,
            cached_in: 0,
            cache_write_in: 0,
            output: 45,
        });
        assert_eq!(sink.usage_totals(), (2_029, 0, 111));
        assert_eq!(sink.usage_lines(), 2);

        let cumulative = CliEventSink::new(false);
        cumulative.emit(AgentEvent::UsageUpdated {
            uncached_in: 12_000,
            cached_in: 4_000,
            cache_write_in: 0,
            output: 300,
        });
        cumulative.emit(AgentEvent::UsageUpdated {
            uncached_in: 13_100,
            cached_in: 5_200,
            cache_write_in: 0,
            output: 345,
        });
        assert_eq!(cumulative.usage_totals(), (13_100, 5_200, 345));
        assert_eq!(cumulative.usage_lines(), 2);
    }

    #[test]
    fn sink_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CliEventSink>();
    }
}
