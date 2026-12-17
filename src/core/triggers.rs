//! Compaction trigger classification and a small deterministic circuit
//! breaker: three consecutive compaction failures open the circuit, a
//! cooldown later it half-opens for one trial attempt.

use crate::core::types::{ProviderError, ProviderErrorKind, is_context_overflow_text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionTrigger {
    /// Request estimated to exceed the epoch/packet budget.
    PreRequestBudget,
    /// Provider rejected a request with a context-overflow error.
    ContextOverflow,
    /// Provider switched, so the old dialogue/signatures must be dropped.
    ProviderSwitch,
    /// Explicit handoff / manual compaction.
    Manual,
}

impl CompactionTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            CompactionTrigger::PreRequestBudget => "pre_request_budget",
            CompactionTrigger::ContextOverflow => "context_overflow",
            CompactionTrigger::ProviderSwitch => "provider_switch",
            CompactionTrigger::Manual => "manual",
        }
    }
}

pub fn pre_request_trigger(
    used_tokens: usize,
    threshold_tokens: usize,
) -> Option<CompactionTrigger> {
    (threshold_tokens > 0 && used_tokens >= threshold_tokens)
        .then_some(CompactionTrigger::PreRequestBudget)
}

pub fn is_context_overflow(error: &ProviderError) -> bool {
    matches!(error.kind, ProviderErrorKind::ContextOverflow)
        || is_context_overflow_text(&error.message)
}

pub fn overflow_trigger(error: &ProviderError) -> Option<CompactionTrigger> {
    is_context_overflow(error).then_some(CompactionTrigger::ContextOverflow)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    Closed,
    Open { cooldown_remaining: u32 },
    HalfOpen,
}

#[derive(Debug, Clone)]
pub struct CompactionCircuitBreaker {
    failure_threshold: usize,
    cooldown_steps: u32,
    consecutive_failures: usize,
    cooldown_remaining: u32,
    half_open_trial_in_flight: bool,
    total_failures: usize,
    total_trips: usize,
}

impl CompactionCircuitBreaker {
    pub fn new(failure_threshold: usize, cooldown_steps: u32) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            cooldown_steps,
            consecutive_failures: 0,
            cooldown_remaining: 0,
            half_open_trial_in_flight: false,
            total_failures: 0,
            total_trips: 0,
        }
    }

    pub fn state(&self) -> CircuitState {
        if self.consecutive_failures < self.failure_threshold {
            CircuitState::Closed
        } else if self.cooldown_remaining > 0 {
            CircuitState::Open {
                cooldown_remaining: self.cooldown_remaining,
            }
        } else {
            CircuitState::HalfOpen
        }
    }

    /// Returns whether a compaction attempt is allowed right now. Open
    /// circuits burn one cooldown step per check; when the cooldown expires
    /// the circuit half-opens and allows exactly one trial attempt.
    pub fn allows_attempt(&mut self) -> bool {
        if self.consecutive_failures < self.failure_threshold {
            return true;
        }
        if self.cooldown_remaining > 0 {
            self.cooldown_remaining -= 1;
            return false;
        }
        if self.half_open_trial_in_flight {
            return false;
        }
        self.half_open_trial_in_flight = true;
        true
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.cooldown_remaining = 0;
        self.half_open_trial_in_flight = false;
    }

    pub fn record_failure(&mut self) {
        self.consecutive_failures += 1;
        self.total_failures += 1;
        self.half_open_trial_in_flight = false;
        if self.consecutive_failures >= self.failure_threshold {
            self.cooldown_remaining = self.cooldown_steps;
            self.total_trips += 1;
        }
    }

    pub fn consecutive_failures(&self) -> usize {
        self.consecutive_failures
    }

    pub fn total_failures(&self) -> usize {
        self.total_failures
    }

    pub fn total_trips(&self) -> usize {
        self.total_trips
    }
}

impl Default for CompactionCircuitBreaker {
    fn default() -> Self {
        Self::new(3, 3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers_classify_budget_overflow_and_provider_switch() {
        assert_eq!(pre_request_trigger(900, 1_000), None);
        assert_eq!(
            pre_request_trigger(1_000, 1_000),
            Some(CompactionTrigger::PreRequestBudget)
        );
        let overflow = ProviderError::new(ProviderErrorKind::ContextOverflow, "too big");
        assert_eq!(
            overflow_trigger(&overflow),
            Some(CompactionTrigger::ContextOverflow)
        );
        let text_only = ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "maximum context length exceeded",
        );
        assert_eq!(
            overflow_trigger(&text_only),
            Some(CompactionTrigger::ContextOverflow)
        );
        assert_eq!(
            overflow_trigger(&ProviderError::new(ProviderErrorKind::RateLimited, "429")),
            None
        );
        assert_eq!(
            CompactionTrigger::ProviderSwitch.as_str(),
            "provider_switch"
        );
    }

    #[test]
    fn circuit_breaker_opens_after_three_failures_then_half_opens() {
        let mut breaker = CompactionCircuitBreaker::new(3, 2);
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert!(breaker.allows_attempt());
        breaker.record_failure();
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Closed);
        breaker.record_failure();
        assert_eq!(
            breaker.state(),
            CircuitState::Open {
                cooldown_remaining: 2
            }
        );
        assert_eq!(breaker.total_trips(), 1);
        assert!(!breaker.allows_attempt());
        assert!(!breaker.allows_attempt());
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        // One half-open trial is allowed, a second concurrent check is not.
        assert!(breaker.allows_attempt());
        assert!(!breaker.allows_attempt());
        breaker.record_failure();
        assert_eq!(
            breaker.state(),
            CircuitState::Open {
                cooldown_remaining: 2
            }
        );
        assert_eq!(breaker.total_trips(), 2);
        // After cooldown the half-open trial succeeds and closes the circuit.
        assert!(!breaker.allows_attempt());
        assert!(!breaker.allows_attempt());
        assert!(breaker.allows_attempt());
        breaker.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert!(breaker.allows_attempt());
    }
}
