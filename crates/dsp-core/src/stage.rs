/// One processing stage of a [`crate::Chain`].
///
/// Lifecycle: construct -> [`prepare`](AudioStage::prepare) -> any number of
/// [`process`](AudioStage::process) / [`reset`](AudioStage::reset) calls. `prepare` may be
/// called again (e.g. after a device change) and must leave the stage in the reset state.
///
/// Denormals: [`crate::Chain`] flushes subnormal samples only at its input and output. Each
/// stage owns denormal handling of its internal state (IIR filter memories, envelope
/// followers, smoothers): such state must never decay into the subnormal range, e.g. by
/// passing it through [`crate::flush_denormal`] once per sample or per block.
pub trait AudioStage: Send {
    /// Allocate all buffers and derive sample-rate dependent coefficients.
    ///
    /// This is the only method allowed to allocate. `max_block` is the largest block length
    /// that will ever be passed to [`process`](AudioStage::process).
    fn prepare(&mut self, sample_rate: u32, max_block: usize);

    /// Process one stereo block in place.
    ///
    /// `left.len() == right.len()` and the length is in `1..=max_block`. Must not allocate,
    /// lock, log, or panic on valid input. Output must be independent of how the stream is
    /// split into blocks.
    fn process(&mut self, left: &mut [f32], right: &mut [f32]);

    /// Constant algorithmic latency introduced by this stage, in samples.
    fn latency_samples(&self) -> usize {
        0
    }

    /// Clear all signal state (delay lines, envelopes) without reallocating.
    fn reset(&mut self);

    /// Per-sample linear gain recorded since the last [`clear_gain_trace`](AudioStage::clear_gain_trace),
    /// if this stage applies a time-varying gain and tracing is enabled (plan R3).
    #[cfg(feature = "gain-trace")]
    fn gain_trace(&self) -> Option<&crate::GainTrace> {
        None
    }

    /// Discard recorded gain samples, keeping the allocation.
    #[cfg(feature = "gain-trace")]
    fn clear_gain_trace(&mut self) {}

    /// Start recording applied gains (up to `capacity` samples) if this stage applies a
    /// time-varying gain. Call outside `process` (allocates). Default: no-op.
    #[cfg(feature = "gain-trace")]
    fn enable_gain_trace(&mut self, _capacity: usize) {}

    /// The exact linear operator this stage applies, for shadow-gain attribution (plan R3).
    ///
    /// The default reports [`LinearModel::Gain`](crate::LinearModel::Gain) when
    /// [`gain_trace`](AudioStage::gain_trace) is available and
    /// [`LinearModel::Opaque`](crate::LinearModel::Opaque) otherwise. Pure delays override
    /// this with `Delay`; fixed linear filters (HPF, EQ) override it with `Filter`. A stage
    /// must never claim a model its `process` does not implement exactly.
    #[cfg(feature = "gain-trace")]
    fn linear_model(&self) -> crate::LinearModel<'_> {
        match self.gain_trace() {
            Some(trace) => crate::LinearModel::Gain(trace),
            None => crate::LinearModel::Opaque,
        }
    }
}
