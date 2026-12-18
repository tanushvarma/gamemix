//! OS audio stream contracts (plan R7).
//!
//! # Block delivery
//!
//! Both directions are *pull* based and non-blocking: the realtime thread calls
//! [`CaptureSource::wait`] (the only call allowed to block, and only up to its timeout), then
//! drains whatever is available with [`CaptureSource::read`], processes it through the chain in
//! blocks of any size `1..=max_block`, and pushes it with [`RenderSink::write`] up to
//! [`RenderSink::writable_frames`] (a render-driven loop uses [`RenderSink::wait`] instead).
//! Audio crosses the boundary as planar `f32` stereo in `[-1.0, 1.0]`; backends convert from
//! and to the device's mix format (float or int), never between sample rates.
//!
//! Planar buffer pairs may differ in length; a call then transfers at most
//! `min(left.len(), right.len())` frames ([`stereo_frames`]) and never panics.
//!
//! # Threading
//!
//! Streams are **not** required to be `Send`: WASAPI's `IAudioClient`, `IAudioCaptureClient`
//! and `IAudioRenderClient` are bound to the COM apartment of the thread that created them, and
//! `windows-rs` deliberately does not mark them `Send`. So a stream is built **on the realtime
//! thread** that will use it, from a `Send` factory closure ([`CaptureFactory`],
//! [`RenderFactory`]) moved there by the caller:
//!
//! ```
//! # use audio_win::{AudioError, CaptureSource, CaptureFactory};
//! fn spawn_capture(open: CaptureFactory) -> std::thread::JoinHandle<Result<(), AudioError>> {
//!     std::thread::spawn(move || {
//!         // COM init + MMCSS registration happen here, then the stream is created here.
//!         let mut capture = open()?;
//!         capture.start()?;
//!         // ... wait / read loop ...
//!         capture.stop()
//!     })
//! }
//! ```
//!
//! Backends never `unsafe impl Send` for a stream. [`Clock`] is `Send + Sync` because it is
//! shared between the realtime thread and the control thread.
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

/// `AUDCLNT_E_DEVICE_INVALIDATED`: the endpoint was unplugged, disabled or reconfigured.
pub const AUDCLNT_E_DEVICE_INVALIDATED: u32 = 0x8889_0004;
/// `AUDCLNT_E_SERVICE_NOT_RUNNING`: the Windows Audio service is stopped.
pub const AUDCLNT_E_SERVICE_NOT_RUNNING: u32 = 0x8889_0010;

impl AudioError {
    /// Map a failed `HRESULT` from an audio call to an error with the right recovery:
    /// `AUDCLNT_E_DEVICE_INVALIDATED` is [`AudioError::DeviceLost`] (wait for the device), a
    /// stopped audio service is [`AudioError::NoEndpoint`], anything else is
    /// [`AudioError::Os`] (reopen the stream). Backends must use this instead of wrapping the
    /// code in `Os` directly.
    pub fn from_hresult(hresult: u32) -> Self {
        match hresult {
            AUDCLNT_E_DEVICE_INVALIDATED => Self::DeviceLost,
            AUDCLNT_E_SERVICE_NOT_RUNNING => Self::NoEndpoint,
            other => Self::Os(other),
        }
    }
}

/// Frames a planar stereo transfer may move: the shorter of the two channel buffers, capped
/// at what the device can take or give right now.
pub fn stereo_frames(left_len: usize, right_len: usize, available: usize) -> usize {
    left_len.min(right_len).min(available)
}

