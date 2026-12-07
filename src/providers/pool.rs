use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream;

use crate::core::context::BudgetProfile;
use crate::core::events::{AgentEvent, EventSink};
use crate::core::types::{ProviderError, ProviderErrorKind};
use crate::providers::{
    LlmProvider, ProviderCapabilities, ProviderRequest, ProviderStream, ReasoningDialect,
    StreamEvent,
};

const MAX_RATE_LIMIT_WAITS: usize = 3;
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderState {
    Healthy,
    CooldownUntil(Instant),
    Exhausted,
}

struct Entry {
    provider: Arc<dyn LlmProvider>,
    state: ProviderState,
}

struct PoolInner {
    entries: Mutex<Vec<Entry>>,
    sink: Mutex<Option<Arc<dyn EventSink>>>,
    active: AtomicUsize,
}

pub struct FallbackPool {
    inner: Arc<PoolInner>,
    capabilities: ProviderCapabilities,
}

impl FallbackPool {
    pub fn new(providers: Vec<Arc<dyn LlmProvider>>) -> Self {
        assert!(
            !providers.is_empty(),
            "FallbackPool needs at least one provider"
        );
        let mut capabilities = providers[0].capabilities().clone();
        for provider in &providers[1..] {
            let caps = provider.capabilities();
            capabilities.max_context_tokens =
                capabilities.max_context_tokens.min(caps.max_context_tokens);
            capabilities.rpm_limit = min_option(capabilities.rpm_limit, caps.rpm_limit);
            capabilities.tpm_limit = min_option(capabilities.tpm_limit, caps.tpm_limit);
            capabilities.supports_native_tools &= caps.supports_native_tools;
            capabilities.supports_prompt_cache &= caps.supports_prompt_cache;
            capabilities.supports_stream_options &= caps.supports_stream_options;
            capabilities.reasoning_dialect = ReasoningDialect::None;
        }
        let entries = providers
            .into_iter()
            .map(|provider| Entry {
                provider,
                state: ProviderState::Healthy,
            })
            .collect();
        Self {
            inner: Arc::new(PoolInner {
                entries: Mutex::new(entries),
                sink: Mutex::new(None),
                active: AtomicUsize::new(0),
            }),
            capabilities,
        }
    }

    pub fn attach_sink(&self, sink: Arc<dyn EventSink>) {
        *self.inner.sink.lock().expect("pool sink poisoned") = Some(sink);
    }

    pub fn provider_ids(&self) -> Vec<String> {
        self.inner
            .entries
            .lock()
            .expect("pool entries poisoned")
            .iter()
            .map(|entry| entry.provider.id().to_string())
            .collect()
    }

    pub fn active_id(&self) -> String {
        let entries = self.inner.entries.lock().expect("pool entries poisoned");
        let index = self.inner.active.load(Ordering::Relaxed) % entries.len();
        entries[index].provider.id().to_string()
    }

    pub fn provider_state(&self, id: &str) -> Option<ProviderState> {
        self.inner
            .entries
            .lock()
            .expect("pool entries poisoned")
            .iter()
            .find(|entry| entry.provider.id() == id)
            .map(|entry| entry.state)
    }
}

