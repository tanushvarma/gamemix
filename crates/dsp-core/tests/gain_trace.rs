//! Chain-level gain trace (plan R3): the recorded mix gain must reproduce the chain output.
#![cfg(feature = "gain-trace")]

mod common;

use common::*;
use dsp_core::{AudioStage, Chain, Gain, GainTrace, Identity, LinearModel, TraceError};

/// Lookahead-style gain: delays the signal by `latency` samples and multiplies it by a
/// scheduled gain `g(n)` (n = output sample index), recording what it applied.
struct ScheduledGain {
    latency: usize,
    schedule: fn(u64) -> f32,
    n: u64,
    delay: Delay,
    trace: Option<GainTrace>,
}

impl ScheduledGain {
    fn new(latency: usize, schedule: fn(u64) -> f32) -> Self {
        Self {
            latency,
            schedule,
            n: 0,
            delay: Delay::new(latency),
            trace: None,
        }
    }
}

impl AudioStage for ScheduledGain {
    fn prepare(&mut self, sample_rate: u32, max_block: usize) {
        self.delay.prepare(sample_rate, max_block);
        self.n = 0;
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        self.delay.process(left, right);
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let g = (self.schedule)(self.n);
            self.n += 1;
            *l *= g;
            *r *= g;
            if let Some(t) = self.trace.as_mut() {
                t.record(g);
            }
        }
    }

    fn latency_samples(&self) -> usize {
        self.latency
    }

    fn reset(&mut self) {
        self.delay.reset();
        self.n = 0;
    }

    fn gain_trace(&self) -> Option<&GainTrace> {
        self.trace.as_ref()
    }

    fn clear_gain_trace(&mut self) {
        if let Some(t) = self.trace.as_mut() {
            t.clear();
        }
    }

    fn enable_gain_trace(&mut self, capacity: usize) {
        self.trace = Some(GainTrace::with_capacity(capacity));
    }
}

fn square(n: u64) -> f32 {
    if (n / 700).is_multiple_of(2) {
        1.0
    } else {
        0.25
    }
}

fn ramp(n: u64) -> f32 {
    0.5 + 0.5 * ((n % 1_000) as f32 / 1_000.0)
}

#[test]
fn mix_gain_trace_reproduces_chain_output_through_bypass_fades() {
    const LEN: usize = 20_000;
    let mut chain = Chain::new(vec![
        Box::new(ScheduledGain::new(5, square)),
        Box::new(Delay::new(23)),
        Box::new(ScheduledGain::new(0, ramp)),
        Box::new(Identity),
    ]);
    chain.prepare(SR, 256);
    chain.enable_gain_trace(LEN);
    let latency = chain.latency_samples();
    assert_eq!(latency, 28);

    let left = noise(1, LEN, 0.5);
    let right = noise(2, LEN, 0.5);
    let mut rng = Rng::new(9);
    let (out_l, out_r) = run_blocks(
        &mut chain,
        &left,
        &right,
        || rng.block_len(256),
        &[3_000, 3_100, 9_000, 14_500],
        |c, _| {
            let b = c.is_bypassed();
            c.set_bypass(!b);
        },
    );
    let gain = chain.mix_gain_trace().expect("all stages attributable");
    assert_eq!(gain.len(), LEN);

    let w = chain.bypass_trace().unwrap().samples();
    assert!(w.iter().any(|&v| v > 0.0 && v < 1.0), "fade was traced");
    assert!(w.contains(&0.0) && w.contains(&1.0));

    let mut max_err = 0.0f64;
    for n in latency..LEN {
        for (x, y) in [(&left, &out_l), (&right, &out_r)] {
            let predicted = gain[n] * x[n - latency] as f64;
            max_err = max_err.max((predicted - y[n] as f64).abs());
        }
    }
    assert!(max_err < 1e-6, "max error {max_err}");
}

#[test]
fn chain_reports_models_and_refuses_opaque_stages() {
    let mut chain = Chain::new(vec![
        Box::new(Identity),
        Box::new(Delay::new(4)),
        Box::new(Gain::new(-6.0)),
    ]);
    chain.prepare(SR, 64);
    assert_eq!(chain.mix_gain_trace(), Err(TraceError::NotEnabled));
    chain.enable_gain_trace(100);
    let models: Vec<_> = chain.stage_models().collect();
    assert!(matches!(models[0].model, LinearModel::Delay));
    assert_eq!(models[1].latency_samples, 4);
    assert!(matches!(models[2].model, LinearModel::Gain(_)));

    let mut l = vec![0.1; 64];
    let mut r = vec![0.1; 64];
    chain.process(&mut l, &mut r);
    let g = chain.mix_gain_trace().unwrap();
    assert!(g.iter().all(|&v| (v - 0.5011872336272722).abs() < 1e-6));

    let mut opaque = Chain::new(vec![Box::new(AutoGain::new(10))]);
    opaque.prepare(SR, 64);
    opaque.enable_gain_trace(100);
    assert_eq!(
        opaque.mix_gain_trace(),
        Err(TraceError::Opaque { index: 0 })
    );

    // Overflow is reported, never silently truncated.
    let mut small = Chain::new(vec![Box::new(Gain::new(0.0))]);
    small.prepare(SR, 64);
    small.enable_gain_trace(10);
    small.process(&mut l, &mut r);
    assert!(matches!(
        small.mix_gain_trace(),
        Err(TraceError::Truncated { .. })
    ));
}

