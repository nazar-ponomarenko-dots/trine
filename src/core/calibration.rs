//! Calibrate the token estimator against actual provider usage. Provider
//! tokenizers differ from the simple `len / 4` heuristic; tracking an EMA of
//! actual/estimated prompt tokens keeps compaction triggers honest.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverheadCalibrator {
    factor: f32,
    samples: u64,
}

pub const MIN_FACTOR: f32 = 0.5;
pub const MAX_FACTOR: f32 = 4.0;
const EMA_WEIGHT: f32 = 0.25;

impl Default for OverheadCalibrator {
    fn default() -> Self {
        Self::new()
    }
}

impl OverheadCalibrator {
    pub fn new() -> Self {
        Self {
            factor: 1.0,
            samples: 0,
        }
    }

    pub fn factor(&self) -> f32 {
        self.factor
    }

    pub fn samples(&self) -> u64 {
        self.samples
    }

    /// Feed one completed request's estimated token count and the actual
    /// prompt tokens reported by the provider. Returns the new factor.
    pub fn observe(&mut self, estimated_tokens: usize, actual_input_tokens: u64) -> f32 {
        if estimated_tokens == 0 || actual_input_tokens == 0 {
            return self.factor;
        }
        let observed = actual_input_tokens as f32 / estimated_tokens as f32;
        let clamped = observed.clamp(MIN_FACTOR, MAX_FACTOR);
        self.factor = if self.samples == 0 {
            clamped
        } else {
            self.factor + (clamped - self.factor) * EMA_WEIGHT
        };
        self.factor = self.factor.clamp(MIN_FACTOR, MAX_FACTOR);
        self.samples += 1;
        self.factor
    }

    /// Apply the calibrated factor to an estimated token count.
    pub fn adjust(&self, estimated_tokens: usize) -> usize {
        ((estimated_tokens as f32) * self.factor).round().max(0.0) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrator_tracks_actual_overhead_and_clamps() {
        let mut calibrator = OverheadCalibrator::new();
        assert_eq!(calibrator.adjust(1_000), 1_000);
        // Actual prompt is 2× the estimate on the first sample.
        assert_eq!(calibrator.observe(1_000, 2_000), 2.0);
        assert_eq!(calibrator.adjust(1_000), 2_000);
        // EMA moves toward the next observation (estimate 1k, actual 1k).
        let factor = calibrator.observe(1_000, 1_000);
        assert!(factor < 2.0 && factor > 1.0, "{factor}");
        // Zero observations are ignored.
        let before = calibrator;
        assert_eq!(calibrator.observe(0, 1_000), before.factor());
        assert_eq!(calibrator.observe(1_000, 0), before.factor());
        // Extreme observations clamp to the allowed range.
        for _ in 0..100 {
            calibrator.observe(1_000, 100_000);
        }
        assert!(
            (calibrator.factor() - MAX_FACTOR).abs() < 0.01,
            "{}",
            calibrator.factor()
        );
        for _ in 0..100 {
            calibrator.observe(1_000, 1);
        }
        assert!(
            (calibrator.factor() - MIN_FACTOR).abs() < 0.01,
            "{}",
            calibrator.factor()
        );
    }
}
