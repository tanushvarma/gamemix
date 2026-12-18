//! Realtime-safe stereo DSP building blocks for gamemix.
//!
//! Contract (see `docs/plan.md`, R1 and R5):
//! - Audio is stereo planar `f32` at the sample rate given to [`AudioStage::prepare`].
//! - All allocation happens in `prepare`. `process` never allocates, locks or logs.
//! - `process` accepts any block length in `1..=max_block`, in place.
//! - Every gain applied to the signal is identical on L and R (no M/S scaling).
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod chain;
mod denormal;
#[cfg(feature = "gain-trace")]
mod linear;
mod smoother;
mod stage;
mod stages;
#[cfg(feature = "gain-trace")]
mod trace;

pub use chain::{
    lookahead_budget_samples, Chain, DEFAULT_BYPASS_FADE_MS, DSP_LOOKAHEAD_BUDGET_MS,
    MAX_BYPASS_FADE_MS, MIN_BYPASS_FADE_MS,
};
pub use denormal::{flush_denormal, flush_denormals};
#[cfg(feature = "gain-trace")]
pub use linear::{Biquad, FixedFilter, LinearModel, StageModel, TraceError};
pub use smoother::LinearSmoother;
pub use stage::AudioStage;
pub use stages::{
    db_to_linear, linear_to_db, Gain, Identity, GAIN_DB_MAX, GAIN_DB_MIN, GAIN_RAMP_MS,
};
#[cfg(feature = "gain-trace")]
pub use trace::GainTrace;
