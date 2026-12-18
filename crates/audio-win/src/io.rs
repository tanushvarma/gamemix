use crate::format::StreamFormat;

/// Errors from audio endpoints.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioError {
    /// No matching endpoint is present (e.g. VB-CABLE not installed).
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
    /// The OS returned an error code (e.g. an `HRESULT`).
    #[error("OS audio error 0x{0:08x}")]
    Os(u32),
}

/// A stream of captured stereo audio (e.g. the VB-CABLE output endpoint).
///
/// `read` is called from the realtime thread and must not allocate, lock or block.
pub trait CaptureSource: Send {
    /// Stream format; always 48 kHz stereo once opened.
    fn format(&self) -> StreamFormat;
    /// Start the stream.
    fn start(&mut self) -> Result<(), AudioError>;
    /// Stop the stream.
    fn stop(&mut self) -> Result<(), AudioError>;
    /// Copy up to `left.len()` available frames into planar buffers; returns frames written.
    /// `left.len() == right.len()`.
    fn read(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<usize, AudioError>;
    /// Frames captured since `start`, in the device's own clock domain.
    fn device_position(&self) -> u64;
}

/// A stream rendering stereo audio (e.g. the physical headset).
///
/// `write` is called from the realtime thread and must not allocate, lock or block.
pub trait RenderSink: Send {
    /// Stream format; always 48 kHz stereo once opened.
    fn format(&self) -> StreamFormat;
    /// Start the stream.
    fn start(&mut self) -> Result<(), AudioError>;
    /// Stop the stream.
    fn stop(&mut self) -> Result<(), AudioError>;
    /// Frames that can be written right now without blocking.
    fn writable_frames(&self) -> Result<usize, AudioError>;
    /// Write up to `left.len()` planar frames; returns frames accepted.
    fn write(&mut self, left: &[f32], right: &[f32]) -> Result<usize, AudioError>;
    /// Frames played since `start`, in the device's own clock domain.
    fn device_position(&self) -> u64;
}

/// Monotonic host clock, so drift control can run against simulated time in tests.
pub trait Clock: Send + Sync {
    /// Monotonic time in nanoseconds since an arbitrary epoch.
    fn now_nanos(&self) -> u64;
}
