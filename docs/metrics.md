# dsp-eval metrics

Definitions, formulas, sign conventions and known limits of the offline scoring code in
`crates/dsp-eval` (plan R1, R2, R3, R8; glossary for dSER). Every number quoted as a
default lives in `ScoreConfig` / `Thresholds` (`crates/dsp-eval/src/score.rs`) and can be
overridden from the `[score]` table of a manifest. None of them are hard-coded in the scoring logic.

## 1. Shadow-gain attribution (R3)

### Chain-level gain trace (`dsp-core`, feature `gain-trace`)

With `gain-trace` enabled, every stage can record the per-sample gain it applied, and the
chain records the bypass crossfade wet weight `w[n]`. `Chain::mix_gain_trace()` returns the
gain applied to the mix:

```
G[n] = w[n] * prod_i g_i[n - D_i] + (1 - w[n])
```

`g_i` is stage `i`'s recorded gain, `D_i` the summed latency of the stages after it, and
output `n` equals `G[n] * input[n - L]` with `L = Chain::latency_samples()`. When the
feature is off, none of this code is compiled and the realtime path does not change.

Each stage describes itself through `AudioStage::linear_model() -> LinearModel`:

| Model | Meaning |
|---|---|
| `Delay` | Pure delay of `latency_samples()` |
| `Gain(&GainTrace)` | Time-varying gain, identical on L and R, recorded per sample |
| `Filter(FixedFilter)` | Fixed (time-invariant) linear filter, identical on L and R (biquad cascade). Phase-1 HPF/EQ implement this in T4 |
| `Opaque` | Anything else (nonlinear, L/R-different, tracing off) |

A filter doesn't commute with a time-varying gain, so `Filter` stages aren't folded into
`G[n]`: `mix_gain_trace()` returns an error when the chain contains a `Filter` stage.
Exact attribution replays `Chain::stage_models()` in processing order instead.

### Attribution

1. Run the chain once on the mix `x = sum_k s_k` (self + enemy + ambient + VoIP) with
   tracing on.
2. Replay the identical operator on each stem `s_k` on its own: stage models in order
   (delay, multiply by the recorded trace, or apply the fixed filter), then the bypass
   crossfade against the latency-aligned dry stem.
3. Shift every output back by `L`, so index `n` of every buffer means input sample `n`.
   Every metric below is computed on these latency-compensated buffers, which makes a
   latency-shifted chain score the same as the unshifted one (golden test).
4. Exactness check: the attributed stems must sum to the chain's real mix output. The worst
   residual, `10 log10(E[sum_k y_k - y_mix] / E[y_mix])`, is reported. A residual above
   `max_residual_db` (default -60 dB) fails the run. In practice it is about -150 dB,
   because the chain runs in f32 and attribution runs in f64.
   - Residual exactly zero: `-inf` internally. The JSON reports `worst_residual_db: null`
     with `exact: true`, and the check has `value: null, status: pass, note: "exact"`, so it
     can't be confused with missing data.
   - Non-zero residual against a silent mix output (`res > 0, E[y_mix] = 0`): `+inf`, a
     failure. Any non-finite output or attributed sample makes the residual NaN, also a
     failure. Both set `attribution.non_finite: true`, report `worst_residual_db: null`
     and fail the check with `note: "non_finite"`.
   - A stage that claims a model it doesn't implement (a gain trace that doesn't match
     `process`, a claimed delay that isn't applied) fails this check
     (`lying_stages_fail_attribution_residual`).

`Opaque` stages make attribution refuse to run (`opaque_stage_is_refused`).

### Reference run

The attribution API takes a `ChainFactory` that builds the chain for
`ChainVariant::Processed` and for `ChainVariant::Reference`, which is the same chain with
the self-attenuator disabled. With `Baseline::Reference` (the default), only static gains
and fixed linear filters common to both runs cancel exactly. Signal-dependent stages
(compressors, limiters) see a different input once the self-attenuator acts, so their gain
differs between the runs. That difference is counted against the processed chain, not
cancelled. `Baseline::Input` compares against the unprocessed,
latency-aligned input. In manifests, `[chain] reference` gives the reference chain spec
and defaults to `processed`.

### Hard clipping

Attribution is linear, so it cannot model clipping. Samples with `|y| >= clip_level`
(default 1.0) are counted separately for the processed output, the reference output, the
false-trigger (enemy-only) outputs and the input mix (a mixing error upstream). Non-finite
(NaN/inf) output samples count as clipped. The first clipped time is reported, and events
whose window contains a clipped output sample get `clipped = true`. With
`fail_on_clipping` (default `true`), any clipped processed, reference or false-trigger
output fails the run (`output_clipped_samples`, `reference_output_clipped_samples`,
`false_trigger_output_clipped_samples`).

