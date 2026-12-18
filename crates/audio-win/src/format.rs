use crate::io::AudioError;

/// The only sample rate gamemix accepts (plan R6: no implicit conversion).
pub const REQUIRED_SAMPLE_RATE: u32 = 48_000;
/// The only channel count gamemix accepts.
pub const REQUIRED_CHANNELS: u16 = 2;

/// Mix format of an endpoint stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamFormat {
    /// Frames per second.
    pub sample_rate: u32,
    /// Interleaved channels per frame.
    pub channels: u16,
}

impl StreamFormat {
    /// 48 kHz stereo.
    pub const STEREO_48K: Self = Self {
        sample_rate: REQUIRED_SAMPLE_RATE,
        channels: REQUIRED_CHANNELS,
    };
}

/// Accept 48 kHz stereo, reject everything else with [`AudioError::UnsupportedFormat`].
pub fn require_supported(format: StreamFormat) -> Result<(), AudioError> {
    if format == StreamFormat::STEREO_48K {
        Ok(())
    } else {
        Err(AudioError::UnsupportedFormat(format))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_48k_stereo_is_supported() {
        assert!(require_supported(StreamFormat::STEREO_48K).is_ok());
        for bad in [
            StreamFormat {
                sample_rate: 44_100,
                channels: 2,
            },
            StreamFormat {
                sample_rate: 48_000,
                channels: 1,
            },
            StreamFormat {
                sample_rate: 48_000,
                channels: 8,
            },
        ] {
            let err = require_supported(bad).unwrap_err();
            assert!(matches!(err, AudioError::UnsupportedFormat(f) if f == bad));
            assert!(err.to_string().contains("48000 Hz"));
        }
    }
}
