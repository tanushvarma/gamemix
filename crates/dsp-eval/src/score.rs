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
    /// The same chain with the self-attenuator disabled (plan R3). Only static gains and fixed
    /// linear filters common to both runs cancel exactly; signal-dependent stages
    /// (compressors, limiters) see a different input once the self-attenuator acts, so their
    /// gain differs between the runs and is counted.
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
    /// Strata whose enemy-loss and overlap-dSER checks are logged, not gated (known Phase-1
    /// limits). Their dILD/dITD checks stay gated.
    pub known_limit_strata: Vec<StratumKey>,
    /// Maximum |loudness normalisation offset|, dB, when normalisation is enabled; `None` =
    /// logged only.
    pub max_abs_normalization_db: Option<f64>,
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
            max_abs_normalization_db: None,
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
    /// Loudness normalisation (plan R3), mainly for [`Baseline::Input`]: measure the
    /// processed mix's level change against the baseline mix, `N`, and report
    /// loudness-normalised attenuations/losses (`*_normalized_db`) next to the raw ones.
    /// Normalised values are logged only; every gate uses raw values, so `N` can never hide
    /// damage. `N` is measured over samples outside every self-event window widened by
    /// `normalization_guard_s` on both sides and outside every enemy event in a known-limit
    /// stratum. Off by default.
    pub loudness_normalize: bool,
    /// Guard margin around self events excluded from the normalisation measurement, seconds
    /// (covers attenuator attack/release tails).
    pub normalization_guard_s: f64,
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
            loudness_normalize: false,
            normalization_guard_s: 0.25,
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

/// Nearest bin centre; exact ties go to the larger bin (e.g. 10 m between 5 and 15 m -> 15 m,
/// which is the gated side for the known-limit strata).
fn nearest(bins: &[f64], v: f64) -> f64 {
    let mut best: Option<f64> = None;
    for &b in bins {
        best = match best {
            None => Some(b),
            Some(c) => {
                let (db, dc) = ((b - v).abs(), (c - v).abs());
                Some(if db < dc || (db == dc && b > c) { b } else { c })
            }
        };
    }
    best.unwrap_or(v)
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
    /// Attenuation against the configured baseline (raw, gated), dB; positive = turned down.
    /// A muted event reads as `-FLOOR_DB` (120 dB) attenuation.
    pub atten_db: Option<f64>,
    /// `atten_db` minus the loudness normalisation offset (logged only; `None` if disabled).
    pub atten_normalized_db: Option<f64>,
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
    /// Loss against the configured baseline (raw, gated), dB; positive = lost. A muted event
    /// reads as `-FLOOR_DB` (120 dB) loss.
    pub loss_db: Option<f64>,
    /// `loss_db` minus the loudness normalisation offset (logged only; `None` if disabled or
    /// in the false-trigger pass).
    pub loss_normalized_db: Option<f64>,
    /// Overlap regime: self-stem gain over this event's window against the baseline, dB.
    pub self_gain_db: Option<f64>,
    /// Overlap regime: `enemy_gain_db - self_gain_db`; positive = improvement.
    /// Unaffected by loudness normalisation (a common offset cancels).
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
    /// No events in this group.
    NoData,
    /// Events exist but the metric is undefined for all of them (e.g. silent baseline, no
    /// energy in the ITD band, STOI too short).
    Unmeasurable,
}

/// One row of the pass/fail table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Check {
    /// Metric, e.g. `enemy_isolated_loss_db`.
    pub metric: String,
    /// Stratum label (`az90_d15`, a self class, or `all`).
    pub stratum: String,
    /// Events in the group.
    pub events: usize,
    /// Values actually aggregated (events whose metric is defined).
    pub n: usize,
    /// Aggregated value (median across events unless stated otherwise).
    pub value: Option<f64>,
    /// Comparison.
    pub comparison: Comparison,
    /// Threshold.
    pub threshold: f64,
    /// Outcome.
    pub status: Status,
    /// Disambiguates a `null` value: `exact` (attribution residual is exactly zero) or
    /// `non_finite` (NaN/inf output or residual).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// This row fails the run: a gated `fail`, a gated `unmeasurable`, or a gated `no_data`
    /// where data is required.
    pub fails_run: bool,
}

