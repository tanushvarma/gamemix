//! Pinning tests for scoring semantics: loudness normalisation cannot hide damage, known-limit
//! exemptions, non-finite/muted handling, coverage, filters and bypass through attribution,
//! lying stages, absolute alignment and VoIP (docs/metrics.md).

mod common;

use common::*;
use dsp_core::{AudioStage, Biquad, Chain, FixedFilter, Gain};
use dsp_eval::attribution::{run_attributed, ChainFactory, ChainVariant, Stereo};
use dsp_eval::score::{
    score, Baseline, EventLabel, Regime, Report, ScoreConfig, ScoreError, Status, Stem, StemRole,
};

const DUCK_DB: f32 = -12.0;
const LOOKAHEAD: usize = 48;
const THRESHOLD: f32 = 0.3;

fn check<'a>(r: &'a Report, metric: &str, stratum: &str) -> &'a dsp_eval::score::Check {
    r.checks
        .iter()
        .find(|c| c.metric == metric && c.stratum == stratum)
        .unwrap_or_else(|| panic!("no check {metric}/{stratum}"))
}

fn events_of<'a>(sc: &'a Scenario, name: &str) -> &'a [EventLabel] {
    &sc.stems.iter().find(|s| s.name == name).unwrap().events
}

fn normalized_input() -> ScoreConfig {
    ScoreConfig {
        baseline: Baseline::Input,
        loudness_normalize: true,
        ..ScoreConfig::default()
    }
}

/// Ducker in the processed variant, identity in the reference.
fn ducker(hold: usize) -> impl Fn(ChainVariant) -> Chain {
    move |v| {
        let depth = match v {
            ChainVariant::Processed => DUCK_DB,
            ChainVariant::Reference => 0.0,
        };
        Chain::new(vec![Box::new(
            StandInDucker::new(LOOKAHEAD, depth, THRESHOLD).with_hold(hold),
        )])
    }
}

/// One self gunshot (0.20-0.30 s) and one isolated enemy at az90/15 m starting 60 ms after it.
fn tail_stems() -> Vec<Stem> {
    let len = SR as usize;
    let me = vec![ev(0.20, 0.30, "gunshot", 0.0, 0.0)];
    let en = vec![ev(0.36, 0.44, "footstep", 90.0, 15.0)];
    vec![
        Stem {
            name: "self".into(),
            role: StemRole::SelfSound,
            audio: burst_stem(len, &me, 0.6, 1, 0.0, 0.0),
            events: me,
        },
        Stem {
            name: "enemy".into(),
            role: StemRole::Enemy,
            audio: burst_stem(len, &en, 0.05, 2, 600.0, 6.0),
            events: en,
        },
        Stem {
            name: "ambient".into(),
            role: StemRole::Ambient,
            audio: {
                let a: Vec<f64> = lcg(len, 77).iter().map(|v| 0.002 * v).collect();
                Stereo {
                    left: a.clone(),
                    right: a,
                }
            },
            events: vec![],
        },
    ]
}

#[test]
fn long_release_tail_into_isolated_enemy_fails_with_or_without_normalization() {
    let stems = tail_stems();
    let hold = (0.200 * SR) as usize;
    for base in [
        ScoreConfig {
            require_full_coverage: false,
            ..ScoreConfig::default()
        },
        ScoreConfig {
            require_full_coverage: false,
            ..normalized_input()
        },
    ] {
        let r = score(&stems, &ducker(hold), &base).unwrap();
        let e = &r.enemy_events[0];
        assert_eq!(e.regime, Regime::Isolated);
        assert!((e.loss_db.unwrap() - 12.0).abs() < 1e-3, "{:?}", e.loss_db);
        let c = check(&r, "enemy_isolated_loss_db", "az90_d15");
        assert_eq!(c.status, Status::Fail, "{c:?}");
        assert!(c.fails_run && !r.pass);
        if base.loudness_normalize {
            // The guard margin keeps the tail out of N, so even the logged value shows it.
            let n = r.attribution.normalization_db.unwrap();
            assert!(n.abs() < 1e-3, "N = {n}");
            assert!((e.loss_normalized_db.unwrap() - 12.0).abs() < 1e-2);
        }
    }
    // Control: without the long release the same enemy is untouched.
    let cfg = ScoreConfig {
        require_full_coverage: false,
        ..ScoreConfig::default()
    };
    let r = score(&stems, &ducker(0), &cfg).unwrap();
    assert!(r.enemy_events[0].loss_db.unwrap().abs() < 1e-4);
    assert_eq!(
        check(&r, "enemy_isolated_loss_db", "az90_d15").status,
        Status::Pass
    );
}

