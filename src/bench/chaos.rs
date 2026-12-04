use std::sync::Mutex;

use crate::core::context::BudgetProfile;
use crate::core::types::{ProviderError, ProviderErrorKind};
use crate::providers::{LlmProvider, ProviderCapabilities, ProviderRequest, ProviderStream};

pub struct ChaosProvider<P> {
    inner: P,
    chaos_rate: f64,
    rng_state: Mutex<u64>,
}

impl<P> ChaosProvider<P> {
    pub fn new(inner: P, chaos_rate: f64, seed: u64) -> Self {
        let state = if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        };
        Self {
            inner,
            chaos_rate: chaos_rate.clamp(0.0, 0.5),
            rng_state: Mutex::new(state),
        }
    }

    fn next_unit_f64(&self) -> (f64, u64) {
        let mut x = self.rng_state.lock().unwrap_or_else(|e| e.into_inner());
        *x ^= *x >> 12;
        *x ^= *x << 25;
        *x ^= *x >> 27;
        let out = x.wrapping_mul(0x2545_f491_4f6c_dd1d);
        let unit = (out >> 11) as f64 / ((1u64 << 53) as f64);
        (unit, out)
    }
}

#[async_trait::async_trait]
impl<P: LlmProvider> LlmProvider for ChaosProvider<P> {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn active_id(&self) -> String {
        self.inner.active_id()
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        self.inner.capabilities()
    }

    fn budget_hint(&self) -> Option<BudgetProfile> {
        self.inner.budget_hint()
    }

    async fn stream(&self, req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        if self.chaos_rate > 0.0 {
            let (sample, raw) = self.next_unit_f64();
            if sample < self.chaos_rate {
                let kind = match raw % 3 {
                    0 => ProviderErrorKind::RateLimited,
                    1 => ProviderErrorKind::Overloaded,
                    _ => ProviderErrorKind::TransportBroken,
                };
                return Err(ProviderError::new(
                    kind,
                    format!("chaos injection ({:.0}%)", self.chaos_rate * 100.0),
                ));
            }
        }
        self.inner.stream(req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::{ContentBlock, Message, Role, StopReason};
    use crate::providers::StreamEvent;
    use futures_util::stream;

    struct OkProvider(ProviderCapabilities);

    #[async_trait::async_trait]
    impl LlmProvider for OkProvider {
        fn id(&self) -> &str {
            "ok"
        }

        fn capabilities(&self) -> &ProviderCapabilities {
            &self.0
        }

        async fn stream(&self, _req: ProviderRequest) -> Result<ProviderStream, ProviderError> {
            Ok(Box::pin(stream::iter(vec![StreamEvent::Done {
                stop_reason: StopReason::EndTurn,
                message: Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "ok".to_string(),
                    }],
                    tool_calls: None,
                },
            }])))
        }
    }

    #[tokio::test]
    async fn chaos_provider_zero_rate_never_fails() {
        let p = ChaosProvider::new(OkProvider(ProviderCapabilities::default()), 0.0, 42);
        for _ in 0..20 {
            let req = ProviderRequest::new("m", "sys", vec![]);
            assert!(p.stream(req).await.is_ok());
        }
    }

    #[tokio::test]
    async fn chaos_provider_is_deterministic_for_fixed_seed() {
        let p1 = ChaosProvider::new(OkProvider(ProviderCapabilities::default()), 0.3, 12345);
        let p2 = ChaosProvider::new(OkProvider(ProviderCapabilities::default()), 0.3, 12345);
        let mut outcomes1 = Vec::new();
        let mut outcomes2 = Vec::new();
        for _ in 0..30 {
            outcomes1.push(
                p1.stream(ProviderRequest::new("m", "sys", vec![]))
                    .await
                    .is_err(),
            );
            outcomes2.push(
                p2.stream(ProviderRequest::new("m", "sys", vec![]))
                    .await
                    .is_err(),
            );
        }
        assert_eq!(outcomes1, outcomes2);
        let failures = outcomes1.iter().filter(|&&e| e).count();
        assert!(failures > 0 && failures < 30, "failures={failures}");
    }
}
