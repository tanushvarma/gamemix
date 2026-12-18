//! OS audio stream contracts (plan R7).
//!
//! # Block delivery
//!
//! Both directions are *pull* based and non-blocking: the realtime thread calls
//! [`CaptureSource::wait`] (the only call allowed to block, and only up to its timeout), then
//! drains whatever is available with [`CaptureSource::read`], processes it through the chain in
//! blocks of any size `1..=max_block`, and pushes it with [`RenderSink::write`] up to
//! [`RenderSink::writable_frames`]. Audio crosses the boundary as planar `f32` stereo in
//! `[-1.0, 1.0]`; backends convert from and to the device's mix format (float or int), never
//! between sample rates.
//!
//! # Timestamps
//!
//! Every stream counts frames in its own device clock domain ([`DevicePosition::frames`]).
//! Where the OS reports when a frame passed the device (WASAPI's QPC position), backends also
//! report it as `host_time_nanos`, on the same timeline as [`MonotonicClock`](crate::MonotonicClock)
//! (on Windows both derive from `QueryPerformanceCounter`). The drift controller compares the
//! two device positions against host time; the latency harness compares host times.
//!
//! # Errors
//!
//! Every fallible call returns [`AudioError`]; [`AudioError::recovery`] says what the caller
//! should do. Data gaps (capture overflow, device glitch) are not errors: they are reported as
//! [`CaptureInfo::discontinuity`] and the stream keeps running.

use crate::format::StreamFormat;

/// Errors from audio endpoints.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioError {
    /// No matching endpoint is present (e.g. VB-CABLE not installed, or no audio devices).
    #[error("audio endpoint not found")]
    NoEndpoint,
    /// The endpoint mix format is not 48000 Hz stereo.
    #[error(
        "unsupported format {}Hz/{}ch; gamemix requires 48000 Hz stereo",
        .0.sample_rate,
        .0.channels
    )]
    UnsupportedFormat(StreamFormat),
    /// The endpoint was removed or invalidated; the stream must be rebuilt.
    #[error("audio device lost")]
    DeviceLost,
    /// The OS does not provide this feature (e.g. `IAudioClient3` or process loopback missing).
    #[error("not supported by this OS: {0}")]
    NotSupported(&'static str),
    /// The OS returned an error code (e.g. an `HRESULT`).
    #[error("OS audio error 0x{0:08x}")]
    Os(u32),
}

/// What the caller should do after an [`AudioError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// Tear the stream down and open it again (same endpoint, same format).
    ReopenStream,
    /// Wait for a device-arrival or default-device-change notification, then reopen.
    WaitForDevice,
    /// Retrying will not help; surface the message to the user (e.g. fix the device format).
    UserAction,
}

impl AudioError {
    /// Recommended reaction to this error.
    pub fn recovery(&self) -> Recovery {
        match self {
            Self::DeviceLost | Self::NoEndpoint => Recovery::WaitForDevice,
            Self::Os(_) => Recovery::ReopenStream,
            Self::UnsupportedFormat(_) | Self::NotSupported(_) => Recovery::UserAction,
        }
    }
}

/// A device frame counter, optionally tied to host time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DevicePosition {
    /// Frames since `start`, in the device's clock domain.
    pub frames: u64,
    /// Host time (nanoseconds, [`Clock`] timeline) at which `frames` was reached, if known.
    pub host_time_nanos: Option<u64>,
}

/// What one [`CaptureSource::read`] delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureInfo {
    /// Frames written into the caller's buffers (`0..=left.len()`); 0 means nothing pending.
    pub frames: usize,
    /// Position of the first delivered frame. Meaningless when `frames == 0`.
    pub position: DevicePosition,
    /// Frames were lost or zero-filled before this block (overflow or device glitch).
    pub discontinuity: bool,
}

/// A stream of captured stereo audio (e.g. the VB-CABLE output endpoint).
///
/// Lifecycle: opened by a backend-specific constructor (which validates the format), then
/// `start` -> any number of `wait`/`read` -> `stop`. `start` after `stop` resumes the same
/// stream. Dropping the source releases the device.
pub trait CaptureSource: Send {
    /// Stream format; always 48 kHz stereo once opened.
    fn format(&self) -> StreamFormat;
    /// Start the stream.
    fn start(&mut self) -> Result<(), AudioError>;
    /// Stop the stream; pending frames are discarded.
    fn stop(&mut self) -> Result<(), AudioError>;
    /// Block until at least one frame is available or `timeout_ms` elapses; returns whether
    /// data is ready. The only blocking call in this trait.
    fn wait(&mut self, timeout_ms: u32) -> Result<bool, AudioError>;
    /// Copy up to `left.len()` available frames into planar buffers without blocking,
    /// allocating or locking. Requires `left.len() == right.len()`.
    fn read(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<CaptureInfo, AudioError>;
    /// Current capture position.
    fn position(&self) -> Result<DevicePosition, AudioError>;
}

/// A stream rendering stereo audio (e.g. the physical headset).
///
/// Same lifecycle as [`CaptureSource`]. If the caller falls behind, the device plays silence
/// (an underrun); callers detect it as `writable_frames()` reaching the full buffer size.
pub trait RenderSink: Send {
    /// Stream format; always 48 kHz stereo once opened.
    fn format(&self) -> StreamFormat;
    /// Start the stream.
    fn start(&mut self) -> Result<(), AudioError>;
    /// Stop the stream; queued frames are discarded.
    fn stop(&mut self) -> Result<(), AudioError>;
    /// Frames that can be written right now without blocking.
    fn writable_frames(&self) -> Result<usize, AudioError>;
    /// Write up to `left.len()` planar frames without blocking, allocating or locking; returns
    /// frames accepted (`<= writable_frames()`). Requires `left.len() == right.len()`.
    fn write(&mut self, left: &[f32], right: &[f32]) -> Result<usize, AudioError>;
    /// Current playback position.
    fn position(&self) -> Result<DevicePosition, AudioError>;
}

/// Monotonic host clock, so drift control can run against simulated time in tests.
pub trait Clock: Send + Sync {
    /// Monotonic time in nanoseconds since an arbitrary epoch fixed for the process.
    fn now_nanos(&self) -> u64;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_policy() {
        assert_eq!(AudioError::DeviceLost.recovery(), Recovery::WaitForDevice);
        assert_eq!(AudioError::NoEndpoint.recovery(), Recovery::WaitForDevice);
        assert_eq!(
            AudioError::Os(0x8889_0004).recovery(),
            Recovery::ReopenStream
        );
        assert_eq!(
            AudioError::UnsupportedFormat(StreamFormat {
                sample_rate: 44_100,
                channels: 2
            })
            .recovery(),
            Recovery::UserAction
        );
        assert_eq!(
            AudioError::NotSupported("IAudioClient3").recovery(),
            Recovery::UserAction
        );
    }

    #[test]
    fn os_error_formats_as_hresult() {
        assert_eq!(
            AudioError::Os(0x8889_0004).to_string(),
            "OS audio error 0x88890004"
        );
    }
}