#[test]
fn ducking_known_limit_strata_does_not_leak_into_other_strata() {
    let sc = scenario();
    let mut windows = events_of(&sc, "enemy_az0_d5").to_vec();
    windows.extend_from_slice(events_of(&sc, "enemy_az180_d5"));
    let timed = TimedGain::for_events(&windows, -12.0);
    let windows = timed.windows.clone();
    let ducked = move |_: ChainVariant| {
        Chain::new(vec![Box::new(TimedGain::new(windows.clone(), timed.gain))])
    };
    let plain = |_: ChainVariant| Chain::new(vec![Box::new(TimedGain::new(vec![], 1.0))]);
    let cfg = normalized_input();
    let a = score(&sc.stems, &plain, &cfg).unwrap();
    let b = score(&sc.stems, &ducked, &cfg).unwrap();
    // N is measured outside known-limit enemy windows: unchanged by the duck.
    let (na, nb) = (
        a.attribution.normalization_db.unwrap(),
        b.attribution.normalization_db.unwrap(),
    );
    assert!((na - nb).abs() < 1e-6, "{na} vs {nb}");
    for (x, y) in a.enemy_events.iter().zip(&b.enemy_events) {
        let known = x.stratum.distance_m == 5.0
            && (x.stratum.azimuth_deg == 0.0 || x.stratum.azimuth_deg == 180.0);
        if known && x.regime == Regime::Isolated {
            assert!((y.loss_db.unwrap() - 12.0).abs() < 1e-3);
            continue;
        }
        for (p, q) in [
            (x.loss_db, y.loss_db),
            (x.loss_normalized_db, y.loss_normalized_db),
        ] {
            assert!(
                (p.unwrap() - q.unwrap()).abs() < 1e-6,
                "{} {p:?} {q:?}",
                x.stem
            );
        }
    }
    for (x, y) in a.self_events.iter().zip(&b.self_events) {
        assert!((x.atten_normalized_db.unwrap() - y.atten_normalized_db.unwrap()).abs() < 1e-6);
        assert!((x.atten_db.unwrap() - y.atten_db.unwrap()).abs() < 1e-6);
    }
}

