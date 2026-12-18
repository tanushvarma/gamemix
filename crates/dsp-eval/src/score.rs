//! Event-level metrics, stratification, thresholds and the pass rule (plan R2, R3).
//! Definitions and sign conventions: docs/metrics.md.

use std::collections::BTreeMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::attribution::{run_attributed, AttributionError, ChainFactory, ChainVariant, Stereo};
use crate::spatial::{ild_db, itd_us, ItdConfig};
use crate::stoi::stoi;
use crate::SAMPLE_RATE;

/// Report format version; bump on breaking changes to [`Report`].
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// What a stem contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StemRole {
    /// Self sounds (gunshots, footsteps of the player).
    #[serde(rename = "self")]
    SelfSound,
    /// Enemy sounds.
    Enemy,
    /// Ambient bed.
    Ambient,
    /// Voice chat.
    Voip,
}

/// One labelled event on a stem. Times are in input (unprocessed) seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventLabel {
    /// Onset, seconds.
    pub start_s: f64,
    /// Offset (exclusive), seconds.
    pub end_s: f64,
    /// Event class, e.g. `gunshot`, `running`, `walk`, `crouch`, `footstep`.
    pub class: String,
    /// Source azimuth, degrees (0 = ahead, 90 = side, 180 = behind; sign/side ignored).
    #[serde(default)]
    pub azimuth_deg: f64,
    /// Source distance, metres.
    #[serde(default)]
    pub distance_m: f64,
}

/// An isolated stem with its labels.
#[derive(Debug, Clone)]
pub struct Stem {
    /// Name used in reports.
    pub name: String,
    /// Role.
    pub role: StemRole,
    /// Audio at [`SAMPLE_RATE`].
    pub audio: Stereo,
    /// Labelled events.
    pub events: Vec<EventLabel>,
}

/// What processed levels are compared against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Baseline {
    /// The same chain with the self-attenuator disabled (plan R3). Static gains, filters and
    /// compressors common to both runs cancel.
    #[default]
    Reference,
    /// The unprocessed, latency-aligned input stem.
    Input,
}

/// Azimuth/distance stratum (bin centres).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StratumKey {
    /// Azimuth bin, degrees.
    pub azimuth_deg: f64,
    /// Distance bin, metres.
    pub distance_m: f64,
}

impl StratumKey {
    fn label(&self) -> String {
        format!("az{}_d{}", self.azimuth_deg, self.distance_m)
    }
}

/// Pass thresholds (plan R2). Data, not logic: every number lives here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Thresholds {
    /// Minimum median attenuation per self class, dB. Classes not listed are logged only.
    pub self_min_atten_db: BTreeMap<String, f64>,
    /// Maximum median enemy loss in the isolated regime, dB.
    pub enemy_isolated_max_loss_db: f64,
    /// Maximum median |dILD| of isolated enemies (and false-trigger runs), dB.
    pub enemy_max_abs_dild_db: f64,
    /// Maximum median |dITD| of isolated enemies (and false-trigger runs), microseconds.
    pub enemy_max_abs_ditd_us: f64,
    /// Median dSER in the overlap regime must be strictly greater than this, dB.
    pub overlap_min_dser_db: f64,
    /// Maximum median loss when the chain runs on enemy-only stems, dB.
    pub false_trigger_max_loss_db: f64,
    /// Minimum VoIP STOI delta (processed - baseline); `None` = logged only.
    pub voip_min_stoi_delta: Option<f64>,
    /// Strata whose enemy-loss checks are logged, not gated (known Phase-1 limits).
    pub known_limit_strata: Vec<StratumKey>,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            self_min_atten_db: BTreeMap::from([
                ("gunshot".to_owned(), 10.0),
                ("running".to_owned(), 4.0),
            ]),
            enemy_isolated_max_loss_db: 1.0,
            enemy_max_abs_dild_db: 0.5,
            enemy_max_abs_ditd_us: 20.0,
            overlap_min_dser_db: 0.0,
            false_trigger_max_loss_db: 1.0,
            voip_min_stoi_delta: None,
            // 0/180 deg are gated only at >= 10 m (plan R2).
            known_limit_strata: vec![
                StratumKey {
                    azimuth_deg: 0.0,
                    distance_m: 5.0,
                },
                StratumKey {
                    azimuth_deg: 180.0,
                    distance_m: 5.0,
                },
            ],
        }
    }
}