/// Attribution sanity summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttributionSummary {
    /// Worst finite residual over every chain run (mix and false-trigger), dB; `None` when
    /// every run is exact or a run is non-finite (see `exact` / `non_finite`).
    pub worst_residual_db: Option<f64>,
    /// Every run's attributed stems sum to its output exactly.
    pub exact: bool,
    /// Some run produced a NaN/inf output sample or residual (always fails).
    pub non_finite: bool,
    /// Non-finite output samples over every run.
    pub non_finite_output_samples: usize,
    /// Limit from the config.
    pub max_residual_db: f64,
    /// Loudness normalisation offset `N`, dB, added to processed gains in the
    /// `*_normalized_db` fields; `None` if disabled or unmeasurable (no usable samples).
    pub normalization_db: Option<f64>,
}

/// Hard-clipping summary (plan R3: flagged separately; attribution cannot model clipping).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClippingSummary {
    /// Processed mix output samples at/above the clip level (either channel).
    pub output_clipped_samples: usize,
    /// First such sample, seconds (input time).
    pub first_output_clipped_s: Option<f64>,
    /// Output samples at/above the clip level over every false-trigger run (processed and
    /// reference chains).
    pub false_trigger_output_clipped_samples: usize,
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

/// Lowest gain an event can read, dB. A processed event that is silent (or 120 dB down)
/// against an audible baseline reads exactly this, so it fails loss checks instead of being
/// dropped as undefined.
pub const FLOOR_DB: f64 = -120.0;

/// Event gain `10 log10(num / den)` floored at [`FLOOR_DB`]. `None` (unmeasurable) only when
/// the baseline `den` is silent; a non-finite `num` yields NaN, which fails every check.
fn ratio_db(num: f64, den: f64) -> Option<f64> {
    if !num.is_finite() {
        return Some(f64::NAN);
    }
    if !(den.is_finite() && den > 0.0) {
        return None;
    }
    Some(if num > 0.0 {
        (10.0 * (num / den).log10()).max(FLOOR_DB)
    } else {
        FLOOR_DB
    })
}

fn overlaps(a: &EventLabel, b: &EventLabel) -> bool {
    a.start_s < b.end_s && b.start_s < a.end_s
}

/// Median of the defined (`Some`) values; `None` if there are none. Infinite values take
/// part like any other; any NaN makes the median NaN, so it fails every comparison.
pub fn median(values: impl IntoIterator<Item = Option<f64>>) -> Option<f64> {
    aggregate(values).0
}