impl PoolInner {
    fn is_available(&self, index: usize) -> bool {
        let mut entries = self.entries.lock().expect("pool entries poisoned");
        match entries[index].state {
            ProviderState::Healthy => true,
            ProviderState::Exhausted => false,
            ProviderState::CooldownUntil(until) => {
                if Instant::now() >= until {
                    entries[index].state = ProviderState::Healthy;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn mark_failed(&self, index: usize, error: &ProviderError) {
        let cooldown = match error.kind {
            ProviderErrorKind::QuotaExhausted | ProviderErrorKind::AuthFailed => {
                ProviderState::Exhausted
            }
            ProviderErrorKind::RateLimited => ProviderState::CooldownUntil(
                Instant::now() + error.retry_after.unwrap_or(Duration::from_secs(30)),
            ),
            ProviderErrorKind::Overloaded => ProviderState::CooldownUntil(
                Instant::now() + error.retry_after.unwrap_or(Duration::from_secs(5)),
            ),
            ProviderErrorKind::TransportBroken => {
                ProviderState::CooldownUntil(Instant::now() + Duration::from_secs(2))
            }
            // Overflow is the caller's job: the mode loop rebuilds a smaller
            // packet instead of failing over with the same oversized one.
            ProviderErrorKind::InvalidRequest | ProviderErrorKind::ContextOverflow => return,
        };
        let mut entries = self.entries.lock().expect("pool entries poisoned");
        entries[index].state = cooldown;
    }

    fn cooldown_remaining(&self, index: usize) -> Duration {
        let entries = self.entries.lock().expect("pool entries poisoned");
        match entries[index].state {
            ProviderState::CooldownUntil(until) => until.saturating_duration_since(Instant::now()),
            _ => Duration::ZERO,
        }
    }

    fn clear_cooldown(&self, index: usize) {
        let mut entries = self.entries.lock().expect("pool entries poisoned");
        if matches!(entries[index].state, ProviderState::CooldownUntil(_)) {
            entries[index].state = ProviderState::Healthy;
        }
    }

    fn emit_switch(&self, from: &str, to: &str, reason: &str) {
        let sink = self.sink.lock().expect("pool sink poisoned").clone();
        if let Some(sink) = sink {
            sink.emit(AgentEvent::ProviderSwitched {
                from: from.to_string(),
                to: to.to_string(),
                reason: reason.to_string(),
            });
        }
    }
}

impl FallbackPool {
    fn wrap(
        &self,
        inner: ProviderStream,
        index: usize,
        req: ProviderRequest,
        max_failovers: usize,
    ) -> ProviderStream {
        struct Wrapped {
            inner: ProviderStream,
            index: usize,
            req: ProviderRequest,
            failovers: usize,
        }

        let pool = self.inner.clone();
        Box::pin(stream::unfold(
            Some(Wrapped {
                inner,
                index,
                req,
                failovers: 0,
            }),
            move |state| {
                let pool = pool.clone();
                async move {
                    let mut state = state?;
                    loop {
                        match state.inner.next().await {
                            None => return None,
                            Some(StreamEvent::Error(error)) => {
                                if !is_recoverable(&error) || state.failovers >= max_failovers {
                                    return Some((StreamEvent::Error(error), None));
                                }
                                pool.mark_failed(state.index, &error);
                                if !state.req.allow_failover_replay {
                                    pool.switch_without_replay(state.index, error.kind.as_str());
                                    return Some((StreamEvent::Error(error), None));
                                }
                                match pool.next_stream(state.index, &state.req, &error).await {
                                    Some((next, next_index)) => {
                                        state.inner = next;
                                        state.index = next_index;
                                        state.failovers += 1;
                                        continue;
                                    }
                                    None => return Some((StreamEvent::Error(error), None)),
                                }
                            }
                            Some(event) => return Some((event, Some(state))),
                        }
                    }
                }
            },
        ))
    }
}

impl PoolInner {
    fn switch_without_replay(&self, from: usize, reason: &str) -> bool {
        let count = self.entries.lock().expect("pool entries poisoned").len();
        let from_id = {
            let entries = self.entries.lock().expect("pool entries poisoned");
            entries[from % count].provider.id().to_string()
        };
        for offset in 1..count {
            let index = (from + offset) % count;
            if !self.is_available(index) {
                continue;
            }
            let to_id = {
                let entries = self.entries.lock().expect("pool entries poisoned");
                entries[index].provider.id().to_string()
            };
            self.active.store(index, Ordering::Relaxed);
            self.emit_switch(&from_id, &to_id, reason);
            return true;
        }
        false
    }

    async fn next_stream(
        &self,
        from: usize,
        req: &ProviderRequest,
        error: &ProviderError,
    ) -> Option<(ProviderStream, usize)> {
        let count = self.entries.lock().expect("pool entries poisoned").len();
        let from_id = {
            let entries = self.entries.lock().expect("pool entries poisoned");
            entries[from % count].provider.id().to_string()
        };
        for offset in 1..=count {
            let index = (from + offset) % count;
            if !self.is_available(index) {
                continue;
            }
            let provider = {
                let entries = self.entries.lock().expect("pool entries poisoned");
                entries[index].provider.clone()
            };
            match provider.stream(req.clone()).await {
                Ok(stream) => {
                    self.active.store(index, Ordering::Relaxed);
                    self.emit_switch(&from_id, provider.id(), error.kind.as_str());
                    return Some((stream, index));
                }
                Err(next_error) => {
                    if !is_recoverable(&next_error) {
                        return None;
                    }
                    self.mark_failed(index, &next_error);
                }
            }
        }
        None
    }
}

#[async_trait::async_trait]
impl LlmProvider for FallbackPool {
    fn id(&self) -> &str {
        "fallback-pool"
    }

    fn active_id(&self) -> String {
        FallbackPool::active_id(self)
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    fn budget_hint(&self) -> Option<BudgetProfile> {
        let provider = {
            let entries = self.inner.entries.lock().expect("pool entries poisoned");
            let index = self.inner.active.load(Ordering::Relaxed) % entries.len();
            entries[index].provider.clone()
        };
        provider.budget_hint()
    }

    fn is_local(&self) -> bool {
        let provider = {
            let entries = self.inner.entries.lock().expect("pool entries poisoned");
            let index = self.inner.active.load(Ordering::Relaxed) % entries.len();
            entries[index].provider.clone()
        };
        provider.is_local()
    }

    fn active_model(&self) -> Option<String> {
        let provider = {
            let entries = self.inner.entries.lock().expect("pool entries poisoned");
            let index = self.inner.active.load(Ordering::Relaxed) % entries.len();
            entries[index].provider.clone()
        };
        provider.active_model()
    }

    async fn stream(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        let mut rate_limit_waits = 0usize;
        loop {
            let count = {
                let entries = self.inner.entries.lock().expect("pool entries poisoned");
                entries.len()
            };
            let start = self.inner.active.load(Ordering::Relaxed) % count;
            let mut last_error: Option<ProviderError> = None;
            let mut available = 0usize;
            let mut last_index = start;

            for offset in 0..count {
                let index = (start + offset) % count;
                if !self.inner.is_available(index) {
                    continue;
                }
                available += 1;
                last_index = index;
                let provider = {
                    let entries = self.inner.entries.lock().expect("pool entries poisoned");
                    entries[index].provider.clone()
                };
                if !req.allow_failover_replay && index != start {
                    let from_id = {
                        let entries = self.inner.entries.lock().expect("pool entries poisoned");
                        entries[start % count].provider.id().to_string()
                    };
                    let reason = last_error
                        .as_ref()
                        .map(|error| error.kind.as_str())
                        .unwrap_or("unavailable");
                    self.inner.active.store(index, Ordering::Relaxed);
                    self.inner.emit_switch(&from_id, provider.id(), reason);
                    return Err(last_error.unwrap_or_else(|| {
                        ProviderError::new(
                            ProviderErrorKind::Overloaded,
                            "provider switched before request; rebuild epoch",
                        )
                    }));
                }
                match provider.stream(req.clone()).await {
                    Ok(stream) => {
                        let previous = self.inner.active.swap(index, Ordering::Relaxed);
                        if previous != index {
                            let from_id = {
                                let entries =
                                    self.inner.entries.lock().expect("pool entries poisoned");
                                entries[previous % count].provider.id().to_string()
                            };
                            let reason = last_error
                                .as_ref()
                                .map(|error| error.kind.as_str())
                                .unwrap_or("unavailable");
                            self.inner.emit_switch(&from_id, provider.id(), reason);
                        }
                        return Ok(self.wrap(stream, index, req, count.saturating_sub(1)));
                    }
                    Err(error) => {
                        if !is_recoverable(&error) {
                            return Err(error);
                        }
                        self.inner.mark_failed(index, &error);
                        last_error = Some(error);
                    }
                }
            }

            let error = last_error.unwrap_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::TransportBroken,
                    "no healthy providers left in the fallback pool",
                )
            });
            let transient = matches!(
                error.kind,
                ProviderErrorKind::RateLimited | ProviderErrorKind::Overloaded
            );
            if transient && available <= 1 && rate_limit_waits < MAX_RATE_LIMIT_WAITS {
                rate_limit_waits += 1;
                let wait = self
                    .inner
                    .cooldown_remaining(last_index)
                    .min(MAX_RATE_LIMIT_WAIT);
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                self.inner.clear_cooldown(last_index);
                continue;
            }
            return Err(error);
        }
    }
}

#[derive(Debug, Default)]
pub struct SwitchLog {
    switches: Mutex<Vec<SwitchRecord>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchRecord {
    pub from: String,
    pub to: String,
    pub reason: String,
}

impl SwitchLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take(&self) -> Vec<SwitchRecord> {
        std::mem::take(&mut *self.switches.lock().expect("switch log poisoned"))
    }

    pub fn total(&self) -> usize {
        self.switches.lock().expect("switch log poisoned").len()
    }
}

impl EventSink for SwitchLog {
    fn emit(&self, event: AgentEvent) {
        if let AgentEvent::ProviderSwitched { from, to, reason } = event {
            self.switches
                .lock()
                .expect("switch log poisoned")
                .push(SwitchRecord { from, to, reason });
        }
    }
}

fn is_recoverable(error: &ProviderError) -> bool {
    matches!(
        error.kind,
        ProviderErrorKind::RateLimited
            | ProviderErrorKind::QuotaExhausted
            | ProviderErrorKind::Overloaded
            | ProviderErrorKind::TransportBroken
            | ProviderErrorKind::AuthFailed
    )
}

fn min_option(left: Option<u32>, right: Option<u32>) -> Option<u32> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::core::types::{ContentBlock, Message, Role, StopReason};

    struct FakeProvider {
        id: String,
        actions: Mutex<VecDeque<Result<(), ProviderError>>>,
    }

    impl FakeProvider {
        fn new(id: &str, actions: Vec<ProviderError>) -> Self {
            Self {
                id: id.to_string(),
                actions: Mutex::new(actions.into_iter().map(Err).collect()),
            }
        }

        fn healthy(id: &str) -> Self {
            Self {
                id: id.to_string(),
                actions: Mutex::new(VecDeque::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for FakeProvider {
        fn id(&self) -> &str {
            &self.id
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            static CAPS: ProviderCapabilities = ProviderCapabilities {
                max_context_tokens: 1_000,
                rpm_limit: None,
                tpm_limit: None,
                is_local: false,
                supports_native_tools: true,
                supports_prompt_cache: true,
                reasoning_dialect: ReasoningDialect::None,
                supports_stream_options: true,
            };
            &CAPS
        }

        async fn stream(&self, _req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
            if let Some(action) = self.actions.lock().unwrap().pop_front() {
                return action.map(|_| unreachable!());
            }
            let message = Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: self.id.clone(),
                }],
                tool_calls: None,
            };
            Ok(Box::pin(stream::iter(vec![StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                message,
            }])))
        }
    }

    #[derive(Default)]
    struct Sink {
        switched: Mutex<Vec<(String, String)>>,
    }

    impl EventSink for Sink {
        fn emit(&self, event: AgentEvent) {
            if let AgentEvent::ProviderSwitched { from, to, .. } = event {
                self.switched.lock().unwrap().push((from, to));
            }
        }
    }

    fn request() -> ProviderRequest {
        ProviderRequest::new("m", "", vec![])
    }

    #[tokio::test]
    async fn rate_limited_primary_switches_to_backup_and_emits_event() {
        let primary = Arc::new(FakeProvider::new(
            "primary",
            vec![ProviderError::new(ProviderErrorKind::RateLimited, "429")],
        ));
        let backup = Arc::new(FakeProvider::healthy("backup"));
        let pool = FallbackPool::new(vec![primary, backup]);
        let sink = Arc::new(Sink::default());
        let sink_dyn: Arc<dyn EventSink> = sink.clone();
        pool.attach_sink(sink_dyn);

        let mut events = pool.stream(request()).await.expect("backup answers");
        while events.next().await.is_some() {}

        assert_eq!(
            sink.switched.lock().unwrap().clone(),
            vec![("primary".to_string(), "backup".to_string())]
        );
        assert!(matches!(
            pool.provider_state("primary"),
            Some(ProviderState::CooldownUntil(_))
        ));
        assert_eq!(pool.active_id(), "backup");
    }

    #[tokio::test]
    async fn quota_exhausted_primary_is_never_retried() {
        let primary = Arc::new(FakeProvider::new(
            "primary",
            vec![ProviderError::new(
                ProviderErrorKind::QuotaExhausted,
                "per-day",
            )],
        ));
        let backup = Arc::new(FakeProvider::healthy("backup"));
        let pool = FallbackPool::new(vec![primary, backup]);

        let _ = pool.stream(request()).await.expect("first call falls back");
        assert_eq!(
            pool.provider_state("primary"),
            Some(ProviderState::Exhausted)
        );
        let calls = pool.inner.entries.lock().unwrap()[0]
            .provider
            .id()
            .to_string();
        assert_eq!(calls, "primary");
        let _ = pool.stream(request()).await.expect("backup answers again");
        assert_eq!(pool.active_id(), "backup");
    }

    #[tokio::test]
    async fn switch_log_reports_failover_and_active_id_follows() {
        let primary = Arc::new(FakeProvider::new(
            "primary",
            vec![ProviderError::new(ProviderErrorKind::RateLimited, "429")],
        ));
        let backup = Arc::new(FakeProvider::healthy("backup"));
        let pool = FallbackPool::new(vec![primary, backup]);
        assert_eq!(pool.active_id(), "primary");
        let log = Arc::new(SwitchLog::new());
        let log_dyn: Arc<dyn EventSink> = log.clone();
        pool.attach_sink(log_dyn);

        let mut events = pool.stream(request()).await.expect("backup answers");
        while events.next().await.is_some() {}

        assert_eq!(pool.active_id(), "backup");
        let switch = log.take();
        assert_eq!(switch.len(), 1);
        assert_eq!(switch[0].from, "primary");
        assert_eq!(switch[0].to, "backup");
        assert!(log.take().is_empty(), "journal is drained on take");
    }

    #[tokio::test]
    async fn single_provider_waits_out_rate_limit_and_finishes_the_step() {
        let mut error = ProviderError::new(ProviderErrorKind::RateLimited, "429 rpm");
        error.retry_after = Some(Duration::from_millis(50));
        let only = Arc::new(FakeProvider::new("only", vec![error]));
        let pool = FallbackPool::new(vec![only]);

        let started = Instant::now();
        let mut events = pool
            .stream(request())
            .await
            .expect("solo provider is retried after the cooldown");
        while events.next().await.is_some() {}
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_millis(40),
            "the pool must actually wait out retry_after, took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "wait was too long: {elapsed:?}"
        );
        assert_eq!(pool.provider_state("only"), Some(ProviderState::Healthy));
    }