/// Scoring configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScoreConfig {
    /// Pass thresholds.
    pub thresholds: Thresholds,
    /// Comparison baseline for losses, attenuations, dSER, dILD and dITD.
    pub baseline: Baseline,
    /// GCC-PHAT settings.
    pub itd: ItdConfig,
    /// Azimuth bin centres, degrees (labels are folded to 0..=180 and snapped to nearest).
    pub azimuth_bins_deg: Vec<f64>,
    /// Distance bin centres, metres (snapped to nearest).
    pub distance_bins_m: Vec<f64>,
    /// Absolute sample value counted as hard clipping.
    pub clip_level: f64,
    /// Any clipped output sample fails the run (otherwise logged).
    pub fail_on_clipping: bool,
    /// Attribution residual above this (dB re processed mix) fails the run.
    pub max_residual_db: f64,
    /// Loudness normalisation (plan R3): remove the processed mix's level change against the
    /// baseline mix, measured as an energy ratio over samples outside every self-event
    /// window, from losses/attenuations/dSER. A global makeup gain or volume shift is then
    /// not counted as enemy loss, while the self duck itself is not credited back. The
    /// false-trigger pass is never normalised.
    pub loudness_normalize: bool,
    /// Every stratum must have at least one event (missing strata fail the run).
    pub require_full_coverage: bool,
    /// Run the false-trigger pass on enemy-only stems.
    pub false_trigger: bool,
}

impl Default for ScoreConfig {
    fn default() -> Self {
        Self {
            thresholds: Thresholds::default(),
            baseline: Baseline::Reference,
            itd: ItdConfig::default(),
            azimuth_bins_deg: vec![0.0, 45.0, 90.0, 135.0, 180.0],
            distance_bins_m: vec![5.0, 15.0, 25.0],
            clip_level: 1.0,
            fail_on_clipping: true,
            max_residual_db: -60.0,
            loudness_normalize: true,
            require_full_coverage: true,
            false_trigger: true,
        }
    }
}

impl ScoreConfig {
    fn stratum(&self, azimuth_deg: f64, distance_m: f64) -> StratumKey {
        let folded = azimuth_deg.rem_euclid(360.0);
        let folded = if folded > 180.0 {
            360.0 - folded
        } else {
            folded
        };
        StratumKey {
            azimuth_deg: nearest(&self.azimuth_bins_deg, folded),
            distance_m: nearest(&self.distance_bins_m, distance_m),
        }
    }

    fn all_strata(&self) -> Vec<StratumKey> {
        let mut out = Vec::new();
        for &a in &self.azimuth_bins_deg {
            for &d in &self.distance_bins_m {
                out.push(StratumKey {
                    azimuth_deg: a,
                    distance_m: d,
                });
            }
        }
        out
    }
}

fn nearest(bins: &[f64], v: f64) -> f64 {
    bins.iter()
        .copied()
        .min_by(|a, b| (a - v).abs().total_cmp(&(b - v).abs()))
        .unwrap_or(v)
}

/// Enemy event regime (plan R2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Regime {
    /// No labelled self event overlaps the enemy event.
    Isolated,
    /// At least one labelled self event overlaps it.
    Overlap,
}

/// Per-event result for a self event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfEventResult {
    /// Stem name.
    pub stem: String,
    /// Event index on the stem.
    pub index: usize,
    /// Class.
    pub class: String,
    /// Onset, s.
    pub start_s: f64,
    /// Offset, s.
    pub end_s: f64,
    /// Processed vs input, dB (raw).
    pub gain_vs_input_db: Option<f64>,
    /// Processed vs reference chain, dB (raw).
    pub gain_vs_reference_db: Option<f64>,
    /// Attenuation against the configured baseline (normalised if enabled), dB; positive =
    /// turned down.
    pub atten_db: Option<f64>,
    /// A clipped output sample falls in the event window.
    pub clipped: bool,
}