#[test]
fn known_limit_strata_loss_is_logged_but_other_strata_are_gated() {
    let sc = scenario();
    let mut windows = events_of(&sc, "enemy_az0_d5").to_vec();
    windows.extend_from_slice(events_of(&sc, "enemy_az0_d15"));
    let w = TimedGain::for_events(&windows, -6.0).windows;
    let g = 10f32.powf(-6.0 / 20.0);
    let factory = move |v: ChainVariant| {
        let w = if v == ChainVariant::Processed {
            w.clone()
        } else {
            vec![]
        };
        Chain::new(vec![Box::new(TimedGain::new(w, g))])
    };
    let r = score(&sc.stems, &factory, &ScoreConfig::default()).unwrap();
    let c5 = check(&r, "enemy_isolated_loss_db", "az0_d5");
    assert_eq!((c5.status, c5.fails_run), (Status::Logged, false));
    assert!(c5.value.unwrap() > 1.0);
    let c15 = check(&r, "enemy_isolated_loss_db", "az0_d15");
    assert_eq!((c15.status, c15.fails_run), (Status::Fail, true));
    // Same decision in the false-trigger pass (enemy alone, same physical case): loss is
    // logged in the known-limit strata and gated everywhere else; cues stay gated.
    let f5 = check(&r, "false_trigger_loss_db", "az0_d5");
    assert_eq!((f5.status, f5.fails_run), (Status::Logged, false));
    assert!(f5.value.unwrap() > 1.0);
    let f15 = check(&r, "false_trigger_loss_db", "az0_d15");
    assert_eq!((f15.status, f15.fails_run), (Status::Fail, true));
    assert!(check(&r, "false_trigger_abs_dild_db", "az0_d5").status != Status::Logged);
    // dSER stays logged in known-limit strata (R2 exempts the 5 m dead-ahead/behind case).
    assert_eq!(
        check(&r, "overlap_dser_db", "az0_d5").status,
        Status::Logged
    );
    assert_eq!(
        check(&r, "overlap_dser_db", "az180_d5").status,
        Status::Logged
    );
}

#[test]
fn muted_enemy_event_fails_and_is_counted() {
    let sc = scenario();
    let w = TimedGain::for_events(events_of(&sc, "enemy_az90_d15"), 0.0).windows;
    let factory = move |v: ChainVariant| {
        let w = if v == ChainVariant::Processed {
            w.clone()
        } else {
            vec![]
        };
        Chain::new(vec![Box::new(TimedGain::new(w, 0.0))])
    };
    let r = score(&sc.stems, &factory, &ScoreConfig::default()).unwrap();
    let e = r
        .enemy_events
        .iter()
        .find(|e| e.stem == "enemy_az90_d15")
        .unwrap();
    assert_eq!(e.loss_db, Some(120.0));
    let c = check(&r, "enemy_isolated_loss_db", "az90_d15");
    assert_eq!((c.status, c.n, c.events), (Status::Fail, 1, 1));
    assert_eq!(c.value, Some(120.0));
    assert!(!r.pass);
}

#[test]
fn non_finite_output_fails_attribution() {
    let sc = scenario();
    let factory = |_: ChainVariant| {
        let mut t = TimedGain::new(vec![], 1.0);
        t.nan_at = Some(30_000);
        Chain::new(vec![Box::new(t)])
    };
    let r = score(&sc.stems, &factory, &ScoreConfig::default()).unwrap();
    assert!(r.attribution.non_finite && !r.attribution.exact);
    assert!(r.attribution.non_finite_output_samples >= 2);
    let c = check(&r, "attribution_residual_db", "all");
    assert_eq!(c.status, Status::Fail);
    assert_eq!(c.note.as_deref(), Some("non_finite"));
    assert!(
        r.clipping.output_clipped_samples >= 1,
        "NaN counts as clipped"
    );
    assert!(!r.pass);
    // The JSON distinguishes this from an exact run.
    let j = serde_json::to_value(&r).unwrap();
    assert!(j["attribution"]["worst_residual_db"].is_null());
    assert_eq!(j["attribution"]["non_finite"], true);
}

#[test]
fn silent_output_with_nonzero_attribution_fails_not_exact() {
    // The stage mutes everything but traces unity gain: the output is silent while the
    // attributed stems are not, so the residual is +inf. It must fail, never read as exact.
    let sc = scenario();
    let factory = |_: ChainVariant| {
        let mut t = TimedGain::new(std::iter::once(0..usize::MAX).collect(), 0.0);
        t.lie = true;
        Chain::new(vec![Box::new(t)])
    };
    let r = score(&sc.stems, &factory, &ScoreConfig::default()).unwrap();
    assert!(
        r.attribution.non_finite && !r.attribution.exact,
        "{:?}",
        r.attribution
    );
    assert_eq!(r.attribution.non_finite_output_samples, 0);
    let c = check(&r, "attribution_residual_db", "all");
    assert_eq!(c.status, Status::Fail);
    assert_eq!(c.note.as_deref(), Some("non_finite"));
    assert!(!r.pass);
}