## 2. Per-event levels

Event labels are `start_s, end_s, class, azimuth_deg, distance_m` in input time. The window
is `[round(start*fs), round(end*fs))`, clamped to the stem.

Event gain is energy-weighted over the window, summed over both channels:

```
gain_dB(stem, event) = max( 10 log10( E_processed(window) / E_baseline(window) ), -120 )
E(window) = sum_{n in window} (L[n]^2 + R[n]^2)
```

A muted event (`E_processed = 0`, baseline non-silent) reads as the -120 dB floor
(`FLOOR_DB`), i.e. 120 dB of loss. It fails every loss check and is never dropped from a
median. The gain is undefined (`None`, "unmeasurable") only when the baseline window is
silent. A non-finite processed energy gives NaN, which fails the check it lands in.

The report also carries `gain_vs_input_db` and `gain_vs_reference_db` for every event.

**Loudness normalisation `N` (R3).** Gates always use the raw (un-normalised) numbers, so
normalisation can never hide damage. With `loudness_normalize` (default `false`, since the
default reference baseline already removes shared static gain),
`N = 10 log10(E_baseline_mix / E_processed_mix)` is measured over every sample outside
each self-event window widened by `normalization_guard_s` (default 0.25 s) on both sides,
and outside every enemy event in a known-limit stratum. Excluding these regions means a
duck's release tail and a known-limit loss don't leak into `N`. `N` is reported as
`attribution.normalization_db`. The normalised values (`atten_normalized_db`,
`loss_normalized_db` = raw minus `N`) are logged next to the raw ones. `|N|` is reported as
the `loudness_normalization_abs_db` check: gated against `max_abs_normalization_db` if
set, logged otherwise. The false-trigger pass is never normalised.

Pinned by `long_release_tail_into_isolated_enemy_fails_with_or_without_normalization` (a
200 ms release tailing into an isolated enemy fails `enemy_isolated_loss_db`) and
`ducking_known_limit_strata_does_not_leak_into_other_strata`.

## 3. Metrics and sign conventions

| Metric | Formula | Sign |
|---|---|---|
| Self attenuation (per self event) | `-gain_dB(self stem, event)` | positive = turned down |
| Enemy loss (per enemy event) | `-gain_dB(enemy stem, event)` | positive = lost |
| Self gain over an enemy window (overlap only) | `gain_dB(sum of self stems, enemy window)` | negative = self ducked |
| **dSER** (overlap only) | `enemy_gain_dB - self_gain_dB` = `-loss - self_gain` | **positive = improvement** (glossary) |
| dILD | `ILD(processed enemy) - ILD(baseline enemy)` over the event window | dB |
| dITD | `ITD(processed enemy) - ITD(baseline enemy)` over the event window | µs |

**Regimes (R2).** An enemy event is `overlap` if any labelled self event intersects it
(`a.start < b.end && b.start < a.end`). Otherwise it is `isolated`.

**Strata.** Azimuth is folded to 0..=180° (left/right ignored) and snapped to the
nearest bin of `{0, 45, 90, 135, 180}`. Distance is snapped to the nearest of
`{5, 15, 25}` m. Ties break upward (10 m -> 15 m, which is gated; 22.5° -> 45°). That
gives 15 strata, labelled `az90_d15` and so on.

### ILD

`ILD = 10 log10(E_L / E_R)` over the window, broadband (positive = louder on the left).
`None` if either channel is silent.

### ITD: band-limited GCC-PHAT with continuous sub-sample refinement

`ItdConfig` defaults: band **200–1500 Hz**, search range **±1000 µs**, Tukey taper **0.2**.

1. Tukey-taper both channels (fraction `taper` tapered). Without the taper, edge
   truncation biases the peak by up to ~2.5 µs on short or periodic windows. With it,
   every probe case lands within 0.2 µs.