/// Per-event result for an enemy event (attributed from the mix, or from an enemy-only run in
/// the false-trigger pass).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnemyEventResult {
    /// Stem name.
    pub stem: String,
    /// Event index on the stem.
    pub index: usize,
    /// Class.
    pub class: String,
    /// Onset, s.
    pub start_s: f64,
    /// Offset, s.
    pub end_s: f64,
    /// Labelled azimuth, degrees.
    pub azimuth_deg: f64,
    /// Labelled distance, m.
    pub distance_m: f64,
    /// Stratum bin.
    pub stratum: StratumKey,
    /// Regime (always `isolated` in the false-trigger pass).
    pub regime: Regime,
    /// Processed vs input, dB (raw).
    pub gain_vs_input_db: Option<f64>,
    /// Processed vs reference chain, dB (raw).
    pub gain_vs_reference_db: Option<f64>,
    /// Loss against the configured baseline (normalised if enabled), dB; positive = lost.
    pub loss_db: Option<f64>,
    /// Overlap regime: self-stem gain over this event's window against the baseline, dB.
    pub self_gain_db: Option<f64>,
    /// Overlap regime: `enemy_gain_db - self_gain_db`; positive = improvement.
    pub dser_db: Option<f64>,
    /// ILD(processed) - ILD(baseline), dB.
    pub dild_db: Option<f64>,
    /// ITD(processed) - ITD(baseline), microseconds.
    pub ditd_us: Option<f64>,
    /// A clipped output sample falls in the event window.
    pub clipped: bool,
}

/// Comparison used by a [`Check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Comparison {
    /// value <= threshold.
    #[serde(rename = "<=")]
    Le,
    /// value >= threshold.
    #[serde(rename = ">=")]
    Ge,
    /// value > threshold.
    #[serde(rename = ">")]
    Gt,
}

impl Comparison {
    fn holds(self, value: f64, threshold: f64) -> bool {
        match self {
            Comparison::Le => value <= threshold,
            Comparison::Ge => value >= threshold,
            Comparison::Gt => value > threshold,
        }
    }
}

/// Outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Threshold met.
    Pass,
    /// Threshold missed.
    Fail,
    /// Reported, not gated.
    Logged,
    /// No events in this stratum.
    NoData,
}

/// One row of the pass/fail table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Check {
    /// Metric, e.g. `enemy_isolated_loss_db`.
    pub metric: String,
    /// Stratum label (`az90_d15`, a self class, or `all`).
    pub stratum: String,
    /// Events aggregated.
    pub n: usize,
    /// Aggregated value (median across events unless stated otherwise).
    pub value: Option<f64>,
    /// Comparison.
    pub comparison: Comparison,
    /// Threshold.
    pub threshold: f64,
    /// Outcome.
    pub status: Status,
}

/// Attribution sanity summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttributionSummary {
    /// Worst residual over every chain run (mix and false-trigger), dB; `None` = exact.
    pub worst_residual_db: Option<f64>,
    /// Limit from the config.
    pub max_residual_db: f64,
    /// Level offset added to processed gains by loudness normalisation, dB (0 if disabled).
    pub normalization_db: f64,
}

/// Hard-clipping summary (plan R3: flagged separately; attribution cannot model clipping).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClippingSummary {
    /// Processed mix output samples at/above the clip level (either channel).
    pub output_clipped_samples: usize,
    /// First such sample, seconds (input time).
    pub first_output_clipped_s: Option<f64>,
    /// Reference-chain output samples at/above the clip level.
    pub reference_output_clipped_samples: usize,
    /// Input mix samples at/above the clip level (a mixing error upstream).
    pub input_clipped_samples: usize,
}

/// VoIP intelligibility (STOI on the mid downmix).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoipResult {
    /// STOI(clean VoIP, processed mix output).
    pub stoi_processed_mix: Option<f64>,
    /// STOI(clean VoIP, baseline: reference mix output, or the input mix).
    pub stoi_baseline_mix: Option<f64>,
    /// `stoi_processed_mix - stoi_baseline_mix`.
    pub stoi_delta: Option<f64>,
    /// STOI(clean VoIP, attributed processed VoIP stem): damage from gain alone.
    pub stoi_attributed: Option<f64>,
}

