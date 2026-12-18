//! Golden tests with known answers for the T3a metrics (docs/metrics.md).

mod common;

use common::*;
use dsp_core::{AudioStage, Chain, Gain, Identity};
use dsp_eval::attribution::{run_attributed, ChainVariant, Stereo};
use dsp_eval::score::{score, Baseline, Regime, Report, ScoreConfig, Status};
use dsp_eval::spatial::{ild_db, itd_us, ItdConfig};

const DUCK_DB: f32 = -12.0;
const LOOKAHEAD: usize = 48;
const THRESHOLD: f32 = 0.3;
/// The chain runs in f32, attribution in f64: "zero" differences are f32 rounding.
const EPS: f64 = 1e-4;

/// Attribution residual is f32 rounding only.
fn assert_exact(r: &Report) {
    let res = r.attribution.worst_residual_db.unwrap_or(f64::NEG_INFINITY);
    assert!(res < -120.0, "attribution residual {res} dB");
}

/// Raw (un-normalised) comparison against the unprocessed input.
fn input_baseline() -> ScoreConfig {
    ScoreConfig {
        baseline: Baseline::Input,
        loudness_normalize: false,
        ..ScoreConfig::default()
    }
}

fn ducker_chain(pre_delay: usize) -> impl Fn(ChainVariant) -> Chain {
    move |v| {
        let depth = match v {
            ChainVariant::Processed => DUCK_DB,
            ChainVariant::Reference => 0.0,
        };
        let mut stages: Vec<Box<dyn AudioStage>> = Vec::new();
        if pre_delay > 0 {
            stages.push(Box::new(Delay::new(pre_delay)));
        }
        stages.push(Box::new(StandInDucker::new(LOOKAHEAD, depth, THRESHOLD)));
        Chain::new(stages)
    }
}

fn all_event_values(r: &Report) -> Vec<Option<f64>> {
    let mut v = Vec::new();
    for e in &r.self_events {
        v.extend([e.gain_vs_input_db, e.gain_vs_reference_db, e.atten_db]);
    }
    for e in r.enemy_events.iter().chain(&r.false_trigger_events) {
        v.extend([
            e.gain_vs_input_db,
            e.gain_vs_reference_db,
            e.loss_db,
            e.self_gain_db,
            e.dser_db,
            e.dild_db,
            e.ditd_us,
        ]);
    }
    v
}

#[test]
fn minus_6_db_gain_attenuates_every_stem_by_6_db() {
    let sc = scenario();
    let factory = |_: ChainVariant| Chain::new(vec![Box::new(Gain::new(-6.0))]);
    let r = score(&sc.stems, &factory, &input_baseline()).unwrap();
    // -6 dB in amplitude: 20 log10(10^(-6/20)) = 6 dB exactly (f32 rounding only).
    for e in &r.self_events {
        let a = e.atten_db.unwrap();
        assert!((a - 6.0).abs() <= 0.05, "self {} {a}", e.index);
    }
    for e in r.enemy_events.iter().chain(&r.false_trigger_events) {
        let l = e.loss_db.unwrap();
        assert!((l - 6.0).abs() <= 0.05, "{} {l}", e.stem);
        assert!(e.dild_db.unwrap().abs() < EPS && e.ditd_us.unwrap().abs() < EPS);
    }
    // Whole-stem attribution, ambient included.
    let audio: Vec<Stereo> = sc.stems.iter().map(|s| s.audio.clone()).collect();
    let run = run_attributed(&factory, ChainVariant::Processed, &audio, 1.0).unwrap();
    for (s, a) in run.stems.iter().zip(&audio) {
        let g = 10.0 * (s.energy(0..s.len()) / a.energy(0..a.len())).log10();
        assert!((g + 6.0).abs() <= 0.05, "{g}");
    }
    // Against the reference chain (same static gain) the -6 dB cancels.
    let r = score(&sc.stems, &factory, &ScoreConfig::default()).unwrap();
    assert!(r
        .enemy_events
        .iter()
        .all(|e| e.loss_db.unwrap().abs() < EPS));
    // Against the input with loudness normalisation: the offset is reported and the
    // normalised (logged) values read ~0, but the gated raw values still show the 6 dB.
    let cfg = ScoreConfig {
        baseline: Baseline::Input,
        loudness_normalize: true,
        ..ScoreConfig::default()
    };
    let r = score(&sc.stems, &factory, &cfg).unwrap();
    let n = r.attribution.normalization_db.unwrap();
    assert!((n - 6.0).abs() <= 0.05, "{n}");
    for e in &r.enemy_events {
        assert!((e.loss_db.unwrap() - 6.0).abs() <= 0.05);
        assert!(e.loss_normalized_db.unwrap().abs() < 0.05);
    }
    for e in &r.self_events {
        assert!((e.atten_db.unwrap() - 6.0).abs() <= 0.05);
        assert!(e.atten_normalized_db.unwrap().abs() < 0.05);
    }
    let c = r
        .checks
        .iter()
        .find(|c| c.metric == "loudness_normalization_abs_db")
        .unwrap();
    assert_eq!(c.status, Status::Logged);
    assert!(
        r.checks
            .iter()
            .filter(|c| c.metric == "enemy_isolated_loss_db" && c.status == Status::Fail)
            .count()
            > 0
    );
}

