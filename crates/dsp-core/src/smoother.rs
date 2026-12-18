use crate::denormal::flush_denormal;

/// Per-sample linear parameter ramp.
///
/// A new target is reached in exactly `ramp_samples` calls to [`next`](LinearSmoother::next),
/// after which the value equals the target bit-exactly. Retargeting mid-ramp starts a new ramp
/// from the current value, so the output is always continuous.
#[derive(Debug, Clone)]
pub struct LinearSmoother {
    current: f32,
    target: f32,
    step: f32,
    remaining: u32,
    ramp_samples: u32,
}

impl LinearSmoother {
    /// Create a smoother sitting at `value` with a ramp of one sample (instant) until
    /// [`set_ramp`](LinearSmoother::set_ramp) is called.
    pub fn new(value: f32) -> Self {
        let value = flush_denormal(value);
        Self {
            current: value,
            target: value,
            step: 0.0,
            remaining: 0,
            ramp_samples: 1,
        }
    }

    /// Set the ramp length from a duration. Call from `prepare`.
    pub fn set_ramp(&mut self, sample_rate: u32, ramp_ms: f32) {
        let samples = (sample_rate as f32 * ramp_ms / 1000.0).round();
        self.ramp_samples = (samples as u32).max(1);
    }

    /// Ramp length in samples.
    pub fn ramp_samples(&self) -> u32 {
        self.ramp_samples
    }

    /// Start ramping towards `target` from the current value. Non-finite targets are ignored.
    pub fn set_target(&mut self, target: f32) {
        if !target.is_finite() {
            return;
        }
        let target = flush_denormal(target);
        if target == self.target {
            return;
        }
        self.target = target;
        self.remaining = self.ramp_samples;
        self.step = (target - self.current) / self.ramp_samples as f32;
    }

    /// Jump to `value` immediately (no ramp). Non-finite values are ignored.
    pub fn set_immediate(&mut self, value: f32) {
        if !value.is_finite() {
            return;
        }
        let value = flush_denormal(value);
        self.current = value;
        self.target = value;
        self.step = 0.0;
        self.remaining = 0;
    }

    /// Current value, without advancing.
    pub fn current(&self) -> f32 {
        self.current
    }

    /// Target value.
    pub fn target(&self) -> f32 {
        self.target
    }

    /// True while a ramp is in progress.
    pub fn is_smoothing(&self) -> bool {
        self.remaining > 0
    }

    /// Advance one sample and return the new value.
    #[inline(always)]
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> f32 {
        if self.remaining > 0 {
            self.remaining -= 1;
            self.current = if self.remaining == 0 {
                self.target
            } else {
                flush_denormal(self.current + self.step)
            };
        }
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaches_target_exactly_after_ramp() {
        let mut s = LinearSmoother::new(1.0);
        s.set_ramp(48_000, 1.0);
        assert_eq!(s.ramp_samples(), 48);
        s.set_target(0.25);
        let mut prev = 1.0;
        for _ in 0..47 {
            let v = s.next();
            assert!(v < prev && v > 0.25);
            prev = v;
        }
        assert_eq!(s.next(), 0.25);
        assert!(!s.is_smoothing());
        assert_eq!(s.next(), 0.25);
    }

    #[test]
    fn ignores_non_finite_and_never_holds_subnormals() {
        let mut s = LinearSmoother::new(0.5);
        s.set_ramp(48_000, 1.0);
        s.set_target(f32::NAN);
        s.set_target(f32::INFINITY);
        s.set_immediate(f32::NAN);
        assert!(!s.is_smoothing());
        assert_eq!(s.next(), 0.5);

        let sub = f32::MIN_POSITIVE / 2.0;
        assert_eq!(LinearSmoother::new(sub).current(), 0.0);
        s.set_immediate(sub);
        assert_eq!(s.current(), 0.0);
        s.set_target(sub);
        for _ in 0..48 {
            assert!(!s.next().is_subnormal());
        }
        s.set_immediate(1.0);
        s.set_target(sub);
        for _ in 0..48 {
            assert!(!s.next().is_subnormal());
        }
        assert_eq!(s.current(), 0.0);
    }

    #[test]
    fn retarget_mid_ramp_is_continuous() {
        let mut s = LinearSmoother::new(0.0);
        s.set_ramp(48_000, 1.0);
        s.set_target(1.0);
        for _ in 0..24 {
            s.next();
        }
        let mid = s.current();
        s.set_target(0.0);
        let v = s.next();
        assert!((v - mid).abs() <= mid / 48.0 + 1e-6);
    }
}