/// [`median`] together with the number of values it aggregated.
fn aggregate(values: impl IntoIterator<Item = Option<f64>>) -> (Option<f64>, usize) {
    let mut v: Vec<f64> = values.into_iter().flatten().collect();
    let n = v.len();
    if n == 0 {
        return (None, 0);
    }
    if v.iter().any(|x| x.is_nan()) {
        return (Some(f64::NAN), n);
    }
    v.sort_by(f64::total_cmp);
    let m = n / 2;
    let med = if n % 2 == 1 {
        v[m]
    } else {
        0.5 * (v[m - 1] + v[m])
    };
    (Some(med), n)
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
    // Non-finite centres would make `nearest` pick an arbitrary bin and label strata "NaN".
    if !cfg
        .azimuth_bins_deg
        .iter()
        .all(|a| a.is_finite() && (0.0..=180.0).contains(a))
    {
        return Err(ScoreError::Config(
            "azimuth_bins_deg must be finite and within 0..=180 (azimuth is folded)".into(),
        ));
    }
    if !cfg
        .distance_bins_m
        .iter()
        .all(|d| d.is_finite() && *d > 0.0)
    {
        return Err(ScoreError::Config(
            "distance_bins_m must be finite and > 0".into(),
        ));
    }
    if let Some(k) = cfg
        .thresholds
        .known_limit_strata
        .iter()
        .find(|k| !(k.azimuth_deg.is_finite() && k.distance_m.is_finite()))
    {
        return Err(ScoreError::Config(format!(
            "known_limit_strata entry {k:?} is not finite"
        )));
    }
    if !(cfg.normalization_guard_s.is_finite() && cfg.normalization_guard_s >= 0.0) {
        return Err(ScoreError::Config(
            "normalization_guard_s must be finite and >= 0".into(),
        ));
    }
    let mut keys: Vec<String> = cfg
        .thresholds
        .self_min_atten_db
        .keys()
        .map(|k| k.to_lowercase())
        .collect();
    keys.sort_unstable();
    if let Some(w) = keys.windows(2).find(|w| w[0] == w[1]) {
        return Err(ScoreError::Config(format!(
            "self_min_atten_db has duplicate class {:?} (keys are case-insensitive)",
            w[0]
        )));
    }
    if !(cfg.itd.band_lo_hz > 0.0
        && cfg.itd.band_hi_hz > cfg.itd.band_lo_hz
        && cfg.itd.band_hi_hz < SAMPLE_RATE as f64 / 2.0
        && cfg.itd.max_itd_us.is_finite()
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
    let mut non_finite_samples = processed.output_non_finite + reference.output_non_finite;
    let mut ft_clipped = 0usize;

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
        // `as usize` saturates, so a huge (finite) guard masks everything rather than wrapping.
        let guard = (cfg.normalization_guard_s * SAMPLE_RATE as f64).round() as usize;
        let mut mask = vec![false; len];
        for s in stems {
            for ev in &s.events {
                let w = window(ev, len);
                let known_limit = || {
                    cfg.thresholds
                        .known_limit_strata
                        .contains(&cfg.stratum(ev.azimuth_deg, ev.distance_m))
                };
                match s.role {
                    StemRole::SelfSound => mask
                        [w.start.saturating_sub(guard)..w.end.saturating_add(guard).min(len)]
                        .fill(true),
                    StemRole::Enemy if known_limit() => mask[w].fill(true),
                    _ => {}
                }
            }
        }
        let outside = |x: &Stereo| -> f64 {
            (0..len)
                .filter(|&i| !mask[i])
                .map(|i| x.left[i] * x.left[i] + x.right[i] * x.right[i])
                .sum()
        };
        let (b, p) = (outside(base_mix), outside(&processed.mix_out));
        (b.is_finite() && p.is_finite() && b > 0.0 && p > 0.0).then(|| 10.0 * (b / p).log10())
    } else {
        None
    };
    let normalized = |raw: Option<f64>| -> Option<f64> { Some(raw? - normalization_db?) };

    let clipped_in = |w: &Range<usize>, clipped: &[usize]| {
        let i = clipped.partition_point(|&c| c < w.start);
        i < clipped.len() && clipped[i] < w.end
    };
    let gains = |i: usize, w: Range<usize>| {
        let e = processed.stems[i].energy(w.clone());
        (
            ratio_db(e, audio[i].energy(w.clone())),
            ratio_db(e, reference.stems[i].energy(w.clone())),
            ratio_db(e, base_stem(i).energy(w)),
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
                atten_normalized_db: normalized(gb.map(|g| -g)),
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
                let sg = ratio_db(self_proc.energy(w.clone()), self_base.energy(w.clone()));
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
                loss_normalized_db: normalized(gb.map(|g| -g)),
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
            non_finite_samples += p.output_non_finite + r.output_non_finite;
            ft_clipped += p.output_clipped.len() + r.output_clipped.len();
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
                    loss_normalized_db: None,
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

    let non_finite =
        non_finite_samples > 0 || residuals.iter().any(|r| r.is_nan() || *r == f64::INFINITY);
    let worst_residual = residuals
        .iter()
        .copied()
        .filter(|r| r.is_finite())
        .reduce(f64::max);
    let attribution = AttributionSummary {
        worst_residual_db: if non_finite { None } else { worst_residual },
        exact: !non_finite && worst_residual.is_none(),
        non_finite,
        non_finite_output_samples: non_finite_samples,
        max_residual_db: cfg.max_residual_db,
        normalization_db,
    };

    let clipping = ClippingSummary {
        output_clipped_samples: processed.output_clipped.len(),
        first_output_clipped_s: processed
            .output_clipped
            .first()
            .map(|&i| i as f64 / SAMPLE_RATE as f64),
        false_trigger_output_clipped_samples: ft_clipped,
        reference_output_clipped_samples: reference.output_clipped.len(),
        input_clipped_samples: processed.input_clipped.len(),
    };

    let checks = build_checks(
        cfg,
        &attribution,
        &clipping,
        &self_events,
        &enemy_events,
        &false_trigger_events,
        voip.as_ref(),
    );
    let pass = checks.iter().all(|c| !c.fails_run);

    Ok(Report {
        schema_version: REPORT_SCHEMA_VERSION,
        chain: factory.describe(),
        sample_rate: SAMPLE_RATE,
        frames: len,
        latency_samples: processed.latency_samples,
        reference_latency_samples: reference.latency_samples,
        config: cfg.clone(),
        attribution,
        clipping,
        self_events,
        enemy_events,
        false_trigger_events,
        voip,
        checks,
        pass,
    })
}

/// Whether a check gates the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Reported only; never fails the run (not even on missing data).
    Logged,
    /// Fails the run on a miss or when unmeasurable; on `no_data` only if `needs_data`.
    Gated { needs_data: bool },
}

fn check(
    metric: &str,
    stratum: String,
    events: usize,
    (value, n): (Option<f64>, usize),
    comparison: Comparison,
    threshold: f64,
    gate: Gate,
) -> Check {
    let status = match value {
        _ if events == 0 => Status::NoData,
        None => Status::Unmeasurable,
        Some(_) if gate == Gate::Logged => Status::Logged,
        Some(v) if comparison.holds(v, threshold) => Status::Pass,
        Some(_) => Status::Fail,
    };
    let fails_run = match (status, gate) {
        (_, Gate::Logged) | (Status::Pass | Status::Logged, _) => false,
        (Status::NoData, Gate::Gated { needs_data }) => needs_data,
        (Status::Fail | Status::Unmeasurable, _) => true,
    };
    Check {
        metric: metric.to_owned(),
        stratum,
        events,
        n,
        value,
        comparison,
        threshold,
        status,
        note: None,
        fails_run,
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
    let gated = Gate::Gated {
        needs_data: cfg.require_full_coverage,
    };
    for key in cfg.all_strata() {
        let ev: Vec<_> = events.iter().filter(|e| e.stratum == key).collect();
        let n = ev.len();
        // R2 exempts only the loss check of the known-limit strata; cues stay gated.
        let loss_gate = if t.known_limit_strata.contains(&key) {
            Gate::Logged
        } else {
            gated
        };
        out.push(check(
            &format!("{prefix}_loss_db"),
            key.label(),
            n,
            aggregate(ev.iter().map(|e| e.loss_db)),
            Comparison::Le,
            max_loss_db,
            loss_gate,
        ));
        out.push(check(
            &format!("{prefix}_abs_dild_db"),
            key.label(),
            n,
            aggregate(ev.iter().map(|e| e.dild_db.map(f64::abs))),
            Comparison::Le,
            t.enemy_max_abs_dild_db,
            gated,
        ));
        out.push(check(
            &format!("{prefix}_abs_ditd_us"),
            key.label(),
            n,
            aggregate(ev.iter().map(|e| e.ditd_us.map(f64::abs))),
            Comparison::Le,
            t.enemy_max_abs_ditd_us,
            gated,
        ));
    }
}

fn residual_check(cfg: &ScoreConfig, a: &AttributionSummary) -> Check {
    let (value, status, note) = if a.non_finite {
        (None, Status::Fail, Some("non_finite"))
    } else if a.exact {
        (None, Status::Pass, Some("exact"))
    } else {
        let v = a.worst_residual_db.unwrap_or(f64::NAN);
        let ok = Comparison::Le.holds(v, cfg.max_residual_db);
        (Some(v), if ok { Status::Pass } else { Status::Fail }, None)
    };
    Check {
        metric: "attribution_residual_db".into(),
        stratum: "all".into(),
        events: 1,
        n: 1,
        value,
        comparison: Comparison::Le,
        threshold: cfg.max_residual_db,
        status,
        note: note.map(str::to_owned),
        fails_run: status == Status::Fail,
    }
}

fn build_checks(
    cfg: &ScoreConfig,
    attribution: &AttributionSummary,
    clipping: &ClippingSummary,
    self_events: &[SelfEventResult],
    enemy_events: &[EnemyEventResult],
    false_trigger_events: &[EnemyEventResult],
    voip: Option<&VoipResult>,
) -> Vec<Check> {
    let t = &cfg.thresholds;
    let mut out = vec![residual_check(cfg, attribution)];

    let clip_gate = if cfg.fail_on_clipping {
        Gate::Gated { needs_data: false }
    } else {
        Gate::Logged
    };
    for (metric, count) in [
        ("output_clipped_samples", clipping.output_clipped_samples),
        (
            "reference_output_clipped_samples",
            clipping.reference_output_clipped_samples,
        ),
        (
            "false_trigger_output_clipped_samples",
            clipping.false_trigger_output_clipped_samples,
        ),
    ] {
        out.push(check(
            metric,
            "all".into(),
            1,
            (Some(count as f64), 1),
            Comparison::Le,
            0.0,
            clip_gate,
        ));
    }

    if cfg.loudness_normalize {
        out.push(check(
            "loudness_normalization_abs_db",
            "all".into(),
            1,
            (
                attribution.normalization_db.map(f64::abs),
                usize::from(attribution.normalization_db.is_some()),
            ),
            Comparison::Le,
            t.max_abs_normalization_db.unwrap_or(0.0),
            t.max_abs_normalization_db
                .map_or(Gate::Logged, |_| Gate::Gated { needs_data: true }),
        ));
    }

    // Class names are case-insensitive (event classes are lowercased on ingest).
    let thresholds: BTreeMap<String, f64> = t
        .self_min_atten_db
        .iter()
        .map(|(k, v)| (k.to_lowercase(), *v))
        .collect();
    let mut classes: Vec<String> = thresholds.keys().cloned().collect();
    for e in self_events {
        if !classes.contains(&e.class) {
            classes.push(e.class.clone());
        }
    }
    for class in classes {
        let ev: Vec<_> = self_events.iter().filter(|e| e.class == class).collect();
        let threshold = thresholds.get(&class).copied();
        // A class with a target must be present: its absence is a failed run, not a pass.
        out.push(check(
            "self_atten_db",
            class,
            ev.len(),
            aggregate(ev.iter().map(|e| e.atten_db)),
            Comparison::Ge,
            threshold.unwrap_or(0.0),
            threshold.map_or(Gate::Logged, |_| Gate::Gated { needs_data: true }),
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
        let gate = if t.known_limit_strata.contains(&key) {
            Gate::Logged
        } else {
            Gate::Gated {
                needs_data: cfg.require_full_coverage,
            }
        };
        out.push(check(
            "overlap_dser_db",
            key.label(),
            ev.len(),
            aggregate(ev.iter().map(|e| e.dser_db)),
            Comparison::Gt,
            t.overlap_min_dser_db,
            gate,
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

    // A STOI target with no VoIP stem is a missing required input, not a skip.
    if voip.is_some() || t.voip_min_stoi_delta.is_some() {
        let delta = voip.and_then(|v| v.stoi_delta);
        out.push(check(
            "voip_stoi_delta",
            "all".into(),
            usize::from(voip.is_some()),
            (delta, usize::from(delta.is_some())),
            Comparison::Ge,
            t.voip_min_stoi_delta.unwrap_or(0.0),
            t.voip_min_stoi_delta
                .map_or(Gate::Logged, |_| Gate::Gated { needs_data: true }),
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
        assert_eq!(median([None, None]), None);
        // NaN poisons the median (fails every comparison) instead of being dropped.
        assert!(median([None, Some(f64::NAN), Some(1.0)]).unwrap().is_nan());
        // Infinite values are aggregated, not filtered out.
        assert_eq!(
            aggregate([Some(f64::INFINITY), Some(1.0), None, Some(f64::INFINITY)]),
            (Some(f64::INFINITY), 3)
        );
    }

    #[test]
    fn muted_events_read_floor_gain_not_undefined() {
        assert_eq!(ratio_db(0.0, 1.0), Some(FLOOR_DB));
        assert_eq!(ratio_db(1e-30, 1.0), Some(FLOOR_DB));
        assert_eq!(ratio_db(1.0, 0.0), None);
        assert!(ratio_db(f64::NAN, 1.0).unwrap().is_nan());
        assert!((ratio_db(0.25, 1.0).unwrap() + 6.0206).abs() < 1e-4);
        // A muted event among audible ones is counted and dominates as it should.
        let (v, n) = aggregate([ratio_db(0.0, 1.0).map(|g| -g)]);
        assert_eq!((v, n), (Some(120.0), 1));
    }

    #[test]
    fn distance_and_azimuth_ties_break_upward() {
        let cfg = ScoreConfig::default();
        assert_eq!(cfg.stratum(0.0, 10.0).distance_m, 15.0);
        assert_eq!(cfg.stratum(0.0, 20.0).distance_m, 25.0);
        assert_eq!(cfg.stratum(22.5, 5.0).azimuth_deg, 45.0);
        assert_eq!(cfg.stratum(0.0, 9.999).distance_m, 5.0);
    }

    #[test]
    fn dild_and_ditd_are_processed_minus_baseline() {
        // Baseline: centred noise. Processed: left +3 dB and right delayed 2 samples.
        let n = 4_800;
        let x: Vec<f64> = (0..n)
            .map(|i| ((i * 7919 % 1000) as f64 / 500.0) - 1.0)
            .collect();
        let base = Stereo {
            left: x.clone(),
            right: x.clone(),
        };
        let k = 10f64.powf(3.0 / 20.0);
        let mut right = vec![0.0; 2];
        right.extend_from_slice(&x[..n - 2]);
        let proc_ = Stereo {
            left: x.iter().map(|v| v * k).collect(),
            right,
        };
        let c = cues(&proc_, &base, 0..n, &ItdConfig::default());
        let dild = c.dild_db.unwrap();
        let ditd = c.ditd_us.unwrap();
        assert!(dild > 2.9 && dild < 3.1, "{dild}");
        let want = 2.0 / SAMPLE_RATE as f64 * 1e6;
        assert!((ditd - want).abs() < 1.0, "{ditd}");
        // Swapping operands flips both signs.
        let r = cues(&base, &proc_, 0..n, &ItdConfig::default());
        assert!(r.dild_db.unwrap() < -2.9 && r.ditd_us.unwrap() < -want + 1.0);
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
    fn checks_respect_gating_comparisons_and_coverage() {
        let g = |needs_data| Gate::Gated { needs_data };
        let c = |events, agg, cmp, gate| check("m", "s".into(), events, agg, cmp, 1.0, gate);
        let r = c(1, (Some(1.0), 1), Comparison::Le, g(true));
        assert_eq!((r.status, r.fails_run), (Status::Pass, false));
        let r = c(1, (Some(1.0), 1), Comparison::Gt, g(true));
        assert_eq!((r.status, r.fails_run), (Status::Fail, true));
        let r = c(1, (Some(f64::NAN), 1), Comparison::Le, g(false));
        assert_eq!((r.status, r.fails_run), (Status::Fail, true));
        let r = c(1, (Some(9.0), 1), Comparison::Le, Gate::Logged);
        assert_eq!((r.status, r.fails_run), (Status::Logged, false));
        // no_data: fails only when gated and data is required; logged never fails.
        let r = c(0, (None, 0), Comparison::Le, g(true));
        assert_eq!((r.status, r.fails_run), (Status::NoData, true));
        let r = c(0, (None, 0), Comparison::Le, g(false));
        assert_eq!((r.status, r.fails_run), (Status::NoData, false));
        let r = c(0, (None, 0), Comparison::Le, Gate::Logged);
        assert_eq!((r.status, r.fails_run), (Status::NoData, false));
        // unmeasurable: events exist, metric undefined for all of them.
        let r = c(3, (None, 0), Comparison::Le, g(false));
        assert_eq!(
            (r.status, r.fails_run, r.events, r.n),
            (Status::Unmeasurable, true, 3, 0)
        );
        let r = c(3, (None, 0), Comparison::Le, Gate::Logged);
        assert_eq!((r.status, r.fails_run), (Status::Unmeasurable, false));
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

    #[test]
    fn defaults_gate_unnormalized_against_the_reference_chain() {
        // Normalisation is opt-in: by default the gates see raw reference-relative numbers.
        let cfg = ScoreConfig::default();
        assert_eq!(cfg.baseline, Baseline::Reference);
        assert!(!cfg.loudness_normalize);
        assert!(cfg.fail_on_clipping && cfg.require_full_coverage);
    }
}
