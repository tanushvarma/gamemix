//! Shared helpers for dsp-core integration tests. All signals are synthesized here.
#![allow(dead_code)]

use dsp_core::AudioStage;

pub const SR: u32 = 48_000;

/// Deterministic xorshift64* PRNG (no external deps, reproducible across platforms).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in [-1, 1).
    pub fn bipolar(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }

    /// Uniform in 1..=max.
    pub fn block_len(&mut self, max: usize) -> usize {
        1 + (self.next_u64() % max as u64) as usize
    }
}

pub fn noise(seed: u64, n: usize, amp: f32) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    (0..n).map(|_| rng.bipolar() * amp).collect()
}

pub fn sine(freq: f32, amp: f32, n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| amp * (std::f32::consts::TAU * freq * i as f32 / SR as f32).sin())
        .collect()
}

pub fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / x.len() as f64).sqrt()
}

pub fn max_step(x: &[f32]) -> f32 {
    x.windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// Pure delay of `n` samples; exists to give chains non-zero latency in tests.
pub struct Delay {
    n: usize,
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    pos: usize,
}

impl Delay {
    pub fn new(n: usize) -> Self {
        Self {
            n,
            buf_l: Vec::new(),
            buf_r: Vec::new(),
            pos: 0,
        }
    }
}

impl AudioStage for Delay {
    fn prepare(&mut self, _sample_rate: u32, _max_block: usize) {
        self.buf_l = vec![0.0; self.n];
        self.buf_r = vec![0.0; self.n];
        self.pos = 0;
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        if self.n == 0 {
            return;
        }
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            std::mem::swap(l, &mut self.buf_l[self.pos]);
            std::mem::swap(r, &mut self.buf_r[self.pos]);
            self.pos = (self.pos + 1) % self.n;
        }
    }

    fn latency_samples(&self) -> usize {
        self.n
    }

    #[cfg(feature = "gain-trace")]
    fn linear_model(&self) -> dsp_core::LinearModel<'_> {
        dsp_core::LinearModel::Delay
    }

    fn reset(&mut self) {
        self.buf_l.fill(0.0);
        self.buf_r.fill(0.0);
        self.pos = 0;
    }
}

/// Run `stage` over copies of `left`/`right`, cutting blocks with `next_len`, and calling
/// `event(stage, sample_index)` at each sample index listed in `events` (blocks are split there).
pub fn run_blocks<S: AudioStage + ?Sized>(
    stage: &mut S,
    left: &[f32],
    right: &[f32],
    mut next_len: impl FnMut() -> usize,
    events: &[usize],
    mut event: impl FnMut(&mut S, usize),
) -> (Vec<f32>, Vec<f32>) {
    let mut l = left.to_vec();
    let mut r = right.to_vec();
    let mut pos = 0;
    let mut ev = 0;
    while pos < l.len() {
        while ev < events.len() && events[ev] == pos {
            event(stage, pos);
            ev += 1;
        }
        let mut end = (pos + next_len()).min(l.len());
        if ev < events.len() && events[ev] < end {
            end = events[ev];
        }
        stage.process(&mut l[pos..end], &mut r[pos..end]);
        pos = end;
    }
    (l, r)
}

/// Gain that retargets itself every `period` samples between 1.0 and 0.2 through a
/// [`dsp_core::LinearSmoother`], so a smoother is always moving somewhere inside a chain.
pub struct AutoGain {
    period: u64,
    counter: u64,
    smoother: dsp_core::LinearSmoother,
}

impl AutoGain {
    pub fn new(period: u64) -> Self {
        Self {
            period,
            counter: 0,
            smoother: dsp_core::LinearSmoother::new(1.0),
        }
    }
}

impl AudioStage for AutoGain {
    fn prepare(&mut self, sample_rate: u32, _max_block: usize) {
        self.smoother.set_ramp(sample_rate, 5.0);
        self.reset();
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            if self.counter.is_multiple_of(self.period) {
                let up = (self.counter / self.period).is_multiple_of(2);
                self.smoother.set_target(if up { 0.2 } else { 1.0 });
            }
            self.counter += 1;
            let g = self.smoother.next();
            *l *= g;
            *r *= g;
        }
    }

    fn reset(&mut self) {
        self.counter = 0;
        self.smoother.set_immediate(1.0);
    }
}

/// Bitwise slice equality (distinguishes -0.0/0.0 and NaN payloads).
pub fn bit_eq(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

/// Overwrites every sample with a constant, so the wet path can differ from the dry path.
pub struct Fill(pub f32);

impl AudioStage for Fill {
    fn prepare(&mut self, _sample_rate: u32, _max_block: usize) {}

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        left.fill(self.0);
        right.fill(self.0);
    }

    fn reset(&mut self) {}
}
