use std::time::Duration;

use crate::core::types::WatchdogKind;

/// Two independent stream watchdogs:
/// - `idle`: no chunk/bytes at all for `idle_timeout` (dead/silent transport)
/// - `no_progress`: bytes keep arriving (e.g. SSE comments/pings/empty data)
///   but no model output/tool/finish progress for `progress_timeout` (twice
///   the idle timeout).
///
/// Adapters call `progress()` only when they parse meaningful model output,
/// never on keepalive frames.
#[derive(Debug, Clone, Copy)]
pub struct StreamWatchdog {
    idle_timeout: Duration,
    progress_timeout: Duration,
    last_progress: tokio::time::Instant,
}

impl StreamWatchdog {
    pub fn new(idle_timeout: Duration) -> Self {
        let idle = idle_timeout.max(Duration::from_millis(1));
        let progress = idle.saturating_mul(2).max(idle);
        Self {
            idle_timeout: idle,
            progress_timeout: progress,
            last_progress: tokio::time::Instant::now(),
        }
    }

    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    pub fn progress_timeout(&self) -> Duration {
        self.progress_timeout
    }

    pub fn progress(&mut self) {
        self.last_progress = tokio::time::Instant::now();
    }

    pub fn remaining_progress(&self) -> Duration {
        self.progress_timeout
            .saturating_sub(self.last_progress.elapsed())
    }

    pub fn kind_for_timeout(&self, idle_elapsed: bool) -> WatchdogKind {
        if idle_elapsed {
            WatchdogKind::Idle
        } else {
            WatchdogKind::NoProgress
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_resets_progress_budget() {
        let mut watchdog = StreamWatchdog::new(Duration::from_millis(50));
        assert_eq!(watchdog.idle_timeout(), Duration::from_millis(50));
        assert_eq!(watchdog.progress_timeout(), Duration::from_millis(100));
        let before = watchdog.remaining_progress();
        assert!(before <= Duration::from_millis(100));
        watchdog.progress();
        assert!(watchdog.remaining_progress() >= Duration::from_millis(90));
    }

    #[test]
    fn kind_classifies_idle_vs_no_progress() {
        let watchdog = StreamWatchdog::new(Duration::from_millis(10));
        assert_eq!(watchdog.kind_for_timeout(true), WatchdogKind::Idle);
        assert_eq!(watchdog.kind_for_timeout(false), WatchdogKind::NoProgress);
    }
}
