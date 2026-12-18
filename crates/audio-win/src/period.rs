//! Device and engine period reports (plan R4: log `GetSharedModeEnginePeriod` per endpoint).

use serde::{Deserialize, Serialize};

/// Convert a `REFERENCE_TIME` (100 ns units) to milliseconds.
pub fn hns_to_ms(hns: i64) -> f64 {
    hns as f64 / 10_000.0
}

/// Convert a frame count at `sample_rate` to milliseconds; 0 when the rate is 0.
pub fn frames_to_ms(frames: u32, sample_rate: u32) -> f64 {
    if sample_rate == 0 {
        0.0
    } else {
        f64::from(frames) * 1000.0 / f64::from(sample_rate)
    }
}

/// `IAudioClient::GetDevicePeriod`: the shared-mode default period and the exclusive-mode minimum.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DevicePeriod {
    /// Default (shared-mode) period, 100 ns units.
    pub default_hns: i64,
    /// Minimum (exclusive-mode) period, 100 ns units.
    pub minimum_hns: i64,
    /// `default_hns` in ms.
    pub default_ms: f64,
    /// `minimum_hns` in ms.
    pub minimum_ms: f64,
}

impl DevicePeriod {
    /// Build from the raw OS values.
    pub fn from_hns(default_hns: i64, minimum_hns: i64) -> Self {
        Self {
            default_hns,
            minimum_hns,
            default_ms: hns_to_ms(default_hns),
            minimum_ms: hns_to_ms(minimum_hns),
        }
    }
}

/// `IAudioClient3::GetSharedModeEnginePeriod` for the endpoint's mix format.
///
/// Low-latency shared mode may use any period `min + k * fundamental <= max`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EnginePeriod {
    /// Rate the frame counts refer to (the mix format's rate).
    pub sample_rate: u32,
    /// Default period, frames.
    pub default_frames: u32,
    /// Period granularity, frames.
    pub fundamental_frames: u32,
    /// Smallest period, frames.
    pub min_frames: u32,
    /// Largest period, frames.
    pub max_frames: u32,
    /// `default_frames` in ms.
    pub default_ms: f64,
    /// `fundamental_frames` in ms.
    pub fundamental_ms: f64,
    /// `min_frames` in ms.
    pub min_ms: f64,
    /// `max_frames` in ms.
    pub max_ms: f64,
}

impl EnginePeriod {
    /// Build from the raw OS values.
    pub fn from_frames(
        sample_rate: u32,
        default_frames: u32,
        fundamental_frames: u32,
        min_frames: u32,
        max_frames: u32,
    ) -> Self {
        Self {
            sample_rate,
            default_frames,
            fundamental_frames,
            min_frames,
            max_frames,
            default_ms: frames_to_ms(default_frames, sample_rate),
            fundamental_ms: frames_to_ms(fundamental_frames, sample_rate),
            min_ms: frames_to_ms(min_frames, sample_rate),
            max_ms: frames_to_ms(max_frames, sample_rate),
        }
    }

    /// Whether the engine allows a non-zero period below its default (true low-latency
    /// support). A zero minimum is a driver reporting nonsense, not low latency.
    pub fn supports_low_latency(&self) -> bool {
        self.min_frames > 0 && self.min_frames < self.default_frames
    }
}

/// An OS call that failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsFailure {
    /// `HRESULT` (or Win32 error) as unsigned hex-able value, when there is one.
    pub code: Option<u32>,
    /// OS message.
    pub message: String,
}

/// Outcome of `GetDevicePeriod`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DevicePeriodProbe {
    /// The call succeeded.
    Ok(DevicePeriod),
    /// The call failed.
    Error(OsFailure),
}

/// Outcome of `GetSharedModeEnginePeriod`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EnginePeriodProbe {
    /// The call succeeded.
    Ok(EnginePeriod),
    /// `IAudioClient3` is missing or the driver returned `E_NOTIMPL`; only the default device
    /// period is available.
    NotSupported {
        /// Which of the two cases, for humans.
        detail: String,
    },
    /// The call failed for another reason.
    Error(OsFailure),
}

/// Both period probes for one endpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeriodReport {
    /// `IAudioClient::GetDevicePeriod`.
    pub device: DevicePeriodProbe,
    /// `IAudioClient3::GetSharedModeEnginePeriod`.
    pub engine: EnginePeriodProbe,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hns_conversion() {
        assert_eq!(hns_to_ms(100_000), 10.0);
        assert_eq!(hns_to_ms(30_000), 3.0);
        assert_eq!(hns_to_ms(26_667), 2.6667);
        assert_eq!(hns_to_ms(0), 0.0);
    }

    #[test]
    fn frames_conversion() {
        assert_eq!(frames_to_ms(480, 48_000), 10.0);
        assert_eq!(frames_to_ms(128, 48_000), 128.0 / 48.0);
        assert_eq!(frames_to_ms(48, 48_000), 1.0);
        assert_eq!(frames_to_ms(441, 44_100), 10.0);
        assert_eq!(frames_to_ms(480, 0), 0.0);
    }

    #[test]
    fn engine_period_fields() {
        let p = EnginePeriod::from_frames(48_000, 480, 48, 144, 480);
        assert_eq!(p.default_ms, 10.0);
        assert_eq!(p.fundamental_ms, 1.0);
        assert_eq!(p.min_ms, 3.0);
        assert_eq!(p.max_ms, 10.0);
        assert!(p.supports_low_latency());
        assert!(!EnginePeriod::from_frames(48_000, 480, 480, 480, 480).supports_low_latency());
        assert!(
            !EnginePeriod::from_frames(48_000, 480, 0, 0, 480).supports_low_latency(),
            "a zero minimum period is not low-latency support"
        );
    }

    #[test]
    fn device_period_fields() {
        let p = DevicePeriod::from_hns(100_000, 30_000);
        assert_eq!(p.default_ms, 10.0);
        assert_eq!(p.minimum_ms, 3.0);
    }
}
