mod common;

use common::*;
use dsp_core::{db_to_linear, linear_to_db, AudioStage, Chain, Gain, Identity, GAIN_RAMP_MS};

const MAX_BLOCK: usize = 512;
const N: usize = SR as usize; // 1 s

fn identity_chain() -> Chain {
    Chain::new(vec![Box::new(Identity), Box::new(Identity)])
}

#[test]
fn identity_chain_is_bit_exact_over_random_blocks() {
    let left = noise(1, N, 1.0);
    let right = noise(2, N, 1.0);
    for seed in 0..8 {
        let mut chain = identity_chain();
        chain.prepare(SR, MAX_BLOCK);
        assert_eq!(chain.latency_samples(), 0);
        let mut rng = Rng::new(100 + seed);
        let (l, r) = run_blocks(
            &mut chain,
            &left,
            &right,
            || rng.block_len(MAX_BLOCK),
            &[],
            |_, _| {},
        );
        assert!(l.iter().zip(&left).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert!(r
            .iter()
            .zip(&right)
            .all(|(a, b)| a.to_bits() == b.to_bits()));
    }
}

#[test]
fn gain_minus_6_db_measures_6_db_with_identical_lr_gain() {
    let left = noise(3, N, 0.5);
    let right = noise(4, N, 0.5);
    let mut chain = Chain::new(vec![Box::new(Gain::new(-6.0))]);
    chain.prepare(SR, MAX_BLOCK);
    let (l, r) = run_blocks(&mut chain, &left, &right, || MAX_BLOCK, &[], |_, _| {});

    for (out, inp) in [(&l, &left), (&r, &right)] {
        let measured = linear_to_db((rms(out) / rms(inp)) as f32);
        assert!((measured + 6.0).abs() <= 0.01, "measured {measured} dB");
    }
    // Per sample, both channels get exactly the same factor.
    let g = db_to_linear(-6.0);
    for i in 0..N {
        assert_eq!(l[i].to_bits(), (left[i] * g).to_bits(), "L sample {i}");
        assert_eq!(r[i].to_bits(), (right[i] * g).to_bits(), "R sample {i}");
    }
    // Identical inputs give identical outputs.
    let mut chain = Chain::new(vec![Box::new(Gain::new(-6.0))]);
    chain.prepare(SR, MAX_BLOCK);
    let (l, r) = run_blocks(&mut chain, &left, &left, || 333, &[], |_, _| {});
    assert!(l.iter().zip(&r).all(|(a, b)| a.to_bits() == b.to_bits()));
}

/// A stateful chain (latency + gain + bypass toggles) must not depend on block splitting.
#[test]
fn variable_block_sizes_match_one_big_block() {
    let left = noise(5, N, 0.8);
    let right = noise(6, N, 0.8);
    let events = [9_000, 9_100, 30_001];
    let toggle = |c: &mut Chain, _pos: usize| {
        let b = c.is_bypassed();
        c.set_bypass(!b);
    };
    let make = || {
        let mut c = Chain::new(vec![Box::new(Delay::new(37)), Box::new(Gain::new(-9.5))]);
        c.prepare(SR, N);
        c
    };

    let (ref_l, ref_r) = run_blocks(&mut make(), &left, &right, || N, &events, toggle);
    for len in [1, 7, 128, 480, MAX_BLOCK, N] {
        let (l, r) = run_blocks(&mut make(), &left, &right, || len, &events, toggle);
        assert!(
            l.iter()
                .zip(&ref_l)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "block {len}"
        );
        assert!(
            r.iter()
                .zip(&ref_r)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "block {len}"
        );
    }
}

#[test]
fn gain_change_is_smoothed_and_block_independent() {
    let left = noise(7, N, 0.8);
    let right = noise(8, N, 0.8);
    let change = |g: &mut Gain, _pos: usize| g.set_gain_db(-20.0);
    let run = |len: usize| {
        let mut g = Gain::new(0.0);
        g.prepare(SR, N);
        run_blocks(&mut g, &left, &right, || len, &[12_345], change)
    };
    let (ref_l, ref_r) = run(N);
    for len in [1, 7, 128, 480] {
        let (l, r) = run(len);
        assert!(l
            .iter()
            .zip(&ref_l)
            .all(|(a, b)| a.to_bits() == b.to_bits()));
        assert!(r
            .iter()
            .zip(&ref_r)
            .all(|(a, b)| a.to_bits() == b.to_bits()));
    }
    // The applied gain never jumps by more than one ramp step.
    let ones = vec![1.0f32; N];
    let mut g = Gain::new(0.0);
    g.prepare(SR, N);
    let (trace, _) = run_blocks(&mut g, &ones, &ones, || 64, &[1_000], change);
    let step = (1.0 - db_to_linear(-20.0)) / (SR as f32 * GAIN_RAMP_MS / 1000.0);
    assert!(max_step(&trace) <= step * 1.001 + 1e-7);
    assert_eq!(trace[N - 1], db_to_linear(-20.0));
}

#[test]
fn bypass_toggle_has_no_click() {
    let amp = 0.5;
    let freq = 1_000.0;
    let x = sine(freq, amp, N);
    let mut chain = Chain::new(vec![Box::new(Delay::new(48)), Box::new(Gain::new(-12.0))]);
    chain.prepare(SR, MAX_BLOCK);
    assert!(
        (240..=480).contains(&chain.bypass_fade_samples()),
        "5-10 ms fade"
    );
    let toggle = |c: &mut Chain, _pos: usize| {
        let b = c.is_bypassed();
        c.set_bypass(!b);
    };
    let (l, r) = run_blocks(
        &mut chain,
        &x,
        &x,
        || 128,
        &[10_000, 30_000, 30_100],
        toggle,
    );

    // Largest per-sample step of the un-attenuated sine, with 10% headroom for the
    // equal-power overshoot. A hard switch would jump by up to amp * (1 - 0.25) = 0.375.
    let natural = amp * std::f32::consts::TAU * freq / SR as f32;
    let threshold = natural * 1.1;
    let start = 48 + 1; // skip the initial zero-to-signal onset of the delay line
    assert!(
        max_step(&l[start..]) <= threshold,
        "L step {}",
        max_step(&l[start..])
    );
    assert!(
        max_step(&r[start..]) <= threshold,
        "R step {}",
        max_step(&r[start..])
    );
    assert!(
        amp * 0.75 > 4.0 * threshold,
        "test must be able to see a hard switch"
    );
}

#[test]
fn bypass_is_latency_compensated() {
    const D: usize = 37;
    let x = noise(9, N, 0.5);

    // Fully bypassed: output is the input delayed by the chain latency, bit-exact.
    let mut chain = Chain::new(vec![Box::new(Delay::new(D)), Box::new(Identity)]);
    chain.set_bypass(true);
    chain.prepare(SR, MAX_BLOCK);
    assert_eq!(chain.latency_samples(), D);
    let (l, _) = run_blocks(&mut chain, &x, &x, || 100, &[], |_, _| {});
    assert!(l[..D].iter().all(|&v| v == 0.0));
    assert!(l[D..]
        .iter()
        .zip(&x)
        .all(|(a, b)| a.to_bits() == b.to_bits()));

    // Mid-crossfade, dry and wet are time-aligned: an identity chain only sees the
    // equal-power gain sum cos+sin in [1, sqrt(2)], never comb filtering.
    let mut chain = Chain::new(vec![Box::new(Delay::new(D)), Box::new(Identity)]);
    chain.prepare(SR, MAX_BLOCK);
    let (l, _) = run_blocks(
        &mut chain,
        &x,
        &x,
        || 100,
        &[20_000],
        |c, _| c.set_bypass(true),
    );
    for i in 20_000..20_000 + chain.bypass_fade_samples() {
        let expected = x[i - D];
        if expected.abs() > 1e-3 {
            let ratio = l[i] / expected;
            assert!(
                (0.9999..=1.4143).contains(&ratio),
                "sample {i}: ratio {ratio}"
            );
        }
    }
}

#[test]
fn denormal_input_gives_no_subnormal_output() {
    let tiny = f32::MIN_POSITIVE;
    let mut l: Vec<f32> = (0..4096).map(|i| tiny * (i % 7) as f32 / 8.0).collect();
    let mut r: Vec<f32> = (0..4096).map(|i| -tiny * 3.0 * (i % 5) as f32).collect();
    assert!(l.iter().any(|v| v.is_subnormal()));
    // -6 dB on 2-3x MIN_POSITIVE lands in the subnormal range unless flushed.
    let mut chain = Chain::new(vec![Box::new(Gain::new(-6.0)), Box::new(Delay::new(5))]);
    chain.prepare(SR, 256);
    for (cl, cr) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
        chain.process(cl, cr);
    }
    chain.set_bypass(true);
    for (cl, cr) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
        chain.process(cl, cr);
    }
    assert!(!l.iter().chain(&r).any(|v| v.is_subnormal()));
}

