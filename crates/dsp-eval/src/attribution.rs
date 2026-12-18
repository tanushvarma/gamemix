//! Shadow-gain attribution (plan R3, docs/metrics.md).
//!
//! The chain runs once on the mix (sum of all stems) while recording every stage's gain
//! trace and the bypass crossfade. The identical linear operator (stage models replayed in
//! order, then the crossfade against the latency-aligned dry stem) is then applied to each
//! stem on its own. All outputs are latency-compensated: index `n` of every returned buffer
//! corresponds to input sample `n`.
//!
//! This is exact only when every stage is a delay, an identical-L/R traced gain or a fixed
//! linear filter (plan R1); [`dsp_core::LinearModel::Opaque`] stages are refused. Exactness
//! is checked on every run: the attributed stems must sum to the chain's real mix output
//! (see [`ChainRun::residual_db`]).

use dsp_core::{AudioStage, Chain, LinearModel};

use crate::{BLOCK, SAMPLE_RATE};

/// Planar stereo buffer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stereo {
    /// Left channel.
    pub left: Vec<f64>,
    /// Right channel.
    pub right: Vec<f64>,
}

impl Stereo {
    /// Silent buffer of `len` frames.
    pub fn zeros(len: usize) -> Self {
        Self {
            left: vec![0.0; len],
            right: vec![0.0; len],
        }
    }

    /// From `f32` channels (must have equal length).
    pub fn from_f32(left: &[f32], right: &[f32]) -> Self {
        debug_assert_eq!(left.len(), right.len());
        Self {
            left: left.iter().map(|&v| v as f64).collect(),
            right: right.iter().map(|&v| v as f64).collect(),
        }
    }

    /// Frames.
    pub fn len(&self) -> usize {
        self.left.len()
    }

    /// True if empty.
    pub fn is_empty(&self) -> bool {
        self.left.is_empty()
    }

    /// Add `other` into `self` sample by sample (lengths must match).
    pub fn add(&mut self, other: &Stereo) {
        for (a, b) in self.left.iter_mut().zip(&other.left) {
            *a += b;
        }
        for (a, b) in self.right.iter_mut().zip(&other.right) {
            *a += b;
        }
    }

    /// Multiply every sample by `k`.
    pub fn scale(&mut self, k: f64) {
        for v in self.left.iter_mut().chain(self.right.iter_mut()) {
            *v *= k;
        }
    }

    /// Sum of `L^2 + R^2` over `range`.
    pub fn energy(&self, range: std::ops::Range<usize>) -> f64 {
        let e = |x: &[f64]| x[range.clone()].iter().map(|v| v * v).sum::<f64>();
        e(&self.left) + e(&self.right)
    }

    /// Mono mid downmix `(L + R) / 2`.
    pub fn mid(&self) -> Vec<f64> {
        self.left
            .iter()
            .zip(&self.right)
            .map(|(l, r)| 0.5 * (l + r))
            .collect()
    }
}

/// Which version of the chain to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainVariant {
    /// The chain under test.
    Processed,
    /// The same chain with the self-attenuator disabled (plan R3 reference). Must keep the
    /// same latency as `Processed`.
    Reference,
}

/// Builds fresh, unprepared chains for attribution runs.
pub trait ChainFactory {
    /// Build `variant`.
    fn build(&self, variant: ChainVariant) -> Chain;

    /// Human-readable description for reports.
    fn describe(&self) -> String {
        "custom".to_owned()
    }
}

impl<F: Fn(ChainVariant) -> Chain> ChainFactory for F {
    fn build(&self, variant: ChainVariant) -> Chain {
        self(variant)
    }
}

/// Attribution failures.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AttributionError {
    /// No stems given.
    #[error("no stems to attribute")]
    NoStems,
    /// Stems differ in length.
    #[error("stem {index} has {len} frames, expected {expected}")]
    StemLength {
        /// Offending stem.
        index: usize,
        /// Its length.
        len: usize,
        /// Length of stem 0.
        expected: usize,
    },
    /// The chain cannot be represented as a linear operator.
    #[error("chain is not attributable: {0}")]
    Trace(#[from] dsp_core::TraceError),
}

/// Result of running one chain variant with attribution.
#[derive(Debug, Clone)]
pub struct ChainRun {
    /// Chain latency compensated in every buffer below.
    pub latency_samples: usize,
    /// Real chain output for the mix, latency-aligned.
    pub mix_out: Stereo,
    /// Attributed output of each stem, latency-aligned, in input order.
    pub stems: Vec<Stereo>,
    /// `10 log10(sum (mix_out - sum stems)^2 / sum mix_out^2)`; `-inf` when exact or silent.
    /// Large values mean the chain is not the linear operator its stages claim.
    pub residual_db: f64,
    /// Output samples (either channel) at or above the clip level.
    pub output_clipped: Vec<usize>,
    /// Input mix samples (either channel) at or above the clip level.
    pub input_clipped: Vec<usize>,
}

