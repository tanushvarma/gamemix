use crate::denormal::flush_denormals;
use crate::stage::AudioStage;

/// Default bypass crossfade length.
pub const DEFAULT_BYPASS_FADE_MS: f32 = 10.0;
/// Shortest allowed bypass crossfade.
pub const MIN_BYPASS_FADE_MS: f32 = 5.0;
/// Longest allowed bypass crossfade.
pub const MAX_BYPASS_FADE_MS: f32 = 10.0;
/// Lookahead budget for the Phase-1 DSP chain (ADR-0002), in milliseconds.
pub const DSP_LOOKAHEAD_BUDGET_MS: f32 = 1.0;

/// [`DSP_LOOKAHEAD_BUDGET_MS`] in samples at `sample_rate` (rounded down).
pub fn lookahead_budget_samples(sample_rate: u32) -> usize {
    (sample_rate as f64 * DSP_LOOKAHEAD_BUDGET_MS as f64 / 1000.0) as usize
}

/// Fixed, ordered list of stages with a click-free, latency-compensated bypass.
///
/// Stages are fixed at construction; [`prepare`](AudioStage::prepare) sizes every buffer.
/// The dry signal is delayed by the chain's total latency so that bypass and processed
/// output are time-aligned, and toggling bypass runs a constant-sum raised-cosine crossfade
/// between them (`wet + dry == 1`), so the aligned, correlated signals never overshoot.
/// Stages keep running while bypassed so their state is warm when re-enabled.
/// Subnormal samples are flushed to zero on the way in and on the way out.
pub struct Chain {
    stages: Vec<Box<dyn AudioStage>>,
    fade_ms: f32,
    max_block: usize,
    latency: usize,
    // Dry copy of the current block, then delayed in place.
    dry_l: Vec<f32>,
    dry_r: Vec<f32>,
    // Dry delay lines of length `latency`.
    delay_l: Vec<f32>,
    delay_r: Vec<f32>,
    delay_pos: usize,
    // Equal-power crossfade tables indexed by fade position 0..=fade_len.
    // Position 0 = fully processed, fade_len = fully bypassed.
    wet_gain: Vec<f32>,
    dry_gain: Vec<f32>,
    fade_pos: usize,
    bypassed: bool,
    // Per-sample wet weight of the bypass crossfade (1 = fully processed), plan R3.
    #[cfg(feature = "gain-trace")]
    fade_trace: Option<crate::GainTrace>,
    // Audio processed since the last `prepare`/`reset` (stage and dry delay lines may hold it).
    #[cfg(feature = "gain-trace")]
    has_history: bool,
    // The current trace window was opened (enable/clear) with `has_history` set.
    #[cfg(feature = "gain-trace")]
    window_has_history: bool,
}

impl std::fmt::Debug for Chain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chain")
            .field("stages", &self.stages.len())
            .field("max_block", &self.max_block)
            .field("latency", &self.latency)
            .field("bypassed", &self.bypassed)
            .field("fade_pos", &self.fade_pos)
            .finish()
    }
}

impl Chain {
    /// Build a chain from `stages`, processed in order.
    pub fn new(stages: Vec<Box<dyn AudioStage>>) -> Self {
        Self {
            stages,
            fade_ms: DEFAULT_BYPASS_FADE_MS,
            max_block: 0,
            latency: 0,
            dry_l: Vec::new(),
            dry_r: Vec::new(),
            delay_l: Vec::new(),
            delay_r: Vec::new(),
            delay_pos: 0,
            wet_gain: Vec::new(),
            dry_gain: Vec::new(),
            fade_pos: 0,
            bypassed: false,
            #[cfg(feature = "gain-trace")]
            fade_trace: None,
            #[cfg(feature = "gain-trace")]
            has_history: false,
            #[cfg(feature = "gain-trace")]
            window_has_history: false,
        }
    }

