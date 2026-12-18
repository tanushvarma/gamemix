//! Synthetic stems and stand-in stages shared by the dsp-eval golden tests.
#![allow(dead_code)]

use std::collections::VecDeque;

use dsp_core::{AudioStage, FixedFilter, GainTrace, LinearModel};
use dsp_eval::attribution::Stereo;
use dsp_eval::score::{EventLabel, Stem, StemRole};
use dsp_eval::SAMPLE_RATE;

pub const SR: f64 = SAMPLE_RATE as f64;

/// Uniform `[-1, 1)` from a 32-bit LCG.
pub fn lcg(n: usize, seed: u32) -> Vec<f64> {
    let mut s = seed;
    (0..n)
        .map(|_| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            s as f64 / 2_147_483_648.0 - 1.0
        })
        .collect()
}

/// `y[n] = x[n - d]` for fractional `d`, Hann-windowed sinc (511 taps). Scatters only
/// non-zero inputs (stems are sparse bursts), so it stays cheap in debug builds.
pub fn fractional_delay(x: &[f64], d: f64) -> Vec<f64> {
    if d == 0.0 {
        return x.to_vec();
    }
    let half = 255i64;
    let pi = std::f64::consts::PI;
    let h: Vec<f64> = (-half..=half)
        .map(|k| {
            let t = k as f64 - d;
            let sinc = if t == 0.0 {
                1.0
            } else {
                (pi * t).sin() / (pi * t)
            };
            sinc * (0.5 + 0.5 * (pi * k as f64 / (half as f64 + 1.0)).cos())
        })
        .collect();
    let n = x.len() as i64;
    let mut y = vec![0.0; x.len()];
    for (i, &v) in x.iter().enumerate() {
        if v == 0.0 {
            continue;
        }
        for (j, &hk) in h.iter().enumerate() {
            let o = i as i64 + j as i64 - half;
            if (0..n).contains(&o) {
                y[o as usize] += v * hk;
            }
        }
    }
    y
}

/// Stereo noise bursts at `amp` over `events` (silence elsewhere), with interaural cues:
/// the right channel lags by `itd_us` (fractional) and is `ild_db` quieter.
pub fn burst_stem(
    len: usize,
    events: &[EventLabel],
    amp: f64,
    seed: u32,
    itd_us: f64,
    ild_db: f64,
) -> Stereo {
    let noise = lcg(len, seed);
    let mut mono = vec![0.0; len];
    for ev in events {
        let s = (ev.start_s * SR).round() as usize;
        let e = ((ev.end_s * SR).round() as usize).min(len);
        for i in s..e {
            mono[i] = amp * noise[i];
        }
    }
    let left = fractional_delay(&mono, 0.0);
    let k = 10f64.powf(-ild_db / 20.0);
    let right = fractional_delay(&mono, itd_us * 1e-6 * SR)
        .into_iter()
        .map(|v| v * k)
        .collect();
    Stereo { left, right }
}

pub fn ev(start_s: f64, end_s: f64, class: &str, azimuth_deg: f64, distance_m: f64) -> EventLabel {
    EventLabel {
        start_s,
        end_s,
        class: class.to_owned(),
        azimuth_deg,
        distance_m,
    }
}

/// Pure delay of `n` samples (a [`LinearModel::Delay`]).
#[derive(Debug)]
pub struct Delay {
    n: usize,
    l: VecDeque<f32>,
    r: VecDeque<f32>,
}

impl Delay {
    pub fn new(n: usize) -> Self {
        Self {
            n,
            l: VecDeque::new(),
            r: VecDeque::new(),
        }
    }
}

impl AudioStage for Delay {
    fn prepare(&mut self, _sample_rate: u32, _max_block: usize) {
        self.reset();
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (x, q) in [(left, &mut self.l), (right, &mut self.r)] {
            for v in x.iter_mut() {
                q.push_back(*v);
                *v = q.pop_front().unwrap();
            }
        }
    }

    fn latency_samples(&self) -> usize {
        self.n
    }

