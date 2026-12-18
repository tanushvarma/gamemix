//! [`Clock`] implementations: the real host clock and a manually driven one for tests.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::io::Clock;

/// The host's monotonic clock.
///
/// On Windows this is `QueryPerformanceCounter` scaled to nanoseconds, the same timeline as the
/// QPC positions WASAPI reports (`IAudioCaptureClient::GetBuffer`, `IAudioClock::GetPosition`,
/// both in 100 ns units: multiply by 100). Elsewhere it is [`std::time::Instant`] since the
/// first call in the process.
#[derive(Debug, Clone, Copy, Default)]
pub struct MonotonicClock;

impl Clock for MonotonicClock {
    #[cfg(windows)]
    fn now_nanos(&self) -> u64 {
        crate::wasapi::qpc_nanos()
    }

    #[cfg(not(windows))]
    fn now_nanos(&self) -> u64 {
        use std::sync::OnceLock;
        use std::time::Instant;
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        let elapsed = EPOCH.get_or_init(Instant::now).elapsed();
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    }
}

/// A clock that only moves when told to, for deterministic tests of drift control.
#[derive(Debug, Default)]
pub struct ManualClock {
    nanos: AtomicU64,
}

impl ManualClock {
    /// A clock reading `start_nanos`.
    pub fn new(start_nanos: u64) -> Self {
        Self {
            nanos: AtomicU64::new(start_nanos),
        }
    }

    /// Move the clock forward by `delta_nanos` (saturating).
    pub fn advance(&self, delta_nanos: u64) {
        let mut current = self.nanos.load(Ordering::Acquire);
        loop {
            let next = current.saturating_add(delta_nanos);
            match self.nanos.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }
}

impl Clock for ManualClock {
    fn now_nanos(&self) -> u64 {
        self.nanos.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_clock_never_goes_backwards() {
        let clock = MonotonicClock;
        let mut last = clock.now_nanos();
        for _ in 0..1000 {
            let now = clock.now_nanos();
            assert!(now >= last);
            last = now;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        let later = clock.now_nanos();
        assert!(
            later >= last + 1_000_000,
            "clock did not advance across a 5 ms sleep: {last} -> {later}"
        );
    }

    #[test]
    fn manual_clock_moves_only_when_advanced() {
        let clock = ManualClock::new(10);
        assert_eq!(clock.now_nanos(), 10);
        clock.advance(5);
        assert_eq!(clock.now_nanos(), 15);
        clock.advance(u64::MAX);
        assert_eq!(clock.now_nanos(), u64::MAX);
    }

    #[test]
    fn clocks_are_object_safe() {
        let clocks: [&dyn Clock; 2] = [&MonotonicClock, &ManualClock::new(1)];
        assert!(clocks.iter().all(|c| c.now_nanos() < u64::MAX));
    }
}