    /// Set the bypass crossfade length, clamped to
    /// [`MIN_BYPASS_FADE_MS`]..=[`MAX_BYPASS_FADE_MS`]; `NaN` selects
    /// [`DEFAULT_BYPASS_FADE_MS`]. Takes effect at the next `prepare`.
    pub fn with_bypass_fade_ms(mut self, fade_ms: f32) -> Self {
        self.fade_ms = if fade_ms.is_nan() {
            DEFAULT_BYPASS_FADE_MS
        } else {
            fade_ms.clamp(MIN_BYPASS_FADE_MS, MAX_BYPASS_FADE_MS)
        };
        self
    }

    /// Number of stages.
    pub fn len(&self) -> usize {
        self.stages.len()
    }

    /// True if the chain has no stages.
    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    /// Borrow stage `index`.
    pub fn stage(&self, index: usize) -> Option<&dyn AudioStage> {
        self.stages.get(index).map(|s| s.as_ref())
    }

    /// Request bypass on or off. The change is crossfaded; realtime-safe.
    pub fn set_bypass(&mut self, bypass: bool) {
        self.bypassed = bypass;
    }

    /// Requested bypass state (the crossfade may still be running).
    pub fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    /// Crossfade length in samples (valid after `prepare`).
    pub fn bypass_fade_samples(&self) -> usize {
        self.wet_gain.len().saturating_sub(1)
    }

    /// Largest block accepted by `process` (valid after `prepare`).
    pub fn max_block(&self) -> usize {
        self.max_block
    }

    fn fade_len(&self) -> usize {
        self.wet_gain.len() - 1
    }

    fn process_block(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len();
        let fade_len = self.fade_len();
        flush_denormals(left);
        flush_denormals(right);

        let dry_l = &mut self.dry_l[..n];
        let dry_r = &mut self.dry_r[..n];
        dry_l.copy_from_slice(left);
        dry_r.copy_from_slice(right);

        for stage in &mut self.stages {
            stage.process(left, right);
        }

        // Delay the dry copy by the chain latency (always, so it is continuous across toggles).
        if self.latency > 0 {
            let mut pos = self.delay_pos;
            for (dl, dr) in dry_l.iter_mut().zip(dry_r.iter_mut()) {
                std::mem::swap(dl, &mut self.delay_l[pos]);
                std::mem::swap(dr, &mut self.delay_r[pos]);
                pos += 1;
                if pos == self.latency {
                    pos = 0;
                }
            }
            self.delay_pos = pos;
        }

        let target = if self.bypassed { fade_len } else { 0 };
        // Crossfade while the fade is moving; the sample on which it settles and everything
        // after it take the settled path, so output never depends on where blocks are cut
        // (no `-0.0 + 0.0` or `inf * 0.0` artefacts from multiplying by exact 0/1).
        let mut i = 0;
        while i < n && self.fade_pos != target {
            if self.fade_pos < target {
                self.fade_pos += 1;
            } else {
                self.fade_pos -= 1;
            }
            if self.fade_pos == target {
                break;
            }
            let gw = self.wet_gain[self.fade_pos];
            let gd = self.dry_gain[self.fade_pos];
            left[i] = left[i] * gw + dry_l[i] * gd;
            right[i] = right[i] * gw + dry_r[i] * gd;
            #[cfg(feature = "gain-trace")]
            if let Some(trace) = self.fade_trace.as_mut() {
                trace.record(gw);
            }
            i += 1;
        }
        #[cfg(feature = "gain-trace")]
        if let Some(trace) = self.fade_trace.as_mut() {
            // Settled samples: fully dry if bypassed, fully processed otherwise.
            let settled = if self.fade_pos == target && self.bypassed {
                0.0
            } else {
                1.0
            };
            for _ in i..n {
                trace.record(settled);
            }
        }
        if self.fade_pos == target && self.bypassed {
            left[i..].copy_from_slice(&dry_l[i..]);
            right[i..].copy_from_slice(&dry_r[i..]);
        }

        flush_denormals(left);
        flush_denormals(right);
    }
}

