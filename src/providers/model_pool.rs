use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream;

use crate::core::events::{AgentEvent, EventSink};
use crate::core::types::{ProviderError, ProviderErrorKind};
use crate::providers::{
    LlmProvider, ProviderCapabilities, ProviderRequest, ProviderStream, StreamEvent,
};

use super::pool::ProviderState;

pub struct ModelPool {
    inner: Arc<ModelPoolInner>,
    capabilities: ProviderCapabilities,
}

struct ModelPoolInner {
    base: Arc<dyn LlmProvider>,
    models: Vec<String>,
    states: Mutex<Vec<ProviderState>>,
    sink: Mutex<Option<Arc<dyn EventSink>>>,
    active: AtomicUsize,
}

impl ModelPool {
    pub fn new(base: Arc<dyn LlmProvider>, models: Vec<String>) -> Self {
        assert!(!models.is_empty(), "ModelPool needs at least one model");
        let states = vec![ProviderState::Healthy; models.len()];
        let capabilities = base.capabilities().clone();
        Self {
            inner: Arc::new(ModelPoolInner {
                base,
                models,
                states: Mutex::new(states),
                sink: Mutex::new(None),
                active: AtomicUsize::new(0),
            }),
            capabilities,
        }
    }

    pub fn attach_sink(&self, sink: Arc<dyn EventSink>) {
        *self.inner.sink.lock().expect("model pool sink poisoned") = Some(sink);
    }

    pub fn models(&self) -> Vec<String> {
        self.inner.models.clone()
    }

    pub fn active_model(&self) -> String {
        let models = &self.inner.models;
        let index = self.inner.active.load(Ordering::Relaxed) % models.len();
        models[index].clone()
    }

    fn wrap(
        &self,
        inner_stream: ProviderStream,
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
                inner: inner_stream,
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

impl ModelPoolInner {
    fn is_available(&self, index: usize) -> bool {
        let mut states = self.states.lock().expect("model pool states poisoned");
        match states[index] {
            ProviderState::Healthy => true,
            ProviderState::Exhausted => false,
            ProviderState::CooldownUntil(until) => {
                if Instant::now() >= until {
                    states[index] = ProviderState::Healthy;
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
        let mut states = self.states.lock().expect("model pool states poisoned");
        states[index] = cooldown;
    }

    fn emit_switch(&self, from: &str, to: &str, reason: &str) {
        let sink = self.sink.lock().expect("model pool sink poisoned").clone();
        if let Some(sink) = sink {
            sink.emit(AgentEvent::ProviderSwitched {
                from: from.to_string(),
                to: to.to_string(),
                reason: reason.to_string(),
            });
        }
    }

    fn switch_without_replay(&self, from: usize, reason: &str) {
        let count = self.models.len();
        let from_id = self.models[from % count].clone();
        for offset in 1..count {
            let index = (from + offset) % count;
            if !self.is_available(index) {
                continue;
            }
            let to_id = self.models[index].clone();
            self.active.store(index, Ordering::Relaxed);
            self.emit_switch(&from_id, &to_id, reason);
            return;
        }
    }

    async fn next_stream(
        &self,
        from: usize,
        req: &ProviderRequest,
        error: &ProviderError,
    ) -> Option<(ProviderStream, usize)> {
        let count = self.models.len();
        let from_id = self.models[from % count].clone();
        for offset in 1..=count {
            let index = (from + offset) % count;
            if !self.is_available(index) {
                continue;
            }
            let model = self.models[index].clone();
            let mut req2 = req.clone();
            req2.model = model;
            match self.base.stream(req2).await {
                Ok(stream) => {
                    self.active.store(index, Ordering::Relaxed);
                    self.emit_switch(&from_id, &self.models[index], error.kind.as_str());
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
impl LlmProvider for ModelPool {
    fn id(&self) -> &str {
        self.inner.base.id()
    }

    fn active_id(&self) -> String {
        self.active_model()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    fn budget_hint(&self) -> Option<crate::core::context::BudgetProfile> {
        self.inner.base.budget_hint()
    }

    fn is_local(&self) -> bool {
        self.inner.base.is_local()
    }

    fn active_model(&self) -> Option<String> {
        Some(self.active_model())
    }

    async fn stream(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        // Recover to preferred model if it is available again.
        let current = self.inner.active.load(Ordering::Relaxed);
        if current != 0 && self.inner.is_available(0) {
            self.inner.active.store(0, Ordering::Relaxed);
            let from = self.inner.models[current % self.inner.models.len()].clone();
            let to = self.inner.models[0].clone();
            self.inner.emit_switch(&from, &to, "recovered");
        }

        let count = self.inner.models.len();
        let start = self.inner.active.load(Ordering::Relaxed) % count;
        let mut last_error: Option<ProviderError> = None;

        for offset in 0..count {
            let index = (start + offset) % count;
            if !self.inner.is_available(index) {
                continue;
            }
            let model = self.inner.models[index].clone();
            let mut req2 = req.clone();
            req2.model = model;
            match self.inner.base.stream(req2).await {
                Ok(stream) => {
                    let prev = self.inner.active.swap(index, Ordering::Relaxed);
                    if prev != index {
                        let from_model = self.inner.models[prev % count].clone();
                        let to_model = self.inner.models[index].clone();
                        let reason = last_error
                            .as_ref()
                            .map(|e| e.kind.as_str())
                            .unwrap_or("unavailable");
                        self.inner.emit_switch(&from_model, &to_model, reason);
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

        Err(last_error.unwrap_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::TransportBroken,
                "no healthy models left in the model pool",
            )
        }))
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