#[test]
fn exact_residual_serializes_unambiguously() {
    // A single f32-representable stem through a unity stage: the f64 replay reproduces the
    // f32 output bit for bit, so the residual is exactly zero (not merely tiny).
    let len = SR as usize;
    let en = vec![ev(0.3, 0.4, "footstep", 90.0, 15.0)];
    let mut audio = burst_stem(len, &en, 0.1, 9, 0.0, 0.0);
    for v in audio.left.iter_mut().chain(audio.right.iter_mut()) {
        *v = f64::from(*v as f32);
    }
    let stems = vec![Stem {
        name: "enemy".into(),
        role: StemRole::Enemy,
        audio,
        events: en,
    }];
    let factory = |_: ChainVariant| Chain::new(vec![Box::new(TimedGain::new(vec![], 1.0))]);
    let cfg = ScoreConfig {
        require_full_coverage: false,
        ..ScoreConfig::default()
    };
    let r = score(&stems, &factory, &cfg).unwrap();
    let c = check(&r, "attribution_residual_db", "all");
    assert_eq!((c.status, c.value), (Status::Pass, None));
    assert_eq!(c.note.as_deref(), Some("exact"));
    assert!(r.attribution.exact);
}

#[test]
fn lying_stages_fail_attribution_residual() {
    let sc = scenario();
    let gain = |_: ChainVariant| {
        let mut t = TimedGain::new(std::iter::once(0..usize::MAX).collect(), 0.5);
        t.lie = true;
        Chain::new(vec![Box::new(t)])
    };
    let delay = |_: ChainVariant| Chain::new(vec![Box::new(LyingDelay { claimed: 10 })]);
    for (name, r) in [
        (
            "gain",
            score(&sc.stems, &gain, &ScoreConfig::default()).unwrap(),
        ),
        (
            "delay",
            score(&sc.stems, &delay, &ScoreConfig::default()).unwrap(),
        ),
    ] {
        let c = check(&r, "attribution_residual_db", "all");
        assert_eq!(c.status, Status::Fail, "{name}: {c:?}");
        assert!(c.value.unwrap() > -20.0, "{name}: {c:?}");
        assert!(!r.pass);
    }
}

fn lowpass(fc: f64) -> Biquad {
    // RBJ cookbook lowpass, Q = 1/sqrt(2).
    let w = 2.0 * std::f64::consts::PI * fc / SR;
    let alpha = w.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
    let a0 = 1.0 + alpha;
    let c = w.cos();
    Biquad {
        b0: (1.0 - c) / 2.0 / a0,
        b1: (1.0 - c) / a0,
        b2: (1.0 - c) / 2.0 / a0,
        a1: -2.0 * c / a0,
        a2: (1.0 - alpha) / a0,
    }
}

/// Filter + ducker chain; optionally toggles bypass on at `bypass_at` (input samples).
struct FilteredDucker {
    filter: FixedFilter,
    bypass_at: Option<usize>,
}

impl ChainFactory for FilteredDucker {
    fn build(&self, v: ChainVariant) -> Chain {
        let depth = match v {
            ChainVariant::Processed => DUCK_DB,
            ChainVariant::Reference => 0.0,
        };
        // Ducker first so it keys on the raw mix; the filter then sits after a time-varying
        // gain (they do not commute, so attribution must replay the stages in order).
        let stages: Vec<Box<dyn AudioStage>> = vec![
            Box::new(StandInDucker::new(LOOKAHEAD, depth, THRESHOLD)),
            Box::new(FilterStage::new(self.filter.clone())),
            Box::new(Gain::new(-1.0)),
        ];
        Chain::new(stages).with_bypass_fade_ms(10.0)
    }