#[test]
fn reset_restores_initial_state() {
    let x = noise(10, 10_000, 0.5);
    let mut chain = Chain::new(vec![Box::new(Delay::new(11)), Box::new(Gain::new(-3.0))]);
    chain.prepare(SR, MAX_BLOCK);
    let first = run_blocks(&mut chain, &x, &x, || 256, &[], |_, _| {});
    chain.reset();
    let second = run_blocks(&mut chain, &x, &x, || 256, &[], |_, _| {});
    assert_eq!(first, second);
}

#[cfg(feature = "gain-trace")]
#[test]
fn gain_trace_records_applied_gain() {
    let mut gain = Gain::new(-6.0);
    gain.enable_gain_trace(1_000);
    let mut chain = Chain::new(vec![Box::new(Identity), Box::new(gain)]);
    chain.prepare(SR, MAX_BLOCK);
    let x = noise(11, 1_200, 0.5);
    run_blocks(&mut chain, &x, &x, || 100, &[], |_, _| {});
    let trace = chain.stage(1).unwrap().gain_trace().expect("trace enabled");
    assert_eq!(trace.samples().len(), 1_000);
    assert_eq!(trace.dropped(), 200);
    assert!(trace.samples().iter().all(|&g| g == db_to_linear(-6.0)));
    assert!(chain.stage(0).unwrap().gain_trace().is_none());
    chain.clear_gain_trace();
    assert!(chain
        .stage(1)
        .unwrap()
        .gain_trace()
        .unwrap()
        .samples()
        .is_empty());
}