#[test]
fn recovers_10_us_interaural_delay() {
    let cfg = ItdConfig::default();
    for (seed, n) in [(1, 2_400), (2, 4_800), (3, 9_600)] {
        let x = lcg(n, seed);
        let r = fractional_delay(&x, 10e-6 * SR);
        let itd = itd_us(&x, &r, 48_000, &cfg).unwrap();
        assert!((itd - 10.0).abs() <= 0.5, "n={n}: {itd} us");
        let itd = itd_us(&r, &x, 48_000, &cfg).unwrap();
        assert!((itd + 10.0).abs() <= 0.5, "swapped n={n}: {itd} us");
    }
}

#[test]
fn itd_limit_applies_to_the_refined_peak() {
    let x = lcg(4_800, 7);
    let cfg = ItdConfig::default();
    // 15.6 us (0.75 samples) inside a 20 us limit (0.96 samples): accepted, although the
    // nearest integer lag (1 sample = 20.8 us) is outside the limit.
    let r = fractional_delay(&x, 15.6e-6 * SR);
    let within = ItdConfig {
        max_itd_us: 20.0,
        ..cfg
    };
    for (l, rr, sign) in [(&x, &r, 1.0), (&r, &x, -1.0)] {
        let itd = itd_us(l, rr, 48_000, &within).expect("15.6 us inside a 20 us limit");
        assert!((itd - sign * 15.6).abs() <= 0.5, "{itd}");
    }
    // 10 us against a 4 us limit: refinement must not escape the limit.
    let r = fractional_delay(&x, 10e-6 * SR);
    let tight = ItdConfig {
        max_itd_us: 4.0,
        ..cfg
    };
    assert_eq!(itd_us(&x, &r, 48_000, &tight), None);
    assert_eq!(itd_us(&r, &x, 48_000, &tight), None);
}

#[test]
fn recovers_3_db_ild() {
    let x = lcg(4_800, 5);
    let r = fractional_delay(&x, 0.3);
    let k = 10f64.powf(-3.0 / 20.0);
    let r: Vec<f64> = r.iter().map(|v| v * k).collect();
    let ild = ild_db(&x[300..4_500], &r[300..4_500]).unwrap();
    assert!((ild - 3.0).abs() <= 0.05, "{ild}");
}

#[test]
fn identity_chain_scores_zero_everywhere() {
    let sc = scenario();
    let factory = |_: ChainVariant| Chain::new(vec![Box::new(Identity)]);
    for cfg in [input_baseline(), ScoreConfig::default()] {
        let r = score(&sc.stems, &factory, &cfg).unwrap();
        for v in all_event_values(&r).into_iter().flatten() {
            assert!(v.abs() < EPS, "{v}");
        }
        assert_exact(&r);
        assert_eq!(r.clipping.output_clipped_samples, 0);
        // Self classes have thresholds 10/4 dB, which identity cannot meet.
        assert!(!r.pass);
        assert!(r
            .checks
            .iter()
            .filter(|c| c.metric != "self_atten_db" && c.metric != "overlap_dser_db")
            .all(|c| c.status == Status::Pass || c.status == Status::Logged));
    }
}