    fn before_block(&self, _: ChainVariant, chain: &mut Chain, start: usize) {
        if let Some(at) = self.bypass_at {
            if start >= at {
                chain.set_bypass(true);
            }
        }
    }
}

#[test]
fn fixed_filters_and_mid_run_bypass_attribute_exactly() {
    let sc = scenario();
    let audio: Vec<Stereo> = sc.stems.iter().map(|s| s.audio.clone()).collect();
    let filters = [
        FixedFilter::Fir(vec![0.5, 0.3, -0.1, 0.05]),
        FixedFilter::Biquads(vec![lowpass(3_000.0), lowpass(8_000.0)]),
    ];
    for filter in filters {
        // Without bypass: the attributed self stem is the offline filter, ducked 12 dB in
        // its windows, -1 dB everywhere.
        let f = FilteredDucker {
            filter: filter.clone(),
            bypass_at: None,
        };
        let run = run_attributed(&f, ChainVariant::Processed, &audio, 1.0).unwrap();
        assert!(run.residual_db < -100.0, "{filter:?}: {}", run.residual_db);
        let mut want = audio[0].left.clone();
        filter.apply(&mut want);
        let s = (0.22 * SR) as usize;
        let k = 10f64.powf((DUCK_DB as f64 - 1.0) / 20.0);
        for i in s..s + 1_000 {
            assert!((run.stems[0].left[i] - k * want[i]).abs() < 1e-5, "{i}");
        }
        let r = score(&sc.stems, &f, &ScoreConfig::default()).unwrap();
        assert!(r.attribution.worst_residual_db.unwrap_or(f64::NEG_INFINITY) < -100.0);
        for e in &r.self_events {
            assert!(
                (e.atten_db.unwrap() - 12.0).abs() < 1e-3,
                "{:?}",
                e.atten_db
            );
        }

        // Bypass switched on mid-run (2.0 s): the 10 ms crossfade is replayed exactly.
        let at = (2.0 * SR) as usize;
        let f = FilteredDucker {
            filter: filter.clone(),
            bypass_at: Some(at),
        };
        let run = run_attributed(&f, ChainVariant::Processed, &audio, 1.0).unwrap();
        assert!(run.residual_db < -100.0, "{filter:?}: {}", run.residual_db);
        let mut mix = Stereo::zeros(audio[0].len());
        for a in &audio {
            mix.add(a);
        }
        let start = at.div_ceil(512) * 512 - LOOKAHEAD;
        // Settled bypass: output == dry input. Before: processed (differs from dry).
        let late = start + 2_000;
        assert!((run.mix_out.left[late] - mix.left[late]).abs() < 1e-6);
        let early = at - 5_000;
        assert!((run.mix_out.left[early] - mix.left[early]).abs() > 1e-4);
        // Mid-fade samples are neither fully wet nor fully dry yet attribute exactly.
        let r = score(&sc.stems, &f, &ScoreConfig::default()).unwrap();
        assert!(r.attribution.worst_residual_db.unwrap_or(f64::NEG_INFINITY) < -100.0);
    }
}

#[test]
fn impulse_lands_at_its_input_index_in_output_and_stems() {
    let len = 4_096;
    let idx = 1_000;
    let mut a = Stereo::zeros(len);
    a.left[idx] = 0.5;
    a.right[idx] = 0.5;
    let mut b = Stereo::zeros(len);
    b.left[3_000] = 0.25;
    let factory = |_: ChainVariant| {
        Chain::new(vec![
            Box::new(Delay::new(37)),
            Box::new(Gain::new(-6.0)),
            Box::new(Delay::new(5)),
        ])
    };
    let run = run_attributed(&factory, ChainVariant::Processed, &[a, b], 1.0).unwrap();
    assert_eq!(run.latency_samples, 42);
    let argmax = |x: &[f64]| {
        x.iter()
            .enumerate()
            .max_by(|p, q| p.1.abs().total_cmp(&q.1.abs()))
            .unwrap()
            .0
    };
    assert_eq!(argmax(&run.stems[0].left), idx);
    assert_eq!(argmax(&run.stems[0].right), idx);
    assert_eq!(argmax(&run.stems[1].left), 3_000);
    let g = 10f64.powf(-6.0 / 20.0);
    assert!((run.mix_out.left[idx] - 0.5 * g).abs() < 1e-6);
    assert!((run.mix_out.left[3_000] - 0.25 * g).abs() < 1e-6);
    assert!(run.mix_out.left[idx - 1].abs() < 1e-9 && run.mix_out.left[idx + 1].abs() < 1e-9);
}

