/// Fixed-capacity, allocation-free recorder of per-sample linear gain (plan R3).
///
/// TODO(T3a): shadow-gain attribution needs the chain-level product of all stage traces
/// (aligned for per-stage latency); today each stage exposes only its own trace.
///
/// Capacity is reserved up front (outside `process`). Samples beyond capacity are dropped and
/// counted, never reallocated.
#[derive(Debug, Clone, Default)]
pub struct GainTrace {
    samples: Vec<f32>,
    dropped: u64,
}

impl GainTrace {
    /// Create a trace able to hold `capacity` samples without reallocating.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            samples: Vec::with_capacity(capacity),
            dropped: 0,
        }
    }

    /// Record one gain value. Never allocates.
    #[inline(always)]
    pub fn record(&mut self, gain: f32) {
        if self.samples.len() < self.samples.capacity() {
            self.samples.push(gain);
        } else {
            self.dropped += 1;
        }
    }

    /// Recorded gains, oldest first.
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Number of samples dropped because the trace was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Maximum number of samples held.
    pub fn capacity(&self) -> usize {
        self.samples.capacity()
    }

    /// Forget recorded samples, keeping the allocation.
    pub fn clear(&mut self) {
        self.samples.clear();
        self.dropped = 0;
    }
}