/// Fixed FIR stage (pass-through processing is irrelevant here; only its model matters).
struct Fir(dsp_core::FixedFilter);

impl AudioStage for Fir {
    fn prepare(&mut self, _sample_rate: u32, _max_block: usize) {}
    fn process(&mut self, _left: &mut [f32], _right: &mut [f32]) {}
    fn reset(&mut self) {}
    fn linear_model(&self) -> LinearModel<'_> {
        LinearModel::Filter(&self.0)
    }
}

#[test]
fn mix_gain_trace_refuses_filters_but_validation_accepts_them() {
    let mut chain = Chain::new(vec![
        Box::new(Gain::new(-6.0)),
        Box::new(Fir(dsp_core::FixedFilter::Fir(vec![0.5, 0.5]))),
    ]);
    chain.prepare(SR, 64);
    chain.enable_gain_trace(100);
    let mut l = vec![0.1; 64];
    let mut r = vec![0.1; 64];
    chain.process(&mut l, &mut r);
    // A filter does not commute with a time-varying gain: no misleading per-sample product.
    assert_eq!(chain.mix_gain_trace(), Err(TraceError::Filter { index: 1 }));
    assert_eq!(chain.validate_traces(), Ok(()));
}

#[test]
fn trace_window_opened_mid_stream_is_refused_unless_memoryless() {
    const LEN: usize = 512;
    let x = noise(3, LEN, 0.5);
    let run = |chain: &mut Chain| {
        let (mut l, mut r) = (x.clone(), x.clone());
        chain.process(&mut l, &mut r);
        l
    };

    // -6 dB then a 2-sample delay: the delay line holds pre-window audio at the clear.
    let mut chain = Chain::new(vec![Box::new(Gain::new(-6.0)), Box::new(Delay::new(2))]);
    chain.prepare(SR, 128);
    chain.enable_gain_trace(LEN);
    run(&mut chain);
    chain.clear_gain_trace();
    run(&mut chain);
    assert!(matches!(
        chain.mix_gain_trace(),
        Err(TraceError::HistoryBeforeWindow { latency_samples: 2 })
    ));
    assert!(chain.validate_traces().is_err());

    // After a reset the window starts clean and the trace is exact again.
    chain.reset();
    chain.clear_gain_trace();
    let out = run(&mut chain);
    let gain = chain.mix_gain_trace().expect("clean window");
    let g = 10f64.powf(-6.0 / 20.0);
    for n in 0..LEN {
        let want = if n >= 2 { g * x[n - 2] as f64 } else { 0.0 };
        assert!((gain[n] * if n >= 2 { x[n - 2] as f64 } else { 0.0 } - want).abs() < 1e-6);
        assert!((out[n] as f64 - want).abs() < 1e-6, "n={n}");
    }

    // A zero-latency gain-only chain is memoryless: a mid-stream window is fine.
    let mut chain = Chain::new(vec![Box::new(Gain::new(-6.0))]);
    chain.prepare(SR, 128);
    chain.enable_gain_trace(LEN);
    run(&mut chain);
    chain.clear_gain_trace();
    run(&mut chain);
    let gain = chain.mix_gain_trace().expect("memoryless");
    assert!(gain.iter().all(|&v| (v - g).abs() < 1e-6));
}

#[test]
fn extreme_gain_is_clamped_so_traced_mix_gain_stays_finite() {
    // db_to_linear(1000) is inf; unclamped, inf * 0 in the bypass crossfade gives NaN.
    assert_eq!(Gain::new(1000.0).gain_db(), dsp_core::GAIN_DB_MAX);
    assert_eq!(Gain::new(-1000.0).gain_db(), dsp_core::GAIN_DB_MIN);
    let mut g = Gain::new(0.0);
    g.set_gain_db(1e9);
    assert_eq!(g.gain_db(), dsp_core::GAIN_DB_MAX);

    const LEN: usize = 4096;
    let mut chain = Chain::new(vec![Box::new(Gain::new(1000.0))]);
    chain.prepare(SR, 256);
    chain.enable_gain_trace(LEN);
    let (mut l, mut r) = (vec![0.0f32; LEN], vec![0.0f32; LEN]);
    chain.process(&mut l[..LEN / 2], &mut r[..LEN / 2]);
    chain.set_bypass(true);
    chain.process(&mut l[LEN / 2..], &mut r[LEN / 2..]);
    let gain = chain.mix_gain_trace().expect("valid trace");
    assert!(gain.iter().all(|v| v.is_finite()), "non-finite mix gain");
}