    #[tokio::test]
    async fn single_provider_never_waits_for_quota_exhausted() {
        let only = Arc::new(FakeProvider::new(
            "only",
            vec![ProviderError::new(
                ProviderErrorKind::QuotaExhausted,
                "per-day",
            )],
        ));
        let pool = FallbackPool::new(vec![only]);

        let started = Instant::now();
        assert!(pool.stream(request()).await.is_err());
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "per-day quota must fail fast, took {elapsed:?}"
        );
        assert_eq!(pool.provider_state("only"), Some(ProviderState::Exhausted));
    }

    #[tokio::test]
    async fn two_providers_fail_over_without_waiting() {
        let mut error = ProviderError::new(ProviderErrorKind::RateLimited, "429 rpm");
        error.retry_after = Some(Duration::from_secs(20));
        let primary = Arc::new(FakeProvider::new("primary", vec![error]));
        let backup = Arc::new(FakeProvider::healthy("backup"));
        let pool = FallbackPool::new(vec![primary, backup]);

        let started = Instant::now();
        let mut events = pool.stream(request()).await.expect("backup answers");
        while events.next().await.is_some() {}
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "failover must be instant, took {:?}",
            started.elapsed()
        );
        assert_eq!(pool.active_id(), "backup");
    }

    #[tokio::test]
    async fn empty_pool_stream_errors_when_all_exhausted() {
        let only = Arc::new(FakeProvider::new(
            "only",
            vec![ProviderError::new(ProviderErrorKind::AuthFailed, "401")],
        ));
        let pool = FallbackPool::new(vec![only]);
        assert!(pool.stream(request()).await.is_err());
        assert_eq!(pool.provider_state("only"), Some(ProviderState::Exhausted));
    }
}