impl AudioStage for Chain {
    fn prepare(&mut self, sample_rate: u32, max_block: usize) {
        let max_block = max_block.max(1);
        self.max_block = max_block;
        for stage in &mut self.stages {
            stage.prepare(sample_rate, max_block);
        }
        self.latency = self.stages.iter().map(|s| s.latency_samples()).sum();

        self.dry_l = vec![0.0; max_block];
        self.dry_r = vec![0.0; max_block];
        self.delay_l = vec![0.0; self.latency];
        self.delay_r = vec![0.0; self.latency];
        self.delay_pos = 0;

        let fade_len = ((sample_rate as f32 * self.fade_ms / 1000.0).round() as usize).max(1);
        self.wet_gain = Vec::with_capacity(fade_len + 1);
        self.dry_gain = Vec::with_capacity(fade_len + 1);
        for k in 0..=fade_len {
            let t = k as f64 / fade_len as f64;
            let wet = (0.5 * (1.0 + (std::f64::consts::PI * t).cos())) as f32;
            self.wet_gain.push(wet);
            self.dry_gain.push(1.0 - wet);
        }
        // Exact endpoints so the settled states are bit-exact wet or dry.
        self.wet_gain[0] = 1.0;
        self.dry_gain[0] = 0.0;
        self.wet_gain[fade_len] = 0.0;
        self.dry_gain[fade_len] = 1.0;

        self.fade_pos = if self.bypassed { fade_len } else { 0 };
        #[cfg(feature = "gain-trace")]
        {
            self.has_history = false;
        }
    }

    /// Process `left`/`right` in place. Blocks longer than `max_block` are split internally.
    /// If the channel lengths differ (a caller bug) only the common prefix is processed and the
    /// longer channel's tail is zeroed, so unprocessed audio never leaks through.
    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        debug_assert_eq!(left.len(), right.len(), "channel length mismatch");
        debug_assert!(self.max_block > 0, "Chain::process before prepare");
        let n = left.len().min(right.len());
        left[n..].fill(0.0);
        right[n..].fill(0.0);
        if self.max_block == 0 {
            return;
        }
        #[cfg(feature = "gain-trace")]
        {
            self.has_history |= n > 0;
        }
        for (l, r) in left[..n]
            .chunks_mut(self.max_block)
            .zip(right[..n].chunks_mut(self.max_block))
        {
            self.process_block(l, r);
        }
    }

    /// Sum of stage latencies, as measured at the last `prepare` (0 before it).
    fn latency_samples(&self) -> usize {
        self.latency
    }

    fn reset(&mut self) {
        for stage in &mut self.stages {
            stage.reset();
        }
        self.delay_l.fill(0.0);
        self.delay_r.fill(0.0);
        self.delay_pos = 0;
        if !self.wet_gain.is_empty() {
            self.fade_pos = if self.bypassed { self.fade_len() } else { 0 };
        }
        #[cfg(feature = "gain-trace")]
        {
            self.has_history = false;
        }
    }

    #[cfg(feature = "gain-trace")]
    fn clear_gain_trace(&mut self) {
        for stage in &mut self.stages {
            stage.clear_gain_trace();
        }
        if let Some(trace) = self.fade_trace.as_mut() {
            trace.clear();
        }
        self.window_has_history = self.has_history;
    }

    /// Enable gain tracing on every stage and on the bypass crossfade, each able to hold
    /// `capacity` samples (the number of samples that will be processed). Allocates; call
    /// before processing, outside the realtime thread.
    #[cfg(feature = "gain-trace")]
    fn enable_gain_trace(&mut self, capacity: usize) {
        for stage in &mut self.stages {
            stage.enable_gain_trace(capacity);
        }
        self.fade_trace = Some(crate::GainTrace::with_capacity(capacity));
        self.window_has_history = self.has_history;
    }
}

#[cfg(feature = "gain-trace")]
impl Chain {
    /// Per-sample wet weight `w[n]` of the bypass crossfade since the last trace clear, in
    /// chain output time: output = `w * processed + (1 - w) * latency-aligned dry`.
    pub fn bypass_trace(&self) -> Option<&crate::GainTrace> {
        self.fade_trace.as_ref()
    }

    /// Linear model and latency of every stage, in processing order.
    pub fn stage_models(&self) -> impl Iterator<Item = crate::StageModel<'_>> + '_ {
        self.stages.iter().map(|s| crate::StageModel {
            model: s.linear_model(),
            latency_samples: s.latency_samples(),
        })
    }