fn voip_stem(len: usize) -> Stem {
    let n = lcg(len, 4242);
    let mono: Vec<f64> = n
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let t = i as f64 / SR;
            0.05 * (0.5 + 0.5 * (2.0 * std::f64::consts::PI * 4.0 * t).sin()) * v
        })
        .collect();
    Stem {
        name: "voip".into(),
        role: StemRole::Voip,
        audio: Stereo {
            left: mono.clone(),
            right: mono,
        },
        events: vec![],
    }
}

#[test]
fn voip_stoi_delta_sign_and_gate() {
    let mut sc = scenario();
    let len = sc.stems[0].audio.len();
    sc.stems.push(voip_stem(len));
    let cfg = ScoreConfig {
        thresholds: dsp_eval::score::Thresholds {
            voip_min_stoi_delta: Some(0.0),
            ..Default::default()
        },
        ..ScoreConfig::default()
    };
    // Ducking self raises VoIP SNR during self events: positive delta, gate passes.
    let r = score(&sc.stems, &ducker(0), &cfg).unwrap();
    let d = r.voip.as_ref().unwrap().stoi_delta.unwrap();
    assert!(d > 0.0, "{d}");
    assert_eq!(check(&r, "voip_stoi_delta", "all").status, Status::Pass);
    // Swapped variants (processed = no duck, baseline = ducked): same magnitude, negative.
    let swapped = |v: ChainVariant| {
        ducker(0)(match v {
            ChainVariant::Processed => ChainVariant::Reference,
            ChainVariant::Reference => ChainVariant::Processed,
        })
    };
    let r = score(&sc.stems, &swapped, &cfg).unwrap();
    let d2 = r.voip.as_ref().unwrap().stoi_delta.unwrap();
    assert!((d2 + d).abs() < 1e-9, "{d2} vs {d}");
    let c = check(&r, "voip_stoi_delta", "all");
    assert_eq!((c.status, c.fails_run), (Status::Fail, true));
}

#[test]
fn stoi_target_without_voip_stem_fails() {
    let sc = scenario();
    let cfg = ScoreConfig {
        thresholds: dsp_eval::score::Thresholds {
            voip_min_stoi_delta: Some(0.0),
            ..Default::default()
        },
        ..ScoreConfig::default()
    };
    let r = score(&sc.stems, &ducker(0), &cfg).unwrap();
    let c = check(&r, "voip_stoi_delta", "all");
    assert_eq!((c.status, c.fails_run), (Status::NoData, true));
    assert!(!r.pass);
    // Without a target, no VoIP stem is fine.
    let r = score(&sc.stems, &ducker(0), &ScoreConfig::default()).unwrap();
    assert!(r.checks.iter().all(|c| c.metric != "voip_stoi_delta"));
    assert!(r.pass);
}

#[test]
fn gated_self_classes_are_required_even_without_full_coverage() {
    let mut sc = scenario();
    for s in &mut sc.stems {
        s.events.retain(|e| e.class != "running");
    }
    let cfg = ScoreConfig {
        require_full_coverage: false,
        ..ScoreConfig::default()
    };
    let r = score(&sc.stems, &ducker(0), &cfg).unwrap();
    let c = check(&r, "self_atten_db", "running");
    assert_eq!((c.status, c.fails_run), (Status::NoData, true));
    assert!(!r.pass);
}