fn delay(x: &mut [f64], n: usize) {
    if n == 0 {
        return;
    }
    let len = x.len();
    if n >= len {
        x.fill(0.0);
        return;
    }
    x.copy_within(0..len - n, n);
    x[..n].fill(0.0);
}

fn clipped(x: &Stereo, level: f64) -> Vec<usize> {
    (0..x.len())
        .filter(|&i| x.left[i].abs() >= level || x.right[i].abs() >= level)
        .collect()
}

/// Run `variant` of `factory` on the sum of `stems` and attribute its output to each stem.
/// `clip_level` is the absolute sample value treated as hard clipping (1.0 = full scale).
pub fn run_attributed(
    factory: &dyn ChainFactory,
    variant: ChainVariant,
    stems: &[Stereo],
    clip_level: f64,
) -> Result<ChainRun, AttributionError> {
    let first = stems.first().ok_or(AttributionError::NoStems)?;
    let len = first.len();
    for (index, s) in stems.iter().enumerate() {
        if s.len() != len {
            return Err(AttributionError::StemLength {
                index,
                len: s.len(),
                expected: len,
            });
        }
    }

    let mut chain = factory.build(variant);
    chain.prepare(SAMPLE_RATE, BLOCK);
    let latency = chain.latency_samples();
    let padded = len + latency;
    chain.enable_gain_trace(padded);
    chain.clear_gain_trace();

    // The chain sees f32 audio, exactly as in realtime; attribution replays in f64.
    let mut mix_in = Stereo::zeros(len);
    for s in stems {
        mix_in.add(s);
    }
    let mut l: Vec<f32> = mix_in.left.iter().map(|&v| v as f32).collect();
    let mut r: Vec<f32> = mix_in.right.iter().map(|&v| v as f32).collect();
    l.resize(padded, 0.0);
    r.resize(padded, 0.0);
    for (bl, br) in l.chunks_mut(BLOCK).zip(r.chunks_mut(BLOCK)) {
        chain.process(bl, br);
    }
    let mix_out = Stereo::from_f32(&l[latency..], &r[latency..]);

    // Validate traces once (also rejects Opaque stages) before replaying.
    chain.mix_gain_trace()?;
    let fade = chain
        .bypass_trace()
        .ok_or(dsp_core::TraceError::NotEnabled)?
        .samples();
    let models: Vec<_> = chain.stage_models().collect();

    let replay = |x: &[f64]| -> Vec<f64> {
        let mut wet = x.to_vec();
        wet.resize(padded, 0.0);
        let mut dry = wet.clone();
        for m in &models {
            match m.model {
                LinearModel::Delay => delay(&mut wet, m.latency_samples),
                LinearModel::Gain(trace) => {
                    delay(&mut wet, m.latency_samples);
                    for (v, &g) in wet.iter_mut().zip(trace.samples()) {
                        *v *= g as f64;
                    }
                }
                LinearModel::Filter(filter) => filter.apply(&mut wet),
                LinearModel::Opaque => unreachable!("rejected by mix_gain_trace"),
            }
        }
        delay(&mut dry, latency);
        let mut out: Vec<f64> = wet
            .iter()
            .zip(&dry)
            .zip(fade)
            .map(|((&w_, &d), &w)| {
                let w = w as f64;
                w * w_ + (1.0 - w) * d
            })
            .collect();
        out.drain(..latency);
        out
    };

    let attributed: Vec<Stereo> = stems
        .iter()
        .map(|s| Stereo {
            left: replay(&s.left),
            right: replay(&s.right),
        })
        .collect();

    let mut sum = Stereo::zeros(len);
    for s in &attributed {
        sum.add(s);
    }
    let mut res = 0.0;
    for (a, b) in mix_out
        .left
        .iter()
        .chain(&mix_out.right)
        .zip(sum.left.iter().chain(&sum.right))
    {
        res += (a - b) * (a - b);
    }
    let total = mix_out.energy(0..len);
    let residual_db = if res == 0.0 || total == 0.0 {
        f64::NEG_INFINITY
    } else {
        10.0 * (res / total).log10()
    };

    Ok(ChainRun {
        latency_samples: latency,
        output_clipped: clipped(&mix_out, clip_level),
        input_clipped: clipped(&mix_in, clip_level),
        mix_out,
        stems: attributed,
        residual_db,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_shifts_and_zero_fills() {
        let mut x = vec![1.0, 2.0, 3.0, 4.0];
        delay(&mut x, 1);
        assert_eq!(x, vec![0.0, 1.0, 2.0, 3.0]);
        delay(&mut x, 9);
        assert_eq!(x, vec![0.0; 4]);
    }
}