    fn reset(&mut self) {
        self.l = std::iter::repeat_n(0.0, self.n).collect();
        self.r = std::iter::repeat_n(0.0, self.n).collect();
    }

    fn linear_model(&self) -> LinearModel<'_> {
        LinearModel::Delay
    }
}

/// Stand-in self-attenuator: lookahead `k` samples; output `n` is `g[n] * x[n - k]` with
/// `g = depth` whenever the peak of `max(|L|, |R|)` over inputs `[n - 2k, n]` exceeds
/// `threshold` (i.e. within `k` samples of a loud self burst), else 1. Hard switching, so the
/// duck is exactly `depth` over a self event. `depth_db = 0` is the reference variant.
#[derive(Debug)]
pub struct StandInDucker {
    k: usize,
    depth: f32,
    threshold: f32,
    // Extra samples the duck is held after the window clears (release tail).
    hold: usize,
    // Inputs since the last one above threshold (window max > threshold iff <= 2k).
    since_loud: usize,
    dl: Delay,
    trace: Option<GainTrace>,
}

impl StandInDucker {
    pub fn new(lookahead: usize, depth_db: f32, threshold: f32) -> Self {
        Self {
            k: lookahead,
            depth: 10f32.powf(depth_db / 20.0),
            threshold,
            hold: 0,
            since_loud: usize::MAX,
            dl: Delay::new(lookahead),
            trace: None,
        }
    }
}

impl StandInDucker {
    /// Hold the duck `hold` samples longer after each trigger (a slow release).
    pub fn with_hold(mut self, hold: usize) -> Self {
        self.hold = hold;
        self
    }
}

impl AudioStage for StandInDucker {
    fn prepare(&mut self, sample_rate: u32, max_block: usize) {
        self.dl.prepare(sample_rate, max_block);
        self.reset();
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        let mut duck = Vec::with_capacity(left.len());
        for (l, r) in left.iter().zip(right.iter()) {
            self.since_loud = if l.abs().max(r.abs()) > self.threshold {
                0
            } else {
                self.since_loud.saturating_add(1)
            };
            duck.push(self.since_loud <= 2 * self.k + self.hold);
        }
        self.dl.process(left, right);
        for ((l, r), d) in left.iter_mut().zip(right.iter_mut()).zip(duck) {
            let g = if d { self.depth } else { 1.0 };
            *l *= g;
            *r *= g;
            if let Some(t) = self.trace.as_mut() {
                t.record(g);
            }
        }
    }

    fn latency_samples(&self) -> usize {
        self.k
    }