#[test]
fn threshold_class_keys_are_case_insensitive() {
    let sc = scenario();
    let mut t = dsp_eval::score::Thresholds::default();
    t.self_min_atten_db.clear();
    t.self_min_atten_db.insert("GunShot".into(), 20.0);
    t.self_min_atten_db.insert("Running".into(), 4.0);
    let cfg = ScoreConfig {
        thresholds: t,
        ..ScoreConfig::default()
    };
    let r = score(&sc.stems, &ducker(0), &cfg).unwrap();
    let c = check(&r, "self_atten_db", "gunshot");
    // 12 dB duck < 20 dB target from the mixed-case key: gated fail, not logged.
    assert_eq!((c.status, c.threshold), (Status::Fail, 20.0));
    assert_eq!(
        r.checks
            .iter()
            .filter(|c| c.metric == "self_atten_db")
            .count(),
        2
    );
}

#[test]
fn clipping_in_reference_and_false_trigger_runs_is_gated() {
    let sc = scenario();
    // Processed is clean; the reference chain (+6 dB) clips the self bursts.
    let factory = |v: ChainVariant| {
        let g = if v == ChainVariant::Reference {
            6.0
        } else {
            0.0
        };
        Chain::new(vec![Box::new(Gain::new(g))])
    };
    let r = score(&sc.stems, &factory, &ScoreConfig::default()).unwrap();
    assert_eq!(r.clipping.output_clipped_samples, 0);
    assert!(r.clipping.reference_output_clipped_samples > 0);
    assert_eq!(
        check(&r, "reference_output_clipped_samples", "all").status,
        Status::Fail
    );
    assert!(!r.pass);

    // A loud enemy pushed over full scale by the chain clips in its enemy-only run too.
    let mut stems = tail_stems();
    stems[1].audio = burst_stem(stems[1].audio.len(), &stems[1].events, 0.9, 2, 0.0, 0.0);
    let factory = |_: ChainVariant| Chain::new(vec![Box::new(Gain::new(3.0))]);
    let cfg = ScoreConfig {
        require_full_coverage: false,
        ..ScoreConfig::default()
    };
    let r = score(&stems, &factory, &cfg).unwrap();
    assert!(r.clipping.false_trigger_output_clipped_samples > 0);
    assert_eq!(
        check(&r, "false_trigger_output_clipped_samples", "all").status,
        Status::Fail
    );
}

#[test]
fn stand_in_ducker_self_gain_is_exactly_the_duck_depth() {
    let sc = scenario();
    let r = score(&sc.stems, &ducker(0), &ScoreConfig::default()).unwrap();
    let overlap: Vec<_> = r
        .enemy_events
        .iter()
        .filter(|e| e.regime == Regime::Overlap)
        .collect();
    assert!(!overlap.is_empty());
    for e in overlap {
        let g = e.self_gain_db.unwrap();
        assert!((g - DUCK_DB as f64).abs() < 1e-4, "{} {g}", e.stem);
    }
}

#[test]
fn non_finite_strata_config_is_rejected() {
    let sc = scenario();
    let id = |_: ChainVariant| Chain::new(vec![Box::new(TimedGain::new(vec![], 1.0))]);
    let mut bad_known = ScoreConfig::default();
    bad_known.thresholds.known_limit_strata[0].azimuth_deg = f64::NAN;
    for (name, cfg) in [
        (
            "azimuth NaN",
            ScoreConfig {
                azimuth_bins_deg: vec![0.0, f64::NAN, 90.0],
                ..ScoreConfig::default()
            },
        ),
        (
            "azimuth out of range",
            ScoreConfig {
                azimuth_bins_deg: vec![0.0, 270.0],
                ..ScoreConfig::default()
            },
        ),
        (
            "distance inf",
            ScoreConfig {
                distance_bins_m: vec![5.0, f64::INFINITY],
                ..ScoreConfig::default()
            },
        ),
        ("known-limit NaN", bad_known),
    ] {
        assert!(
            matches!(score(&sc.stems, &id, &cfg), Err(ScoreError::Config(_))),
            "{name}"
        );
    }
}