    /// Check that every trace needed for attribution is present, complete and consistent and
    /// that no stage is [`Opaque`](crate::LinearModel::Opaque). Fixed filters are accepted.
    ///
    /// A trace window opened (enable or clear) after audio was processed, without a
    /// `reset`/`prepare` in between, is refused with
    /// [`TraceError::HistoryBeforeWindow`](crate::TraceError::HistoryBeforeWindow) when that
    /// earlier audio can still reach the window's output: any latency (delay lines hold it,
    /// and the gain it was scaled by was never recorded) or any filter stage (its state
    /// holds it). Zero-latency gain-only chains are memoryless and accepted. Allocation-free.
    pub fn validate_traces(&self) -> Result<(), crate::TraceError> {
        use crate::{LinearModel, TraceError};
        let fade = self.fade_trace.as_ref().ok_or(TraceError::NotEnabled)?;
        if self.window_has_history
            && (self.latency > 0
                || self
                    .stages
                    .iter()
                    .any(|s| matches!(s.linear_model(), LinearModel::Filter(_))))
        {
            return Err(TraceError::HistoryBeforeWindow {
                latency_samples: self.latency,
            });
        }
        if fade.dropped() > 0 {
            return Err(TraceError::Truncated {
                index: None,
                dropped: fade.dropped(),
            });
        }
        let len = fade.samples().len();
        for (index, stage) in self.stages.iter().enumerate() {
            match stage.linear_model() {
                LinearModel::Delay | LinearModel::Filter(_) => {}
                LinearModel::Opaque => return Err(TraceError::Opaque { index }),
                LinearModel::Gain(trace) => {
                    if trace.dropped() > 0 {
                        return Err(TraceError::Truncated {
                            index: Some(index),
                            dropped: trace.dropped(),
                        });
                    }
                    if trace.samples().len() != len {
                        return Err(TraceError::LengthMismatch {
                            index,
                            len: trace.samples().len(),
                            expected: len,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Gain applied to the mix (plan R3): for every output sample `n` since the last trace
    /// clear, `w[n] * prod_i g_i[n - D_i] + (1 - w[n])`, where `g_i` is stage `i`'s recorded
    /// gain, `D_i` the latency of the stages after it and `w` the bypass crossfade wet weight.
    ///
    /// Output `n` is this gain times the input at `n - latency_samples()`. That is the exact
    /// chain operator when every stage is a [`Delay`](crate::LinearModel::Delay) or
    /// [`Gain`](crate::LinearModel::Gain). A [`Filter`](crate::LinearModel::Filter) stage does
    /// not commute with a time-varying gain, so this returns
    /// [`TraceError::Filter`](crate::TraceError::Filter) rather than a misleading product;
    /// attribution through filters replays [`stage_models`](Chain::stage_models) in order.
    /// Allocates; not for the realtime thread.
    pub fn mix_gain_trace(&self) -> Result<Vec<f64>, crate::TraceError> {
        use crate::{LinearModel, TraceError};
        self.validate_traces()?;
        let fade = self.fade_trace.as_ref().ok_or(TraceError::NotEnabled)?;
        let len = fade.samples().len();
        let mut wet = vec![1.0f64; len];
        let mut downstream: usize = self.stages.iter().map(|s| s.latency_samples()).sum();
        for (index, stage) in self.stages.iter().enumerate() {
            downstream -= stage.latency_samples();
            match stage.linear_model() {
                LinearModel::Delay => {}
                LinearModel::Filter(_) => return Err(TraceError::Filter { index }),
                LinearModel::Opaque => return Err(TraceError::Opaque { index }),
                LinearModel::Gain(trace) => {
                    // Output n saw this stage at its output time n - downstream; earlier
                    // outputs are downstream delay-line zeros (validate_traces guarantees
                    // the window started from clean state), so their gain is irrelevant.
                    for (w, &gi) in wet.iter_mut().skip(downstream).zip(trace.samples()) {
                        *w *= gi as f64;
                    }
                }
            }
        }
        Ok(wet
            .iter()
            .zip(fade.samples())
            .map(|(&g, &w)| {
                let w = w as f64;
                w * g + (1.0 - w)
            })
            .collect())
    }
}
