mod common;

use common::*;
use dsp_core::{
    db_to_linear, linear_to_db, AudioStage, Chain, Gain, Identity, DEFAULT_BYPASS_FADE_MS,
    GAIN_RAMP_MS,
};

const MAX_BLOCK: usize = 512;
const N: usize = SR as usize; // 1 s

fn toggle(c: &mut Chain, _pos: usize) {
    let b = c.is_bypassed();
    c.set_bypass(!b);
}

#[test]
fn identity_chain_is_bit_exact_over_random_blocks() {
    let left = noise(1, N, 1.0);
    let right = noise(2, N, 1.0);
    for seed in 0..8 {
        let mut chain = Chain::new(vec![Box::new(Identity), Box::new(Identity)]);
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
        assert!(bit_eq(&l, &left) && bit_eq(&r, &right));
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
    assert!(bit_eq(&l, &r));
}

/// A stateful chain (latency + moving smoother + bypass toggles) must not depend on how the
/// stream is cut, including blocks larger than `max_block` that `Chain` splits internally.
#[test]
fn variable_block_sizes_match_one_big_block() {
    let left = noise(5, N, 0.8);
    let right = noise(6, N, 0.8);
    // Toggles land mid-fade (9_100) and so that fades settle at varied offsets in a block.
    let events = [9_000, 9_100, 30_001, 41_234];
    let make = |max_block: usize| {
        let mut c = Chain::new(vec![
            Box::new(Delay::new(37)),
            Box::new(AutoGain::new(700)),
            Box::new(Gain::new(-9.5)),
        ]);
        c.prepare(SR, max_block);
        c
    };

    let (ref_l, ref_r) = run_blocks(&mut make(N), &left, &right, || N, &events, toggle);
    for len in [1, 7, 128, 480, MAX_BLOCK] {
        let (l, r) = run_blocks(&mut make(MAX_BLOCK), &left, &right, || len, &events, toggle);
        assert!(bit_eq(&l, &ref_l) && bit_eq(&r, &ref_r), "block {len}");
    }
    // max_block 64, caller blocks up to 4x that: exercises Chain::process chunking.
    for seed in 0..4 {
        let mut rng = Rng::new(200 + seed);
        let (l, r) = run_blocks(
            &mut make(64),
            &left,
            &right,
            || rng.block_len(256),
            &events,
            toggle,
        );
        assert!(
            bit_eq(&l, &ref_l) && bit_eq(&r, &ref_r),
            "chunked seed {seed}"
        );
    }
}

/// Settling the fade must not multiply by exact 0/1: from the settling sample on, output is
/// the selected path bit-exactly (`-0.0` keeps its sign, `inf * 0.0` never yields NaN).
#[test]
fn settled_crossfade_is_exact_on_the_settling_sample() {
    let fade = (SR as f32 * DEFAULT_BYPASS_FADE_MS / 1000.0) as usize;

    // Bypass on: dry is -0.0, wet is +inf. Settled output must be exactly -0.0.
    let mut chain = Chain::new(vec![Box::new(Fill(f32::INFINITY))]);
    chain.prepare(SR, MAX_BLOCK);
    chain.set_bypass(true);
    let mut l = vec![-0.0f32; 4 * fade];
    let mut r = l.clone();
    for (cl, cr) in l.chunks_mut(100).zip(r.chunks_mut(100)) {
        chain.process(cl, cr);
    }
    assert!(l[fade - 1..]
        .iter()
        .all(|v| v.to_bits() == (-0.0f32).to_bits()));

    // Bypass off: dry is +inf, wet is 0.25. Settled output must be exactly 0.25.
    let mut chain = Chain::new(vec![Box::new(Fill(0.25))]);
    chain.set_bypass(true);
    chain.prepare(SR, MAX_BLOCK);
    chain.set_bypass(false);
    let mut l = vec![f32::INFINITY; 4 * fade];
    let mut r = l.clone();
    for (cl, cr) in l.chunks_mut(97).zip(r.chunks_mut(97)) {
        chain.process(cl, cr);
    }
    assert!(
        l[fade - 1..].iter().all(|&v| v == 0.25),
        "{:?}",
        &l[fade - 2..fade + 1]
    );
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
        assert!(bit_eq(&l, &ref_l) && bit_eq(&r, &ref_r));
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

/// Largest |x[n] - x[n-1]| allowed while crossfading between two aligned copies of a sine of
/// amplitudes `a_wet`/`a_dry`: the larger sine's own slope plus the fade's slew.
fn click_threshold(chain: &Chain, a_wet: f32, a_dry: f32, freq: f32) -> f32 {
    let natural = a_wet.max(a_dry) * std::f32::consts::TAU * freq / SR as f32;
    let fade_slew =
        (a_wet - a_dry).abs() * std::f32::consts::PI / (2.0 * chain.bypass_fade_samples() as f32);
    (natural + fade_slew) * 1.01 + 1e-6
}

/// Pick a toggle point near a peak of the delayed signal, so a hard switch would jump.
fn near_peak(x: &[f32], delay: usize, from: usize) -> usize {
    let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    (from..).find(|&i| x[i - delay].abs() > 0.9 * peak).unwrap()
}

#[test]
fn bypass_toggle_has_no_click_on_a_tone() {
    const D: usize = 53;
    let (amp, freq) = (0.5, 997.0);
    let x = sine(freq, amp, N);
    let events = [
        near_peak(&x, D, 10_000),
        near_peak(&x, D, 30_000),
        near_peak(&x, D, 30_150),
    ];

    for gain_db in [-12.0f32, 0.0] {
        let mut chain = Chain::new(vec![Box::new(Delay::new(D)), Box::new(Gain::new(gain_db))]);
        chain.prepare(SR, MAX_BLOCK);
        assert!(
            (240..=480).contains(&chain.bypass_fade_samples()),
            "5-10 ms fade"
        );
        let (l, r) = run_blocks(&mut chain, &x, &x, || 128, &events, toggle);

        let a_wet = amp * db_to_linear(gain_db);
        let threshold = click_threshold(&chain, a_wet, amp, freq);
        let start = D + 1; // skip the delay line's zero-to-signal onset
        for out in [&l, &r] {
            let step = max_step(&out[start..]);
            assert!(step <= threshold, "{gain_db} dB: step {step} > {threshold}");
        }
        if gain_db == -12.0 {
            let hard_jump = (amp - a_wet) * 0.9;
            assert!(
                hard_jump > 4.0 * threshold,
                "test must be able to see a hard switch"
            );
        }
    }
}

#[test]
fn bypass_toggle_has_no_click_on_dc() {
    const D: usize = 41;
    let x = vec![0.5f32; N];
    let mut chain = Chain::new(vec![Box::new(Delay::new(D)), Box::new(Gain::new(-12.0))]);
    chain.prepare(SR, MAX_BLOCK);
    let (l, _) = run_blocks(
        &mut chain,
        &x,
        &x,
        || 100,
        &[10_000, 20_000, 20_200],
        toggle,
    );
    let wet = 0.5 * db_to_linear(-12.0);
    let threshold = click_threshold(&chain, wet, 0.5, 0.0);
    let step = max_step(&l[D + 1..]);
    assert!(step <= threshold, "DC step {step} > {threshold}");
    assert!(
        0.5 - wet > 50.0 * threshold,
        "a hard switch would be obvious"
    );
    assert_eq!(l[9_000], wet);
    assert_eq!(l[15_000], 0.5);
    assert_eq!(l[N - 1], 0.5); // three toggles: ends bypassed
}

/// Dry and wet are aligned and the fade is constant-sum, so a 0 dB chain is level-flat through
/// a toggle (no equal-power +3 dB bump) on both channels, with distinct L/R content.
#[test]
fn bypass_is_latency_compensated_and_level_flat() {
    const D: usize = 37;
    let xl = noise(9, N, 0.5);
    let xr = sine(1_789.0, 0.4, N);

    // Fully bypassed: output is the input delayed by the chain latency, bit-exact.
    let mut chain = Chain::new(vec![Box::new(Delay::new(D)), Box::new(Identity)]);
    chain.set_bypass(true);
    chain.prepare(SR, MAX_BLOCK);
    assert_eq!(chain.latency_samples(), D);
    let (l, r) = run_blocks(&mut chain, &xl, &xr, || 100, &[], |_, _| {});
    assert!(l[..D].iter().chain(&r[..D]).all(|&v| v == 0.0));
    assert!(bit_eq(&l[D..], &xl[..N - D]) && bit_eq(&r[D..], &xr[..N - D]));

    let mut chain = Chain::new(vec![Box::new(Delay::new(D)), Box::new(Identity)]);
    chain.prepare(SR, MAX_BLOCK);
    let (l, r) = run_blocks(&mut chain, &xl, &xr, || 100, &[20_000, 20_300], toggle);
    for (out, inp) in [(&l, &xl), (&r, &xr)] {
        for i in D..N {
            let expected = inp[i - D];
            assert!(
                out[i].abs() <= expected.abs() * 1.0001 + 1e-7,
                "overshoot at {i}: {} vs {expected}",
                out[i]
            );
            assert!(
                (out[i] - expected).abs() <= expected.abs() * 1e-4 + 1e-7,
                "comb at {i}"
            );
        }
    }
}

#[test]
fn denormals_are_flushed_at_output_but_tiny_normals_survive() {
    let tiny = f32::MIN_POSITIVE;
    // Normal inputs in [1.25, 1.75) * MIN_POSITIVE: -6 dB maps them into the subnormal range,
    // so only the chain's output flush can keep the output normal.
    let mut l: Vec<f32> = (0..4096)
        .map(|i| tiny * (1.25 + 0.5 * (i % 7) as f32 / 7.0))
        .collect();
    let mut r: Vec<f32> = l.iter().map(|v| -v).collect();
    assert!(l.iter().chain(&r).all(|v| v.is_normal()));
    assert!((l[0] * db_to_linear(-6.0)).is_subnormal());
    let mut chain = Chain::new(vec![Box::new(Gain::new(-6.0)), Box::new(Delay::new(5))]);
    chain.prepare(SR, 256);
    for (cl, cr) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
        chain.process(cl, cr);
    }
    assert!(!l.iter().chain(&r).any(|v| v.is_subnormal()));

    // Subnormal input is flushed on entry; through bypass too.
    let mut l: Vec<f32> = (0..1024).map(|i| tiny * (i % 7) as f32 / 8.0).collect();
    let mut r = l.clone();
    chain.set_bypass(true);
    chain.process(&mut l, &mut r);
    assert!(!l.iter().chain(&r).any(|v| v.is_subnormal()));

    // Tiny normal values pass an identity chain untouched.
    let input: Vec<f32> = (0..1024)
        .map(|i| tiny * (1.0 + i as f32 / 1024.0))
        .collect();
    let mut l = input.clone();
    let mut r = input.clone();
    let mut id = Chain::new(vec![Box::new(Identity)]);
    id.prepare(SR, 1024);
    id.process(&mut l, &mut r);
    assert!(bit_eq(&l, &input) && bit_eq(&r, &input));
}

#[test]
fn reset_restores_initial_state() {
    let x = noise(10, 10_000, 0.5);
    let mut chain = Chain::new(vec![Box::new(Delay::new(11)), Box::new(AutoGain::new(900))]);
    chain.prepare(SR, MAX_BLOCK);
    let first = run_blocks(&mut chain, &x, &x, || 256, &[], |_, _| {});
    chain.reset();
    let second = run_blocks(&mut chain, &x, &x, || 256, &[], |_, _| {});
    assert_eq!(first, second);
}

#[test]
fn reset_mid_crossfade_settles_to_requested_state() {
    let x = noise(12, 5_000, 0.5);
    let make = || Chain::new(vec![Box::new(Delay::new(11)), Box::new(Gain::new(-12.0))]);

    let mut chain = make();
    chain.prepare(SR, MAX_BLOCK);
    let (mut l, mut r) = (x[..1_000].to_vec(), x[..1_000].to_vec());
    chain.process(&mut l, &mut r);
    chain.set_bypass(true);
    let (mut l, mut r) = (x[..100].to_vec(), x[..100].to_vec()); // fade is 480 samples
    chain.process(&mut l, &mut r);
    chain.reset();
    let after_reset = run_blocks(&mut chain, &x, &x, || 128, &[], |_, _| {});

    let mut fresh = make();
    fresh.set_bypass(true);
    fresh.prepare(SR, MAX_BLOCK);
    let expected = run_blocks(&mut fresh, &x, &x, || 128, &[], |_, _| {});
    assert_eq!(after_reset, expected);
}

#[test]
fn reset_mid_ramp_jumps_to_target_gain() {
    let x = noise(13, 2_000, 0.5);
    let mut gain = Gain::new(0.0);
    gain.prepare(SR, MAX_BLOCK);
    gain.set_gain_db(-20.0);
    let (mut l, mut r) = (x[..50].to_vec(), x[..50].to_vec());
    gain.process(&mut l, &mut r);
    gain.reset();
    let after_reset = run_blocks(&mut gain, &x, &x, || 128, &[], |_, _| {});

    let mut fresh = Gain::new(-20.0);
    fresh.prepare(SR, MAX_BLOCK);
    let expected = run_blocks(&mut fresh, &x, &x, || 128, &[], |_, _| {});
    assert_eq!(after_reset, expected);
}

#[test]
fn mismatched_channel_lengths_zero_the_longer_tail() {
    if cfg!(debug_assertions) {
        return; // the length contract is debug-asserted; this checks release behaviour
    }
    let mut chain = Chain::new(vec![Box::new(Gain::new(-6.0))]);
    chain.prepare(SR, 64);
    let mut l = vec![1.0f32; 100];
    let mut r = vec![1.0f32; 60];
    chain.process(&mut l, &mut r);
    assert!(l[..60].iter().all(|&v| v == db_to_linear(-6.0)));
    assert!(l[60..].iter().all(|&v| v == 0.0));
}

#[test]
fn latency_is_cached_and_fade_length_validated() {
    let mut chain = Chain::new(vec![Box::new(Delay::new(5)), Box::new(Delay::new(7))]);
    assert_eq!(chain.latency_samples(), 0, "unknown before prepare");
    chain.prepare(SR, 64);
    assert_eq!(chain.latency_samples(), 12);

    for (ms, samples) in [(f32::NAN, 480), (1.0, 240), (50.0, 480), (7.0, 336)] {
        let mut c = Chain::new(vec![Box::new(Identity)]).with_bypass_fade_ms(ms);
        c.prepare(SR, 64);
        assert_eq!(c.bypass_fade_samples(), samples, "{ms} ms");
    }

    let mut g = Gain::new(f32::NAN);
    assert_eq!(g.gain_db(), 0.0);
    g.set_gain_db(-3.0);
    g.set_gain_db(f32::NAN);
    assert_eq!(g.gain_db(), -3.0);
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
