use crate::smoother::LinearSmoother;
use crate::stage::AudioStage;

/// Convert decibels to a linear amplitude factor.
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Convert a linear amplitude factor to decibels.
#[inline]
pub fn linear_to_db(linear: f32) -> f32 {
    20.0 * linear.log10()
}

/// Pass-through stage. Reference implementation of [`AudioStage`].
#[derive(Debug, Clone, Default)]
pub struct Identity;

impl AudioStage for Identity {
    fn prepare(&mut self, _sample_rate: u32, _max_block: usize) {}

    fn process(&mut self, _left: &mut [f32], _right: &mut [f32]) {}

    fn reset(&mut self) {}

    #[cfg(feature = "gain-trace")]
    fn linear_model(&self) -> crate::LinearModel<'_> {
        crate::LinearModel::Delay
    }
}

/// Lowest gain a [`Gain`] stage accepts, dB. Lower requests are clamped here.
pub const GAIN_DB_MIN: f32 = -120.0;
/// Highest gain a [`Gain`] stage accepts, dB. Higher requests are clamped here, so the
/// linear factor (and any gain trace) stays finite: `db_to_linear(1000.0)` is `inf`.
pub const GAIN_DB_MAX: f32 = 24.0;

/// Default ramp for [`Gain`] changes, in milliseconds.
pub const GAIN_RAMP_MS: f32 = 5.0;

/// Smoothed gain applied identically to L and R (plan R1). Reference implementation of
/// [`AudioStage`].
#[derive(Debug, Clone)]
pub struct Gain {
    gain_db: f32,
    smoother: LinearSmoother,
    #[cfg(feature = "gain-trace")]
    trace: Option<crate::GainTrace>,
}

impl Gain {
    /// Create a gain stage at `gain_db` decibels, clamped to
    /// [`GAIN_DB_MIN`]`..=`[`GAIN_DB_MAX`]. A non-finite value is treated as 0 dB.
    pub fn new(gain_db: f32) -> Self {
        let gain_db = if gain_db.is_finite() {
            gain_db.clamp(GAIN_DB_MIN, GAIN_DB_MAX)
        } else {
            0.0
        };
        Self {
            gain_db,
            smoother: LinearSmoother::new(db_to_linear(gain_db)),
            #[cfg(feature = "gain-trace")]
            trace: None,
        }
    }

    /// Target gain in decibels.
    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    /// Change the gain; the change is ramped per sample over [`GAIN_RAMP_MS`]. Realtime-safe.
    /// Clamped to [`GAIN_DB_MIN`]`..=`[`GAIN_DB_MAX`]; non-finite values are ignored.
    pub fn set_gain_db(&mut self, gain_db: f32) {
        if !gain_db.is_finite() {
            return;
        }
        let gain_db = gain_db.clamp(GAIN_DB_MIN, GAIN_DB_MAX);
        self.gain_db = gain_db;
        self.smoother.set_target(db_to_linear(gain_db));
    }
}

impl AudioStage for Gain {
    fn prepare(&mut self, sample_rate: u32, _max_block: usize) {
        self.smoother.set_ramp(sample_rate, GAIN_RAMP_MS);
        self.reset();
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let g = self.smoother.next();
            *l *= g;
            *r *= g;
            #[cfg(feature = "gain-trace")]
            if let Some(trace) = self.trace.as_mut() {
                trace.record(g);
            }
        }
    }

    fn reset(&mut self) {
        self.smoother.set_immediate(db_to_linear(self.gain_db));
    }

    #[cfg(feature = "gain-trace")]
    fn gain_trace(&self) -> Option<&crate::GainTrace> {
        self.trace.as_ref()
    }

    #[cfg(feature = "gain-trace")]
    fn clear_gain_trace(&mut self) {
        if let Some(trace) = self.trace.as_mut() {
            trace.clear();
        }
    }

    /// Record every applied per-sample gain, up to `capacity` samples. Call before `process`.
    #[cfg(feature = "gain-trace")]
    fn enable_gain_trace(&mut self, capacity: usize) {
        self.trace = Some(crate::GainTrace::with_capacity(capacity));
    }
}
