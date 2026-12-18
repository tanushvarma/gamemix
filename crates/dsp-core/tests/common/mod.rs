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