    fn reset(&mut self) {
        self.dl.reset();
        self.since_loud = usize::MAX;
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

/// Gain-traced stage applying `gain` (linear) to input samples in `windows` (half-open
/// sample ranges), 1 elsewhere. Zero latency. With `lie`, it records 1.0 everywhere while
/// still applying the gain (a stage whose claimed model is wrong). With `nan_at`, it writes
/// NaN to that input sample on both channels.
#[derive(Debug)]
pub struct TimedGain {
    pub windows: Vec<std::ops::Range<usize>>,
    pub gain: f32,
    pub lie: bool,
    pub nan_at: Option<usize>,
    pos: usize,
    trace: Option<GainTrace>,
}

impl TimedGain {
    pub fn new(windows: Vec<std::ops::Range<usize>>, gain: f32) -> Self {
        Self {
            windows,
            gain,
            lie: false,
            nan_at: None,
            pos: 0,
            trace: None,
        }
    }

    /// Windows of `events` (seconds) as sample ranges.
    pub fn for_events(events: &[EventLabel], gain_db: f32) -> Self {
        let w = events
            .iter()
            .map(|e| (e.start_s * SR).round() as usize..(e.end_s * SR).round() as usize)
            .collect();
        Self::new(w, 10f32.powf(gain_db / 20.0))
    }
}

impl AudioStage for TimedGain {
    fn prepare(&mut self, _sample_rate: u32, _max_block: usize) {
        self.reset();
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let inside = self.windows.iter().any(|w| w.contains(&self.pos));
            let g = if inside { self.gain } else { 1.0 };
            *l *= g;
            *r *= g;
            if self.nan_at == Some(self.pos) {
                *l = f32::NAN;
                *r = f32::NAN;
            }
            if let Some(t) = self.trace.as_mut() {
                t.record(if self.lie { 1.0 } else { g });
            }
            self.pos += 1;
        }
    }

    fn reset(&mut self) {
        self.pos = 0;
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

/// Stage claiming to be a pure delay of `claimed` samples while passing audio through
/// unchanged (a lying model).
#[derive(Debug)]
pub struct LyingDelay {
    pub claimed: usize,
}

impl AudioStage for LyingDelay {
    fn prepare(&mut self, _sample_rate: u32, _max_block: usize) {}
    fn process(&mut self, _left: &mut [f32], _right: &mut [f32]) {}
    fn latency_samples(&self) -> usize {
        self.claimed
    }
    fn reset(&mut self) {}
    fn linear_model(&self) -> LinearModel<'_> {
        LinearModel::Delay
    }
}

/// Realtime-style fixed filter stage (f32 audio, f64 state, persistent across blocks) that
/// reports its [`FixedFilter`] as [`LinearModel::Filter`]. Zero latency.
#[derive(Debug)]
pub struct FilterStage {
    filter: FixedFilter,
    // FIR: input history per channel (most recent first). Biquads: [x1, x2, y1, y2] per
    // section per channel.
    hist: [Vec<f64>; 2],
}

impl FilterStage {
    pub fn new(filter: FixedFilter) -> Self {
        let mut s = Self {
            filter,
            hist: [Vec::new(), Vec::new()],
        };
        s.reset();
        s
    }
}

impl AudioStage for FilterStage {
    fn prepare(&mut self, _sample_rate: u32, _max_block: usize) {
        self.reset();
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (c, x) in [left, right].into_iter().enumerate() {
            let h = &mut self.hist[c];
            for v in x.iter_mut() {
                let x0 = f64::from(*v);
                let y = match &self.filter {
                    FixedFilter::Fir(taps) => {
                        h.rotate_right(1);
                        h[0] = x0;
                        taps.iter().zip(h.iter()).map(|(a, b)| a * b).sum()
                    }
                    FixedFilter::Biquads(secs) => {
                        let mut u = x0;
                        for (s, st) in secs.iter().zip(h.chunks_mut(4)) {
                            let y0 = s.b0 * u + s.b1 * st[0] + s.b2 * st[1]
                                - s.a1 * st[2]
                                - s.a2 * st[3];
                            st[1] = st[0];
                            st[0] = u;
                            st[3] = st[2];
                            st[2] = y0;
                            u = y0;
                        }
                        u
                    }
                };
                *v = y as f32;
            }
        }
    }

    fn reset(&mut self) {
        let n = match &self.filter {
            FixedFilter::Fir(t) => t.len().max(1),
            FixedFilter::Biquads(s) => 4 * s.len(),
        };
        self.hist = [vec![0.0; n], vec![0.0; n]];
    }

    fn linear_model(&self) -> LinearModel<'_> {
        LinearModel::Filter(&self.filter)
    }
}

/// Scenario: 3 s; a loud self stem (gunshot + running), enemies covering every stratum
/// (isolated) plus partly-overlapping enemies, a quiet ambient bed.
pub struct Scenario {
    pub stems: Vec<Stem>,
    pub self_events: Vec<EventLabel>,
    /// Held for the scenario's lifetime; see [`HEAVY_PERMITS`].
    _permit: HeavyPermit,
}

/// Most scenarios alive at once per test binary. Scoring one keeps about four full sets of
/// stems in memory (input, a copy, processed and reference attributions): ~340 MB in debug.
/// The test harness runs one thread per core, so without a cap peak RSS grows with the
/// core count (3.4 GB for `scoring_pins` on 10 cores). Three caps each binary at ~1.4 GB.
pub const HEAVY_PERMITS: usize = 3;

static HEAVY: (std::sync::Mutex<usize>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// One of [`HEAVY_PERMITS`] slots; released on drop.
pub struct HeavyPermit(());

impl HeavyPermit {
    pub fn acquire() -> Self {
        // A panicking test poisons the lock; the count is still consistent (it is only
        // changed while held, without panicking), so keep going.
        let (lock, cvar) = &HEAVY;
        let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *held >= HEAVY_PERMITS {
            held = cvar.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        *held += 1;
        HeavyPermit(())
    }
}

impl Drop for HeavyPermit {
    fn drop(&mut self) {
        let (lock, cvar) = &HEAVY;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        cvar.notify_one();
    }
}

pub const LEN_S: f64 = 3.0;

pub fn scenario() -> Scenario {
    let permit = HeavyPermit::acquire();
    let len = (LEN_S * SR) as usize;
    let self_events = vec![
        ev(0.20, 0.30, "gunshot", 0.0, 0.0),
        ev(1.40, 1.55, "gunshot", 0.0, 0.0),
        ev(2.40, 2.55, "running", 0.0, 0.0),
    ];
    let self_stem = Stem {
        name: "self".into(),
        role: StemRole::SelfSound,
        audio: burst_stem(len, &self_events, 0.6, 1, 0.0, 0.0),
        events: self_events.clone(),
    };

    // 15 isolated enemy events, one per stratum, in the gaps between self events.
    let az = [0.0, 45.0, 90.0, 135.0, 180.0];
    let dist = [5.0, 15.0, 25.0];
    let mut enemies = Vec::new();
    let slots: Vec<f64> = (0..8)
        .map(|i| 0.40 + 0.12 * i as f64)
        .chain((0..6).map(|i| 1.65 + 0.12 * i as f64))
        .chain([2.70])
        .collect();
    for (j, (&a, &d)) in az
        .iter()
        .flat_map(|a| dist.iter().map(move |d| (a, d)))
        .enumerate()
    {
        let t = slots[j];
        let e = ev(t, t + 0.08, "footstep", a, d);
        // ITD/ILD consistent with a source on the left at azimuth `a` (sin law).
        let s = a.to_radians().sin();
        let amp = 0.08 * 5.0 / d;
        enemies.push(Stem {
            name: format!("enemy_az{a}_d{d}"),
            role: StemRole::Enemy,
            audio: burst_stem(
                len,
                std::slice::from_ref(&e),
                amp,
                100 + j as u32,
                600.0 * s,
                6.0 * s,
            ),
            events: vec![e],
        });
    }
    // Overlap: one enemy per stratum straddling a self event (starts before it, ends inside),
    // round-robin over the self events. Quiet enough that even five at once stay below the
    // stand-in ducker's threshold.
    for (j, (&a, &d)) in az
        .iter()
        .flat_map(|a| dist.iter().map(move |d| (a, d)))
        .enumerate()
    {
        let self_ev = &self_events[j % self_events.len()];
        let start = self_ev.start_s - 0.05 - 0.01 * (j / self_events.len()) as f64;
        let e = ev(start, self_ev.start_s + 0.07, "footstep", a, d);
        let s = a.to_radians().sin();
        enemies.push(Stem {
            name: format!("enemy_overlap_az{a}_d{d}"),
            role: StemRole::Enemy,
            audio: burst_stem(
                len,
                std::slice::from_ref(&e),
                0.04,
                200 + j as u32,
                600.0 * s,
                6.0 * s,
            ),
            events: vec![e],
        });
    }

    let ambient = Stem {
        name: "ambient".into(),
        role: StemRole::Ambient,
        audio: {
            let n = lcg(len, 999);
            let a: Vec<f64> = n.iter().map(|v| 0.002 * v).collect();
            Stereo {
                left: a.clone(),
                right: a,
            }
        },
        events: vec![],
    };

    let mut stems = vec![self_stem];
    stems.extend(enemies);
    stems.push(ambient);
    Scenario {
        stems,
        self_events,
        _permit: permit,
    }
}