#[test]
fn huge_normalization_guard_masks_everything_without_overflow() {
    let sc = scenario();
    let cfg = ScoreConfig {
        normalization_guard_s: 1e300,
        ..normalized_input()
    };
    let r = score(&sc.stems, &ducker(0), &cfg).unwrap();
    assert_eq!(r.attribution.normalization_db, None);
}

/// Stage with `latency` samples of buffering whose real processing is `real` taps and whose
/// reported [`FixedFilter`] is `model` (the `LinearModel::Filter` contract: latency is encoded
/// in `h`, so a correct model equals the real taps).
struct LatentFir {
    real: FilterStage,
    model: FixedFilter,
    latency: usize,
}

impl AudioStage for LatentFir {
    fn prepare(&mut self, sample_rate: u32, max_block: usize) {
        self.real.prepare(sample_rate, max_block);
    }
    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        self.real.process(left, right);
    }
    fn latency_samples(&self) -> usize {
        self.latency
    }
    fn reset(&mut self) {
        self.real.reset();
    }
    fn linear_model(&self) -> dsp_core::LinearModel<'_> {
        dsp_core::LinearModel::Filter(&self.model)
    }
}

struct LatentFirChain {
    model: Vec<f64>,
}

impl ChainFactory for LatentFirChain {
    fn build(&self, _: ChainVariant) -> Chain {
        // 4 samples of buffering, then FIR [0.5, 0.5]; followed by a gain so the filter's
        // latency must line up with a downstream trace.
        let real = vec![0.0, 0.0, 0.0, 0.0, 0.5, 0.5];
        Chain::new(vec![
            Box::new(LatentFir {
                real: FilterStage::new(FixedFilter::Fir(real)),
                model: FixedFilter::Fir(self.model.clone()),
                latency: 4,
            }),
            Box::new(Gain::new(-6.0)),
        ])
    }
}

#[test]
fn filter_stage_latency_is_encoded_in_its_taps() {
    let len = 2_048;
    let impulse = |at: usize| {
        let mut s = Stereo::zeros(len);
        s.left[at] = 1.0;
        s.right[at] = 0.5;
        s
    };
    let stems = [impulse(100), impulse(700)];
    let g = 10f64.powf(-6.0 / 20.0);

    // Contract-conforming model (h includes the 4-sample delay): compensated real and
    // attributed impulse responses match: 0.5 g at t and t + 1.
    let f = LatentFirChain {
        model: vec![0.0, 0.0, 0.0, 0.0, 0.5, 0.5],
    };
    let run = run_attributed(&f, ChainVariant::Processed, &stems, 1.0).unwrap();
    assert_eq!(run.latency_samples, 4);
    assert!(run.residual_db < -100.0, "{}", run.residual_db);
    let resp = |t: usize, i: usize| if i == t || i == t + 1 { 0.5 * g } else { 0.0 };
    for i in 0..len {
        for (k, t) in [100usize, 700].into_iter().enumerate() {
            assert!(
                (run.stems[k].left[i] - resp(t, i)).abs() < 1e-6,
                "stem {k} i={i}"
            );
        }
        let real = resp(100, i) + resp(700, i);
        assert!((run.mix_out.left[i] - real).abs() < 1e-6, "mix i={i}");
    }

    // A model that omits the latency (h = [0.5, 0.5]) is caught by the residual, not
    // silently misattributed.
    let f = LatentFirChain {
        model: vec![0.5, 0.5],
    };
    let run = run_attributed(&f, ChainVariant::Processed, &stems, 1.0).unwrap();
    assert!(run.residual_db > -20.0, "{}", run.residual_db);
}
