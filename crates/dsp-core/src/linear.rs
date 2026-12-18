//! Linear-operator description of stages, for shadow-gain attribution (plan R1, R3).
//!
//! Attribution is exact only for chains whose every stage is one of:
//! - a pure delay ([`LinearModel::Delay`]),
//! - a time-varying gain applied identically to L and R, with the applied per-sample gain
//!   recorded in a [`GainTrace`] ([`LinearModel::Gain`]),
//! - a fixed (time-invariant) linear filter applied identically to L and R
//!   ([`LinearModel::Filter`]).
//!
//! Any other stage (nonlinear, L/R-different, or with tracing not enabled) reports
//! [`LinearModel::Opaque`] and makes attribution refuse to run.

use crate::GainTrace;

/// The exact linear operator a stage applies to each channel, given its
/// [`latency_samples`](crate::AudioStage::latency_samples) `L`.
#[derive(Debug, Clone, Copy)]
pub enum LinearModel<'a> {
    /// `y[n] = x[n - L]` (identity when `L == 0`).
    Delay,
    /// `y[n] = g[n] * x[n - L]` on both channels, `g` indexed by output sample since the
    /// last trace clear.
    Gain(&'a GainTrace),
    /// `y = h * x` on both channels, zero initial state. Any latency is part of `h`; `L` must
    /// equal the filter's nominal delay so the chain's dry path stays aligned. Attribution
    /// replays `h` alone and never adds a separate `L`-sample delay: a stage that buffers 4
    /// samples and then applies `[0.5, 0.5]` reports `Fir([0, 0, 0, 0, 0.5, 0.5])`, `L = 4`.
    Filter(&'a FixedFilter),
    /// Not representable; attribution must refuse.
    Opaque,
}

/// Fixed linear filter, identical on L and R.
#[derive(Debug, Clone, PartialEq)]
pub enum FixedFilter {
    /// Finite impulse response taps `h[0..]`.
    Fir(Vec<f64>),
    /// Cascade of second-order sections, applied in order.
    Biquads(Vec<Biquad>),
}

/// Second-order section with `a0 == 1`:
/// `y[n] = b0 x[n] + b1 x[n-1] + b2 x[n-2] - a1 y[n-1] - a2 y[n-2]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Biquad {
    /// Feed-forward coefficient for `x[n]`.
    pub b0: f64,
    /// Feed-forward coefficient for `x[n-1]`.
    pub b1: f64,
    /// Feed-forward coefficient for `x[n-2]`.
    pub b2: f64,
    /// Feedback coefficient for `y[n-1]`.
    pub a1: f64,
    /// Feedback coefficient for `y[n-2]`.
    pub a2: f64,
}

impl FixedFilter {
    /// Reference (offline) implementation: filter `x` in place from zero state.
    pub fn apply(&self, x: &mut [f64]) {
        match self {
            FixedFilter::Fir(h) => {
                if h.is_empty() {
                    x.fill(0.0);
                    return;
                }
                for n in (0..x.len()).rev() {
                    let mut acc = 0.0;
                    for (k, &hk) in h.iter().enumerate().take(n + 1) {
                        acc += hk * x[n - k];
                    }
                    x[n] = acc;
                }
            }
            FixedFilter::Biquads(sections) => {
                for s in sections {
                    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
                    for v in x.iter_mut() {
                        let x0 = *v;
                        let y0 = s.b0 * x0 + s.b1 * x1 + s.b2 * x2 - s.a1 * y1 - s.a2 * y2;
                        x2 = x1;
                        x1 = x0;
                        y2 = y1;
                        y1 = y0;
                        *v = y0;
                    }
                }
            }
        }
    }
}

/// A stage's [`LinearModel`] together with its latency.
#[derive(Debug, Clone, Copy)]
pub struct StageModel<'a> {
    /// The operator.
    pub model: LinearModel<'a>,
    /// The stage's [`latency_samples`](crate::AudioStage::latency_samples).
    pub latency_samples: usize,
}

/// Why a chain-level gain trace could not be produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceError {
    /// [`crate::Chain::enable_gain_trace`] was not called before processing.
    NotEnabled,
    /// Stage `index` is not an attributable linear operator.
    Opaque {
        /// Stage index in the chain.
        index: usize,
    },
    /// Stage `index` is a fixed filter, which does not commute with a time-varying gain and
    /// so cannot be folded into a per-sample mix gain
    /// ([`crate::Chain::mix_gain_trace`]); replay [`crate::Chain::stage_models`] instead.
    Filter {
        /// Stage index in the chain.
        index: usize,
    },
    /// A trace overflowed its capacity; `dropped` samples are missing.
    Truncated {
        /// Stage index, or `None` for the bypass crossfade trace.
        index: Option<usize>,
        /// Samples dropped.
        dropped: u64,
    },
    /// Traces of different lengths (they must all cover the same processed samples).
    LengthMismatch {
        /// Stage index with the odd length.
        index: usize,
        /// Its length.
        len: usize,
        /// The bypass trace length.
        expected: usize,
    },
    /// The trace window was opened after audio had been processed (no `reset`/`prepare`
    /// since), and that earlier audio still reaches the window through delay lines or
    /// filter state whose gains were never recorded. Reset before opening the window.
    HistoryBeforeWindow {
        /// Chain latency at the time (0 if only filter state is the issue).
        latency_samples: usize,
    },
}

impl std::fmt::Display for TraceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TraceError::NotEnabled => write!(f, "gain trace not enabled on the chain"),
            TraceError::Opaque { index } => write!(
                f,
                "stage {index} is not a delay, identical-L/R traced gain or fixed linear filter"
            ),
            TraceError::Filter { index } => write!(
                f,
                "stage {index} is a fixed filter; a per-sample mix gain cannot represent it"
            ),
            TraceError::Truncated { index, dropped } => match index {
                Some(i) => write!(f, "stage {i} gain trace dropped {dropped} samples"),
                None => write!(f, "bypass trace dropped {dropped} samples"),
            },
            TraceError::LengthMismatch {
                index,
                len,
                expected,
            } => write!(
                f,
                "stage {index} trace has {len} samples, bypass trace has {expected}"
            ),
            TraceError::HistoryBeforeWindow { latency_samples } => write!(
                f,
                "trace window opened after processing without a reset; audio from before \
                 it (latency {latency_samples} samples or filter state) is unattributable"
            ),
        }
    }
}

impl std::error::Error for TraceError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fir_is_causal_convolution() {
        let mut x = vec![1.0, 0.0, 0.0, 2.0, 0.0];
        FixedFilter::Fir(vec![0.5, 0.25]).apply(&mut x);
        assert_eq!(x, vec![0.5, 0.25, 0.0, 1.0, 0.5]);
    }

    #[test]
    fn biquad_matches_difference_equation() {
        // One-pole lowpass y = 0.5 x + 0.5 y[n-1] expressed as a biquad.
        let s = Biquad {
            b0: 0.5,
            b1: 0.0,
            b2: 0.0,
            a1: -0.5,
            a2: 0.0,
        };
        let mut x = vec![1.0, 0.0, 0.0];
        FixedFilter::Biquads(vec![s]).apply(&mut x);
        assert_eq!(x, vec![0.5, 0.25, 0.125]);
    }
}
