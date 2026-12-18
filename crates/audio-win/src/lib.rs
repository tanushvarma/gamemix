//! OS audio I/O for gamemix.
//!
//! Every OS call sits behind [`CaptureSource`], [`RenderSink`] and [`Clock`] (plan R7) so the
//! ring buffer, drift controller and resampler can be tested on any OS with simulated devices.
//! The WASAPI backend lives in the Windows-only `wasapi` module (T2a).
#![warn(missing_docs)]

mod format;
mod io;

pub use format::{require_supported, StreamFormat, REQUIRED_CHANNELS, REQUIRED_SAMPLE_RATE};
pub use io::{AudioError, CaptureSource, Clock, RenderSink};

#[cfg(windows)]
pub mod wasapi;