/// Full scoring report (serialised to JSON by `dsp-eval score`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// [`REPORT_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Chain description.
    pub chain: String,
    /// Sample rate.
    pub sample_rate: u32,
    /// Frames per stem.
    pub frames: usize,
    /// Processed chain latency (compensated everywhere).
    pub latency_samples: usize,
    /// Reference chain latency (compensated everywhere).
    pub reference_latency_samples: usize,
    /// Configuration used.
    pub config: ScoreConfig,
    /// Attribution sanity.
    pub attribution: AttributionSummary,
    /// Clipping flags.
    pub clipping: ClippingSummary,
    /// Self events.
    pub self_events: Vec<SelfEventResult>,
    /// Enemy events attributed from the mix.
    pub enemy_events: Vec<EnemyEventResult>,
    /// Enemy events from enemy-only runs.
    pub false_trigger_events: Vec<EnemyEventResult>,
    /// VoIP intelligibility, if a VoIP stem exists.
    pub voip: Option<VoipResult>,
    /// Pass/fail table (per stratum medians).
    pub checks: Vec<Check>,
    /// Every gated check passed (and coverage complete, if required).
    pub pass: bool,
}

/// Scoring failures (bad input, not threshold misses).
#[derive(Debug, thiserror::Error)]
pub enum ScoreError {
    /// Attribution refused.
    #[error(transparent)]
    Attribution(#[from] AttributionError),
    /// A label is malformed.
    #[error("stem {stem:?} event {index}: {reason}")]
    BadEvent {
        /// Stem name.
        stem: String,
        /// Event index.
        index: usize,
        /// Problem.
        reason: String,
    },
    /// Configuration is unusable.
    #[error("invalid score config: {0}")]
    Config(String),
}

fn window(ev: &EventLabel, len: usize) -> Range<usize> {
    let sr = SAMPLE_RATE as f64;
    let s = ((ev.start_s * sr).round().max(0.0) as usize).min(len);
    let e = ((ev.end_s * sr).round().max(0.0) as usize).min(len);
    s..e.max(s)
}

fn ratio_db(num: f64, den: f64) -> Option<f64> {
    (num > 0.0 && den > 0.0).then(|| 10.0 * (num / den).log10())
}

fn overlaps(a: &EventLabel, b: &EventLabel) -> bool {
    a.start_s < b.end_s && b.start_s < a.end_s
}

/// Median of the finite values; `None` if there are none.
pub fn median(values: impl IntoIterator<Item = Option<f64>>) -> Option<f64> {
    let mut v: Vec<f64> = values
        .into_iter()
        .flatten()
        .filter(|x| x.is_finite())
        .collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let m = v.len() / 2;
    Some(if v.len() % 2 == 1 {
        v[m]
    } else {
        0.5 * (v[m - 1] + v[m])
    })
}

struct Cues {
    dild_db: Option<f64>,
    ditd_us: Option<f64>,
}

fn cues(processed: &Stereo, baseline: &Stereo, w: Range<usize>, cfg: &ItdConfig) -> Cues {
    let p = (&processed.left[w.clone()], &processed.right[w.clone()]);
    let b = (&baseline.left[w.clone()], &baseline.right[w]);
    let d = |x: Option<f64>, y: Option<f64>| Some(x? - y?);
    Cues {
        dild_db: d(ild_db(p.0, p.1), ild_db(b.0, b.1)),
        ditd_us: d(
            itd_us(p.0, p.1, SAMPLE_RATE, cfg),
            itd_us(b.0, b.1, SAMPLE_RATE, cfg),
        ),
    }
}

fn validate(stems: &[Stem], cfg: &ScoreConfig) -> Result<(), ScoreError> {
    if cfg.azimuth_bins_deg.is_empty() || cfg.distance_bins_m.is_empty() {
        return Err(ScoreError::Config("strata bins must not be empty".into()));
    }
    if !(cfg.itd.band_lo_hz > 0.0
        && cfg.itd.band_hi_hz > cfg.itd.band_lo_hz
        && cfg.itd.band_hi_hz < SAMPLE_RATE as f64 / 2.0
        && cfg.itd.max_itd_us > 0.0
        && (0.0..=1.0).contains(&cfg.itd.taper))
    {
        return Err(ScoreError::Config(
            "itd needs 0 < band_lo_hz < band_hi_hz < Nyquist, max_itd_us > 0, 0 <= taper <= 1"
                .into(),
        ));
    }
    for s in stems {
        for (index, ev) in s.events.iter().enumerate() {
            let bad = |reason: &str| ScoreError::BadEvent {
                stem: s.name.clone(),
                index,
                reason: reason.to_owned(),
            };
            if !(ev.start_s.is_finite()
                && ev.end_s.is_finite()
                && ev.azimuth_deg.is_finite()
                && ev.distance_m.is_finite())
            {
                return Err(bad("non-finite field"));
            }
            if ev.start_s < 0.0 || ev.end_s <= ev.start_s {
                return Err(bad("need 0 <= start_s < end_s"));
            }
            if window(ev, s.audio.len()).is_empty() {
                return Err(bad("event lies outside the audio"));
            }
        }
    }
    Ok(())
}

/// Score `stems` (mixed by summation) through `factory` (plan R2/R3).
pub fn score(
    stems: &[Stem],
    factory: &dyn ChainFactory,
    cfg: &ScoreConfig,
) -> Result<Report, ScoreError> {
    validate(stems, cfg)?;
    let audio: Vec<Stereo> = stems.iter().map(|s| s.audio.clone()).collect();
    let processed = run_attributed(factory, ChainVariant::Processed, &audio, cfg.clip_level)?;
    let reference = run_attributed(factory, ChainVariant::Reference, &audio, cfg.clip_level)?;
    let len = processed.mix_out.len();
    let mut residuals = vec![processed.residual_db, reference.residual_db];

    let base_stem = |i: usize| -> &Stereo {
        match cfg.baseline {
            Baseline::Reference => &reference.stems[i],
            Baseline::Input => &audio[i],
        }
    };
    let mut mix_in = Stereo::zeros(len);
    for a in &audio {
        mix_in.add(a);
    }
    let base_mix = match cfg.baseline {
        Baseline::Reference => &reference.mix_out,
        Baseline::Input => &mix_in,
    };
    let normalization_db = if cfg.loudness_normalize {
        let mut self_mask = vec![false; len];
        for s in stems.iter().filter(|s| s.role == StemRole::SelfSound) {
            for ev in &s.events {
                self_mask[window(ev, len)].fill(true);
            }
        }
        let outside = |x: &Stereo| -> f64 {
            (0..len)
                .filter(|&i| !self_mask[i])
                .map(|i| x.left[i] * x.left[i] + x.right[i] * x.right[i])
                .sum()
        };
        ratio_db(outside(base_mix), outside(&processed.mix_out)).unwrap_or(0.0)
    } else {
        0.0
    };

    let clipped_in = |w: &Range<usize>, clipped: &[usize]| {
        let i = clipped.partition_point(|&c| c < w.start);
        i < clipped.len() && clipped[i] < w.end
    };
    let gains = |i: usize, w: Range<usize>| {
        let e = processed.stems[i].energy(w.clone());
        (
            ratio_db(e, audio[i].energy(w.clone())),
            ratio_db(e, reference.stems[i].energy(w.clone())),
            ratio_db(e, base_stem(i).energy(w)).map(|g| g + normalization_db),
        )
    };

    // Self events and the combined self stem (for dSER).
    let self_idx: Vec<usize> = (0..stems.len())
        .filter(|&i| stems[i].role == StemRole::SelfSound)
        .collect();
    let self_labels: Vec<&EventLabel> = self_idx
        .iter()
        .flat_map(|&i| stems[i].events.iter())
        .collect();
    let mut self_proc = Stereo::zeros(len);
    let mut self_base = Stereo::zeros(len);
    for &i in &self_idx {
        self_proc.add(&processed.stems[i]);
        self_base.add(base_stem(i));
    }

    let mut self_events = Vec::new();
    for &i in &self_idx {
        for (index, ev) in stems[i].events.iter().enumerate() {
            let w = window(ev, len);
            let (gi, gr, gb) = gains(i, w.clone());
            self_events.push(SelfEventResult {
                stem: stems[i].name.clone(),
                index,
                class: ev.class.to_lowercase(),
                start_s: ev.start_s,
                end_s: ev.end_s,
                gain_vs_input_db: gi,
                gain_vs_reference_db: gr,
                atten_db: gb.map(|g| -g),
                clipped: clipped_in(&w, &processed.output_clipped),
            });
        }
    }

    let mut enemy_events = Vec::new();
    for (i, stem) in stems.iter().enumerate() {
        if stem.role != StemRole::Enemy {
            continue;
        }
        for (index, ev) in stem.events.iter().enumerate() {
            let w = window(ev, len);
            let (gi, gr, gb) = gains(i, w.clone());
            let regime = if self_labels.iter().any(|s| overlaps(s, ev)) {
                Regime::Overlap
            } else {
                Regime::Isolated
            };
            let (self_gain_db, dser_db) = if regime == Regime::Overlap {
                let sg = ratio_db(self_proc.energy(w.clone()), self_base.energy(w.clone()))
                    .map(|g| g + normalization_db);
                (sg, gb.zip(sg).map(|(e, s)| e - s))
            } else {
                (None, None)
            };
            let c = cues(&processed.stems[i], base_stem(i), w.clone(), &cfg.itd);
            enemy_events.push(EnemyEventResult {
                stem: stem.name.clone(),
                index,
                class: ev.class.clone(),
                start_s: ev.start_s,
                end_s: ev.end_s,
                azimuth_deg: ev.azimuth_deg,
                distance_m: ev.distance_m,
                stratum: cfg.stratum(ev.azimuth_deg, ev.distance_m),
                regime,
                gain_vs_input_db: gi,
                gain_vs_reference_db: gr,
                loss_db: gb.map(|g| -g),
                self_gain_db,
                dser_db,
                dild_db: c.dild_db,
                ditd_us: c.ditd_us,
                clipped: clipped_in(&w, &processed.output_clipped),
            });
        }
    }

    // False-trigger pass: the real chain output for each enemy stem on its own.
    let mut false_trigger_events = Vec::new();
    if cfg.false_trigger {
        for (i, stem) in stems.iter().enumerate() {
            if stem.role != StemRole::Enemy || stem.events.is_empty() {
                continue;
            }
            let one = std::slice::from_ref(&audio[i]);
            let p = run_attributed(factory, ChainVariant::Processed, one, cfg.clip_level)?;
            let r = run_attributed(factory, ChainVariant::Reference, one, cfg.clip_level)?;
            residuals.push(p.residual_db);
            residuals.push(r.residual_db);
            let base = match cfg.baseline {
                Baseline::Reference => &r.mix_out,
                Baseline::Input => &audio[i],
            };
            for (index, ev) in stem.events.iter().enumerate() {
                let w = window(ev, len);
                let e = p.mix_out.energy(w.clone());
                let c = cues(&p.mix_out, base, w.clone(), &cfg.itd);
                false_trigger_events.push(EnemyEventResult {
                    stem: stem.name.clone(),
                    index,
                    class: ev.class.clone(),
                    start_s: ev.start_s,
                    end_s: ev.end_s,
                    azimuth_deg: ev.azimuth_deg,
                    distance_m: ev.distance_m,
                    stratum: cfg.stratum(ev.azimuth_deg, ev.distance_m),
                    regime: Regime::Isolated,
                    gain_vs_input_db: ratio_db(e, audio[i].energy(w.clone())),
                    gain_vs_reference_db: ratio_db(e, r.mix_out.energy(w.clone())),
                    loss_db: ratio_db(e, base.energy(w.clone())).map(|g| -g),
                    self_gain_db: None,
                    dser_db: None,
                    dild_db: c.dild_db,
                    ditd_us: c.ditd_us,
                    clipped: clipped_in(&w, &p.output_clipped),
                });
            }
        }
    }

    // VoIP: STOI on the mid downmix against the clean VoIP stem(s).
    let voip_idx: Vec<usize> = (0..stems.len())
        .filter(|&i| stems[i].role == StemRole::Voip)
        .collect();
    let voip = (!voip_idx.is_empty()).then(|| {
        let mut clean = Stereo::zeros(len);
        let mut attributed = Stereo::zeros(len);
        for &i in &voip_idx {
            clean.add(&audio[i]);
            attributed.add(&processed.stems[i]);
        }
        let clean = clean.mid();
        let s = |y: &Stereo| stoi(&clean, &y.mid(), SAMPLE_RATE).ok();
        let p = s(&processed.mix_out);
        let b = s(base_mix);
        VoipResult {
            stoi_processed_mix: p,
            stoi_baseline_mix: b,
            stoi_delta: p.zip(b).map(|(p, b)| p - b),
            stoi_attributed: s(&attributed),
        }
    });

    let worst_residual = residuals
        .iter()
        .copied()
        .filter(|r| r.is_finite())
        .fold(None, |acc: Option<f64>, r| {
            Some(acc.map_or(r, |a| a.max(r)))
        });

    let clipping = ClippingSummary {
        output_clipped_samples: processed.output_clipped.len(),
        first_output_clipped_s: processed
            .output_clipped
            .first()
            .map(|&i| i as f64 / SAMPLE_RATE as f64),
        reference_output_clipped_samples: reference.output_clipped.len(),
        input_clipped_samples: processed.input_clipped.len(),
    };

    let checks = build_checks(
        cfg,
        worst_residual,
        &clipping,
        &self_events,
        &enemy_events,
        &false_trigger_events,
        voip.as_ref(),
    );
    let pass = checks.iter().all(|c| match c.status {
        Status::Fail => false,
        Status::NoData => !cfg.require_full_coverage,
        Status::Pass | Status::Logged => true,
    });

    Ok(Report {
        schema_version: REPORT_SCHEMA_VERSION,
        chain: factory.describe(),
        sample_rate: SAMPLE_RATE,
        frames: len,
        latency_samples: processed.latency_samples,
        reference_latency_samples: reference.latency_samples,
        config: cfg.clone(),
        attribution: AttributionSummary {
            worst_residual_db: worst_residual,
            max_residual_db: cfg.max_residual_db,
            normalization_db,
        },
        clipping,
        self_events,
        enemy_events,
        false_trigger_events,
        voip,
        checks,
        pass,
    })
}

fn check(
    metric: &str,
    stratum: String,
    n: usize,
    value: Option<f64>,
    comparison: Comparison,
    threshold: f64,
    gated: bool,
) -> Check {
    let status = match value {
        None => Status::NoData,
        Some(_) if !gated => Status::Logged,
        Some(v) if comparison.holds(v, threshold) => Status::Pass,
        Some(_) => Status::Fail,
    };
    Check {
        metric: metric.to_owned(),
        stratum,
        n,
        value,
        comparison,
        threshold,
        status,
    }
}

fn enemy_stratum_checks(
    out: &mut Vec<Check>,
    prefix: &str,
    cfg: &ScoreConfig,
    events: &[&EnemyEventResult],
    max_loss_db: f64,
) {
    let t = &cfg.thresholds;
    for key in cfg.all_strata() {
        let ev: Vec<_> = events.iter().filter(|e| e.stratum == key).collect();
        let n = ev.len();
        let known_limit = t.known_limit_strata.contains(&key);
        out.push(check(
            &format!("{prefix}_loss_db"),
            key.label(),
            n,
            median(ev.iter().map(|e| e.loss_db)),
            Comparison::Le,
            max_loss_db,
            !known_limit,
        ));
        out.push(check(
            &format!("{prefix}_abs_dild_db"),
            key.label(),
            n,
            median(ev.iter().map(|e| e.dild_db.map(f64::abs))),
            Comparison::Le,
            t.enemy_max_abs_dild_db,
            true,
        ));
        out.push(check(
            &format!("{prefix}_abs_ditd_us"),
            key.label(),
            n,
            median(ev.iter().map(|e| e.ditd_us.map(f64::abs))),
            Comparison::Le,
            t.enemy_max_abs_ditd_us,
            true,
        ));
    }
}

fn build_checks(
    cfg: &ScoreConfig,
    worst_residual: Option<f64>,
    clipping: &ClippingSummary,
    self_events: &[SelfEventResult],
    enemy_events: &[EnemyEventResult],
    false_trigger_events: &[EnemyEventResult],
    voip: Option<&VoipResult>,
) -> Vec<Check> {
    let t = &cfg.thresholds;
    let mut out = Vec::new();

    // Attribution exactness: an exact run has no residual at all (None -> -inf, passes).
    out.push(check(
        "attribution_residual_db",
        "all".into(),
        0,
        Some(worst_residual.unwrap_or(f64::NEG_INFINITY)),
        Comparison::Le,
        cfg.max_residual_db,
        true,
    ));
    out.push(check(
        "output_clipped_samples",
        "all".into(),
        clipping.output_clipped_samples,
        Some(clipping.output_clipped_samples as f64),
        Comparison::Le,
        0.0,
        cfg.fail_on_clipping,
    ));

    let mut classes: Vec<String> = t.self_min_atten_db.keys().cloned().collect();
    for e in self_events {
        if !classes.contains(&e.class) {
            classes.push(e.class.clone());
        }
    }
    for class in classes {
        let ev: Vec<_> = self_events.iter().filter(|e| e.class == class).collect();
        let threshold = t.self_min_atten_db.get(&class).copied();
        out.push(check(
            "self_atten_db",
            class,
            ev.len(),
            median(ev.iter().map(|e| e.atten_db)),
            Comparison::Ge,
            threshold.unwrap_or(0.0),
            threshold.is_some(),
        ));
    }

    let isolated: Vec<_> = enemy_events
        .iter()
        .filter(|e| e.regime == Regime::Isolated)
        .collect();
    enemy_stratum_checks(
        &mut out,
        "enemy_isolated",
        cfg,
        &isolated,
        t.enemy_isolated_max_loss_db,
    );

    for key in cfg.all_strata() {
        let ev: Vec<_> = enemy_events
            .iter()
            .filter(|e| e.regime == Regime::Overlap && e.stratum == key)
            .collect();
        out.push(check(
            "overlap_dser_db",
            key.label(),
            ev.len(),
            median(ev.iter().map(|e| e.dser_db)),
            Comparison::Gt,
            t.overlap_min_dser_db,
            true,
        ));
    }

    if cfg.false_trigger {
        let ft: Vec<_> = false_trigger_events.iter().collect();
        enemy_stratum_checks(
            &mut out,
            "false_trigger",
            cfg,
            &ft,
            t.false_trigger_max_loss_db,
        );
    }

    if let Some(v) = voip {
        out.push(check(
            "voip_stoi_delta",
            "all".into(),
            1,
            v.stoi_delta,
            Comparison::Ge,
            t.voip_min_stoi_delta.unwrap_or(0.0),
            t.voip_min_stoi_delta.is_some(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_ignores_missing_and_averages_even_counts() {
        assert_eq!(median([Some(3.0), None, Some(1.0), Some(2.0)]), Some(2.0));
        assert_eq!(median([Some(4.0), Some(1.0)]), Some(2.5));
        assert_eq!(median([None, Some(f64::NAN)]), None);
    }

    #[test]
    fn strata_fold_azimuth_and_snap_to_bins() {
        let cfg = ScoreConfig::default();
        let k = |a, d| cfg.stratum(a, d);
        assert_eq!(k(-90.0, 14.0), k(90.0, 15.0));
        assert_eq!(k(270.0, 15.0).azimuth_deg, 90.0);
        assert_eq!(k(200.0, 22.0).azimuth_deg, 180.0);
        assert_eq!(k(200.0, 22.0).distance_m, 25.0);
        assert_eq!(k(30.0, 1.0).azimuth_deg, 45.0);
        assert_eq!(k(30.0, 1.0).distance_m, 5.0);
    }

    #[test]
    fn checks_respect_gating_and_comparisons() {
        let c = check("m", "s".into(), 1, Some(1.0), Comparison::Le, 1.0, true);
        assert_eq!(c.status, Status::Pass);
        let c = check("m", "s".into(), 1, Some(0.0), Comparison::Gt, 0.0, true);
        assert_eq!(c.status, Status::Fail);
        let c = check("m", "s".into(), 1, Some(9.0), Comparison::Le, 1.0, false);
        assert_eq!(c.status, Status::Logged);
        let c = check("m", "s".into(), 0, None, Comparison::Le, 1.0, true);
        assert_eq!(c.status, Status::NoData);
    }

    #[test]
    fn config_round_trips_through_toml_with_partial_overrides() {
        let cfg: ScoreConfig = toml::from_str(
            "baseline = \"input\"\n[thresholds]\nenemy_isolated_max_loss_db = 2.0\n",
        )
        .unwrap();
        assert_eq!(cfg.baseline, Baseline::Input);
        assert_eq!(cfg.thresholds.enemy_isolated_max_loss_db, 2.0);
        assert_eq!(cfg.thresholds.self_min_atten_db["gunshot"], 10.0);
        assert!(toml::from_str::<ScoreConfig>("bogus = 1").is_err());
    }
}
