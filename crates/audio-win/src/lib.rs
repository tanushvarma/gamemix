//! OS audio I/O for gamemix.
//!
//! Every OS call sits behind [`CaptureSource`], [`RenderSink`] and [`Clock`] (plan R7) so the
//! ring buffer, drift controller and resampler can be tested on any OS with simulated devices.
//! Format rules, endpoint descriptions, period maths and the `--selftest` report are
//! platform-neutral; the WASAPI backend in the Windows-only `wasapi` module only gathers facts.
//!
//! `unsafe` is denied everywhere except that FFI module.
#![warn(missing_docs)]
#![deny(unsafe_code)]

mod clock;
mod device;
mod format;
mod io;
mod period;
pub mod report;
pub mod selftest;

pub use clock::{ManualClock, MonotonicClock};
pub use device::{
    check_friendly_name, vb_cable_role, DefaultRole, Direction, EndpointInfo, EndpointState,
    FormatSource, VbCableRole,
};
pub use format::{
    check_mix_format, parse_wave_format, require_supported, wave_format_len, FormatCheck,
    MixFormat, RawExtensible, RawWaveFormat, SampleType, StreamFormat, WaveFormatError,
    EXTENSIBLE_TAIL_SIZE, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, KSDATAFORMAT_SUBTYPE_PCM,
    REQUIRED_CHANNELS, REQUIRED_SAMPLE_RATE, WAVEFORMATEX_SIZE, WAVE_FORMAT_EXTENSIBLE,
    WAVE_FORMAT_IEEE_FLOAT, WAVE_FORMAT_PCM,
};
pub use io::{
    stereo_frames, AudioError, CaptureFactory, CaptureInfo, CaptureSource, Clock, DevicePosition,
    Recovery, RenderFactory, RenderSink, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_SERVICE_NOT_RUNNING,
};
pub use period::{
    frames_to_ms, hns_to_ms, DevicePeriod, DevicePeriodProbe, EnginePeriod, EnginePeriodProbe,
    OsFailure, PeriodReport,
};

#[cfg(windows)]
#[allow(unsafe_code)]
pub mod wasapi;