#[test]
fn stand_in_ducker_attributes_duck_to_self_only() {
    let sc = scenario();
    // Normalised: the guard margin keeps the duck (and its lookahead spill) out of `N`.
    let cfg = ScoreConfig {
        loudness_normalize: true,
        ..ScoreConfig::default()
    };
    let r = score(&sc.stems, &ducker_chain(0), &cfg).unwrap();
    let n = r.attribution.normalization_db.unwrap();
    assert!(n.abs() < 1e-6, "{n}");
    assert!(r.pass);
    // Raw against the reference chain: the known answers are exact.
    let r = score(&sc.stems, &ducker_chain(0), &ScoreConfig::default()).unwrap();
    assert_eq!(r.latency_samples, LOOKAHEAD);
    assert_exact(&r);
    let depth = -DUCK_DB as f64;
    for e in &r.self_events {
        let a = e.atten_db.unwrap();
        assert!((a - depth).abs() < 1e-3, "self {} atten {a}", e.class);
    }
    let isolated: Vec<_> = r
        .enemy_events
        .iter()
        .filter(|e| e.regime == Regime::Isolated)
        .collect();
    assert_eq!(isolated.len(), 15);
    for e in &isolated {
        assert!(e.loss_db.unwrap().abs() < EPS, "{} {:?}", e.stem, e.loss_db);
        assert!(e.dild_db.unwrap().abs() < EPS && e.ditd_us.unwrap().abs() < EPS);
    }
    let overlap: Vec<_> = r
        .enemy_events
        .iter()
        .filter(|e| e.regime == Regime::Overlap)
        .collect();
    assert_eq!(overlap.len(), 15);
    for e in &overlap {
        let d = e.dser_db.unwrap();
        assert!(d > 0.5, "{} dSER {d}", e.stem);
        // Identical L/R gain keeps cues nearly intact; a duck edge inside the event meets
        // the ITD-lagged channel a few samples later, so a small dILD remains (metrics.md).
        assert!(e.dild_db.unwrap().abs() < 0.1, "{:?}", e.dild_db);
        // Sign convention: dSER = enemy_gain - self_gain = self_atten - enemy_loss.
        let manual = -e.loss_db.unwrap() - e.self_gain_db.unwrap();
        assert!((d - manual).abs() < 1e-12);
    }
    // Enemy-only runs never trigger the ducker.
    assert_eq!(r.false_trigger_events.len(), 30);
    assert!(r
        .false_trigger_events
        .iter()
        .all(|e| e.loss_db.unwrap().abs() < EPS));
    assert!(
        r.pass,
        "{:#?}",
        r.checks
            .iter()
            .filter(|c| c.status != Status::Pass)
            .collect::<Vec<_>>()
    );
}

#[test]
fn latency_shifted_chain_scores_identically() {
    let sc = scenario();
    let cfg = ScoreConfig::default();
    let a = score(&sc.stems, &ducker_chain(0), &cfg).unwrap();
    let b = score(&sc.stems, &ducker_chain(137), &cfg).unwrap();
    assert_eq!(b.latency_samples, a.latency_samples + 137);
    let (va, vb) = (all_event_values(&a), all_event_values(&b));
    assert_eq!(va.len(), vb.len());
    for (x, y) in va.iter().zip(&vb) {
        match (x, y) {
            (Some(x), Some(y)) => assert!((x - y).abs() < EPS, "{x} vs {y}"),
            _ => assert_eq!(x, y),
        }
    }
    assert_eq!(a.pass, b.pass);
}

#[test]
fn clipping_is_flagged_and_fails_the_run() {
    let sc = scenario();
    // Self bursts peak at 0.6; +6 dB pushes them past full scale.
    let factory = |_: ChainVariant| Chain::new(vec![Box::new(Gain::new(6.0))]);
    let r = score(&sc.stems, &factory, &input_baseline()).unwrap();
    assert!(r.clipping.output_clipped_samples > 0);
    assert_eq!(r.clipping.input_clipped_samples, 0);
    let first = r.clipping.first_output_clipped_s.unwrap();
    assert!((0.20..0.30).contains(&first), "{first}");
    assert!(r.self_events.iter().all(|e| e.clipped));
    assert!(r
        .enemy_events
        .iter()
        .filter(|e| e.regime == Regime::Isolated)
        .all(|e| !e.clipped));
    let c = r
        .checks
        .iter()
        .find(|c| c.metric == "output_clipped_samples")
        .unwrap();
    assert_eq!(c.status, Status::Fail);
    assert!(!r.pass);

    let cfg = ScoreConfig {
        fail_on_clipping: false,
        ..input_baseline()
    };
    let r = score(&sc.stems, &factory, &cfg).unwrap();
    let c = r
        .checks
        .iter()
        .find(|c| c.metric == "output_clipped_samples")
        .unwrap();
    assert_eq!(c.status, Status::Logged);
}

#[test]
fn missing_strata_fail_only_when_full_coverage_required() {
    let mut sc = scenario();
    sc.stems.retain(|s| !s.name.starts_with("enemy_az0_"));
    let r = score(&sc.stems, &ducker_chain(0), &ScoreConfig::default()).unwrap();
    assert!(r.checks.iter().any(|c| c.status == Status::NoData));
    assert!(!r.pass);
    let cfg = ScoreConfig {
        require_full_coverage: false,
        ..ScoreConfig::default()
    };
    assert!(score(&sc.stems, &ducker_chain(0), &cfg).unwrap().pass);
}

#[test]
fn opaque_stage_is_refused() {
    struct Clipper;
    impl AudioStage for Clipper {
        fn prepare(&mut self, _: u32, _: usize) {}
        fn process(&mut self, l: &mut [f32], r: &mut [f32]) {
            for v in l.iter_mut().chain(r.iter_mut()) {
                *v = v.clamp(-0.1, 0.1);
            }
        }
        fn reset(&mut self) {}
    }
    let sc = scenario();
    let factory = |_: ChainVariant| Chain::new(vec![Box::new(Clipper)]);
    assert!(score(&sc.stems, &factory, &ScoreConfig::default()).is_err());
}