/// Builds a capture stream on the thread that calls it (see the module docs on threading).
pub type CaptureFactory = Box<dyn FnOnce() -> Result<Box<dyn CaptureSource>, AudioError> + Send>;
/// Builds a render stream on the thread that calls it (see the module docs on threading).
pub type RenderFactory = Box<dyn FnOnce() -> Result<Box<dyn RenderSink>, AudioError> + Send>;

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
    /// Frames written into the caller's buffers (`0..=min(left.len(), right.len())`); 0 means
    /// nothing pending.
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
/// stream. Dropping the source releases the device. Not `Send`: create it on the thread that
/// uses it, via a [`CaptureFactory`].
pub trait CaptureSource {
    /// Stream format; always 48 kHz stereo once opened.
    fn format(&self) -> StreamFormat;
    /// Start the stream.
    fn start(&mut self) -> Result<(), AudioError>;
    /// Stop the stream; pending frames are discarded.
    fn stop(&mut self) -> Result<(), AudioError>;
    /// Block until at least one frame is available or `timeout_ms` elapses; returns whether
    /// data is ready. The only blocking call in this trait.
    fn wait(&mut self, timeout_ms: u32) -> Result<bool, AudioError>;
    /// Copy up to [`stereo_frames`]`(left.len(), right.len(), available)` frames into planar
    /// buffers without blocking, allocating or locking. Buffers of different lengths are
    /// allowed; only the common prefix is written.
    fn read(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<CaptureInfo, AudioError>;
    /// Current capture position.
    fn position(&self) -> Result<DevicePosition, AudioError>;
}

/// A stream rendering stereo audio (e.g. the physical headset).
///
/// Same lifecycle as [`CaptureSource`], and likewise not `Send` (use a [`RenderFactory`]).
/// If the caller falls behind, the device plays silence (an underrun); callers detect it as
/// `writable_frames() == buffer_frames()`, i.e. nothing left queued.
pub trait RenderSink {
    /// Stream format; always 48 kHz stereo once opened.
    fn format(&self) -> StreamFormat;
    /// Total device buffer size in frames (fixed once opened). `writable_frames()` never
    /// exceeds it, and reaching it means the queue ran dry.
    fn buffer_frames(&self) -> usize;
    /// Start the stream.
    fn start(&mut self) -> Result<(), AudioError>;
    /// Stop the stream; queued frames are discarded.
    fn stop(&mut self) -> Result<(), AudioError>;
    /// Block until at least one frame can be written or `timeout_ms` elapses; returns whether
    /// space is available. The only blocking call in this trait.
    fn wait(&mut self, timeout_ms: u32) -> Result<bool, AudioError>;
    /// Frames that can be written right now without blocking (`0..=buffer_frames()`).
    fn writable_frames(&self) -> Result<usize, AudioError>;
    /// Write up to [`stereo_frames`]`(left.len(), right.len(), writable_frames())` planar
    /// frames without blocking, allocating or locking; returns frames accepted. Buffers of
    /// different lengths are allowed; only the common prefix is written.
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
            AudioError::from_hresult(AUDCLNT_E_DEVICE_INVALIDATED).recovery(),
            Recovery::WaitForDevice,
            "an invalidated device must wait for the device, not spin reopening"
        );
        assert_eq!(
            AudioError::from_hresult(AUDCLNT_E_SERVICE_NOT_RUNNING).recovery(),
            Recovery::WaitForDevice
        );
        assert_eq!(
            AudioError::from_hresult(0x8889_0001),
            AudioError::Os(0x8889_0001)
        );
        assert_eq!(
            AudioError::Os(0x8889_0001).recovery(),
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
            AudioError::Os(0x8889_0001).to_string(),
            "OS audio error 0x88890001"
        );
    }

    #[test]
    fn mismatched_planar_lengths_clamp_to_the_shorter() {
        assert_eq!(stereo_frames(64, 32, 1000), 32);
        assert_eq!(stereo_frames(32, 64, 1000), 32);
        assert_eq!(stereo_frames(64, 64, 10), 10);
        assert_eq!(stereo_frames(0, 64, 10), 0);
    }

    /// A stream holding a non-`Send` handle (like a windows-rs COM interface), built on the
    /// realtime thread from a `Send` factory. Would not compile if the traits required `Send`.
    struct ThreadBoundSink {
        _com_like: std::rc::Rc<()>,
        queued: usize,
    }

    impl RenderSink for ThreadBoundSink {
        fn format(&self) -> StreamFormat {
            StreamFormat::STEREO_48K
        }
        fn buffer_frames(&self) -> usize {
            480
        }
        fn start(&mut self) -> Result<(), AudioError> {
            Ok(())
        }
        fn stop(&mut self) -> Result<(), AudioError> {
            self.queued = 0;
            Ok(())
        }
        fn wait(&mut self, _timeout_ms: u32) -> Result<bool, AudioError> {
            Ok(self.queued < self.buffer_frames())
        }
        fn writable_frames(&self) -> Result<usize, AudioError> {
            Ok(self.buffer_frames() - self.queued)
        }
        fn write(&mut self, left: &[f32], right: &[f32]) -> Result<usize, AudioError> {
            let n = stereo_frames(left.len(), right.len(), self.writable_frames()?);
            self.queued += n;
            Ok(n)
        }
        fn position(&self) -> Result<DevicePosition, AudioError> {
            Ok(DevicePosition::default())
        }
    }

    #[test]
    fn non_send_streams_are_built_on_their_thread() {
        let factory: RenderFactory = Box::new(|| {
            Ok(Box::new(ThreadBoundSink {
                _com_like: std::rc::Rc::new(()),
                queued: 0,
            }))
        });
        let written = std::thread::spawn(move || {
            let mut sink = factory()?;
            sink.start()?;
            assert!(sink.wait(0)?);
            assert_eq!(sink.writable_frames()?, sink.buffer_frames());
            let a = sink.write(&[0.0; 400], &[0.0; 300])?;
            let b = sink.write(&[0.0; 400], &[0.0; 400])?;
            Ok::<_, AudioError>((a, b, sink.wait(0)?))
        })
        .join()
        .unwrap()
        .unwrap();
        assert_eq!(written, (300, 180, false));
    }
}