2. Take the zero-padded linear cross-spectrum `P_k = conj(L_k) R_k`, PHAT-weight it to
   unit magnitude, drop bins with negligible energy (they aren't amplified), and keep only
   bins inside the band.
3. Find the integer-lag peak of the inverse FFT within ±`max_itd_us`.
4. Maximise the continuous band-limited correlation
   `c(tau) = sum_k Re(P_k exp(j 2 pi k tau / N))` by golden-section search on
   `[peak - 1, peak + 1]` samples. This is exact for a pure fractional delay, unlike a
   parabolic fit.

Sign: positive when the right channel lags the left (source on the left). The band
covers the range where ITD is the dominant localisation cue. Above ~1.5 kHz the phase
of head-sized delays becomes ambiguous and ILD carries the cue.

### False-trigger pass

With `false_trigger` (default `true`), the real processed and reference chains run on
each enemy stem alone, with no self sound present. Per-event loss, dILD and dITD come from
the real chain output with no attribution and no normalisation, aggregated per stratum.
Every regime here is `isolated`.

### VoIP intelligibility (STOI)

STOI (Taal et al.) runs on the mid downmix `(L+R)/2`:

- `stoi_processed_mix = STOI(clean VoIP stem, processed mix output)`
- `stoi_baseline_mix = STOI(clean VoIP stem, baseline mix)` (reference output or the input mix)
- `stoi_delta = processed - baseline` (gated only if `voip_min_stoi_delta` is set)
- `stoi_attributed_stem = STOI(clean VoIP, attributed processed VoIP stem)`: damage from gain alone

**Implementation and validation.** `crates/dsp-eval/src/stoi.rs` is a Rust port of pystoi
0.4.1 (`extended=False`). It includes pystoi's Octave-compatible Kaiser resampler to
10 kHz, silent-frame removal (40 dB, Hann 256 / hop 128), 1/3-octave bands from 150 Hz,
384 ms segments, and clipping at -15 dB SDR. `scripts/gen_stoi_fixtures.py` (pinned
pystoi/numpy/scipy, run with `uv run scripts/gen_stoi_fixtures.py`, no global install)
generates closed-form synthetic signals plus an integer LCG and writes pystoi's scores
and energy checksums to `crates/dsp-eval/tests/fixtures/stoi_golden.json`, 8 cases.
`tests/stoi_golden.rs` regenerates the same signals in Rust, checks the energy
checksums (so both generators provably agree), and requires agreement within **1e-6**.
The brief allowed 1e-3; the port matches to about 1e-15. No audio is committed, and
Python is not needed at test time.

## 4. Aggregation and the pass rule (R2)

Aggregation is the median across events of the per-event, energy-weighted values, per
stratum or per self class. Even counts average the two middle values. Undefined values
(`None`) are skipped. A NaN poisons the median to NaN (fails), and floored values (-120 dB)
take part like any other value. `n` is the number of values actually aggregated, and
`events` is the number of events in the group. Each check in the report has
`metric, stratum, n, events, value, comparison, threshold, status, note`, where `status` is
one of:

- `pass` / `fail`: threshold met / missed.
- `logged`: reported, not gated.
- `no_data`: no events in this group.
- `unmeasurable`: events exist but the metric is undefined for all of them (silent
  baseline, no energy in the ITD band, STOI too short).

Threshold class keys are case-insensitive, like event classes (both are lowercased).

| Check | Group | Rule (default) |
|---|---|---|
| `self_atten_db` | per self class | `>= self_min_atten_db[class]`: gunshot 10, running 4; other classes (walk, crouch) logged |
| `enemy_isolated_loss_db` | per stratum | `<= 1.0` |
| `enemy_isolated_abs_dild_db` | per stratum | `<= 0.5` |
| `enemy_isolated_abs_ditd_us` | per stratum | `<= 20` |
| `overlap_dser_db` | per stratum | `> 0.0` |
| `false_trigger_loss_db` / `abs_dild` / `abs_ditd` | per stratum | `<= 1.0` / `<= 0.5` / `<= 20` |
| `voip_stoi_delta` | all | `>= voip_min_stoi_delta` if set, else logged |
| `attribution_residual_db` | all | `<= max_residual_db` (-60); non-finite fails |
| `output_clipped_samples`, `reference_output_clipped_samples`, `false_trigger_output_clipped_samples` | all | `<= 0` if `fail_on_clipping`, else logged |
| `loudness_normalization_abs_db` | all | only with `loudness_normalize`: `<= max_abs_normalization_db` if set, else logged |

`known_limit_strata` (default `az0_d5`, `az180_d5`; R2: 0/180° loss gated only at ≥ 10 m,
5 m dead-ahead/behind logged as a known Phase-1 limit) have their enemy-loss checks
(isolated and false-trigger) logged, not gated. Their |dILD|/|dITD| checks stay gated. Their
`overlap_dser_db` is logged too: R2 sets no per-stratum dSER target for them, and a 5 m
dead-ahead enemy shares the self sound's centre image, so a positive dSER can't be
expected there. A known-limit stratum with > 1 dB loss stays `logged` while the same loss
in `az0_d15` fails (`known_limit_strata_loss_is_logged_but_other_strata_are_gated`).
The false-trigger loss follows the same rule on purpose: an enemy alone at 5 m
dead-ahead/behind is the same physical case R2 exempts, so `false_trigger_loss_db` is
logged in the known-limit strata and gated in every other stratum (pinned by the same
test).

**Pass** means that every check is `pass` or `logged`. Coverage rules:

- Logged (ungated) checks never fail the run, whatever their status.
- Gated per-stratum checks with `no_data` fail when `require_full_coverage` is set
  (default `true`) and are ignored otherwise. A gated check that is `unmeasurable` (events
  present, metric undefined) always fails.
- Gated self classes (those with a `self_min_atten_db` target: gunshot, running) are
  always required. Missing data fails the run even with `require_full_coverage = false`.
- If `voip_min_stoi_delta` is set and there is no VoIP stem (or STOI is unmeasurable),
  the run fails as a missing required input.

## 5. `dsp-eval score` and the frozen-test-set guard (R8)

```
dsp-eval score --manifest m.toml --out report.json [--held-out-ack <reason>] [--eval-log <path>]
```

The manifest format is documented at the top of `crates/dsp-eval/src/manifest.rs`. Stem
WAVs are 48 kHz stereo, with paths relative to the manifest. The report is JSON with a
`schema_version`, per-event tables, per-stratum checks and an overall `pass`.

`split` is mandatory (`dev` or `held_out`, no default). Stem paths must be relative and
must not contain `..`. A `dev` manifest whose stems resolve under a directory containing a
`HELD_OUT` marker file is refused.

If the manifest has `split = "held_out"`, the command refuses to run unless
`--held-out-ack` is given a non-empty reason. An acknowledged run always appends two JSON
Lines entries to the canonical `evaluation-log.jsonl` next to the manifest. `--eval-log`
only adds a second copy and never replaces it.

1. An `intent` line is written before any stem is read or any report is written. If it
   can't be written, the run aborts.
2. A `result` line is written after scoring, with `outcome` (`pass`, `fail` or
   `error: …`). The report is written only after the intent line is logged.

Both lines share a `run_id` and carry `timestamp` (UTC, RFC 3339), `git_sha` (embedded at
build time by `build.rs`, plus `-dirty` if the tree had uncommitted changes, so it doesn't
depend on the working directory), `reason`, `manifest`, `manifest_sha256`,
`thresholds_sha256`, `score_config_sha256` (canonical JSON of the effective config), the
SHA-256 of every stem file, `split` and `chain`.

The guard prevents accidents and casual misuse: scoring the test set without noticing, or
tuning against it unlogged. It is not a security boundary. Anyone who can edit the
manifest, the log or the code locally can defeat it.

## 6. Assumptions and known limits

- **Attribution is exact only for chains whose every stage is a delay, an identical-L/R
  traced gain, or a fixed linear filter (R1).** Nonlinear stages (clippers, saturators)
  and L/R-different gains can't be attributed and are refused as `Opaque`. A stage must never claim a model its `process` doesn't implement
  exactly. The residual check catches violations at runtime.
- Clipping breaks linearity. It is flagged, not modelled.
- Energy-weighted event levels are dominated by an event's loudest part. A duck that
  covers only a transient's tail is under-reported.
- Event windows are label-defined. Labels that are late or short bias attenuation, and
  overlap classification depends on label accuracy.
- ILD is broadband and ITD band-limited to 200–1500 Hz. Neither measures spectral
  (per-band) cue changes, which identical-L/R processing can't introduce anyway. dILD and
  dITD are mainly a bug guard for L/R-asymmetric processing.
- ITD needs energy in the 200–1500 Hz band. Events without it give `None`, which is
  excluded from medians. Very short windows resolve few bins and are less reliable.
- Loudness normalisation (opt-in, logged only) assumes the regions outside guarded self
  events are representative of the global level. A mix with self events nearly everywhere
  leaves `N` unmeasurable (`None`).
- ITD is `None` (unmeasurable) for non-finite input, and when the correlation peak sits on
  the ±`max_itd_us` edge, where it would be biased toward the edge. Band bins more than
  120 dB below the strongest band bin are dropped before PHAT weighting, so they aren't
  amplified to unit magnitude.
- STOI follows pystoi semantics: fewer than 30 non-silent frames is an error, where pystoi
  returns 1e-5 with a warning.
- The golden tests use synthetic signals and a stand-in ducker defined in the tests. They
  validate the metric code, not any real stage.
