//! Stream formats and the 48 kHz / stereo acceptance rule (plan R6).
//!
//! gamemix never asks the OS to convert formats (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM` is never
//! set), so an endpoint whose shared-mode mix format is not 48 kHz stereo is refused with a
//! message telling the user how to fix it, instead of being silently resampled.

use serde::{Deserialize, Serialize};

use crate::io::AudioError;

/// The only sample rate gamemix accepts (plan R6: no implicit conversion).
pub const REQUIRED_SAMPLE_RATE: u32 = 48_000;
/// The only channel count gamemix accepts.
pub const REQUIRED_CHANNELS: u16 = 2;

/// `WAVE_FORMAT_PCM`.
pub const WAVE_FORMAT_PCM: u16 = 0x0001;
/// `WAVE_FORMAT_IEEE_FLOAT`.
pub const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
/// `WAVE_FORMAT_EXTENSIBLE`.
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_PCM` as a `u128` GUID.
pub const KSDATAFORMAT_SUBTYPE_PCM: u128 = 0x0000_0001_0000_0010_8000_00aa_0038_9b71;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` as a `u128` GUID.
pub const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: u128 = 0x0000_0003_0000_0010_8000_00aa_0038_9b71;

/// Rate and channel count of an opened stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

/// Sample encoding of an endpoint mix format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleType {
    /// IEEE float samples.
    Float,
    /// Signed integer PCM samples.
    Int,
    /// Any other encoding (unknown format tag or sub-format).
    Unknown,
}

/// The `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` fields gamemix reads, copied out of the OS
/// structure so parsing is platform-neutral and unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawWaveFormat {
    /// `wFormatTag`.
    pub format_tag: u16,
    /// `nChannels`.
    pub channels: u16,
    /// `nSamplesPerSec`.
    pub samples_per_sec: u32,
    /// `wBitsPerSample` (container size).
    pub bits_per_sample: u16,
    /// Present when `format_tag == WAVE_FORMAT_EXTENSIBLE` and `cbSize >= 22`.
    pub extensible: Option<RawExtensible>,
}

/// The `WAVEFORMATEXTENSIBLE` tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawExtensible {
    /// `Samples.wValidBitsPerSample`.
    pub valid_bits_per_sample: u16,
    /// `dwChannelMask`.
    pub channel_mask: u32,
    /// `SubFormat` GUID as a `u128`.
    pub sub_format: u128,
}

/// An endpoint's shared-mode mix format, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MixFormat {
    /// Frames per second.
    pub sample_rate: u32,
    /// Channels per frame.
    pub channels: u16,
    /// Sample encoding.
    pub sample_type: SampleType,
    /// Container bits per sample.
    pub bits_per_sample: u16,
    /// Valid bits per sample (equals `bits_per_sample` for non-extensible formats).
    pub valid_bits_per_sample: u16,
    /// Speaker mask, for extensible formats.
    pub channel_mask: Option<u32>,
    /// Raw `wFormatTag`, kept for diagnostics.
    pub format_tag: u16,
}

impl MixFormat {
    /// Decode the OS format fields.
    pub fn from_raw(raw: RawWaveFormat) -> Self {
        let (sample_type, valid_bits, channel_mask) = match (raw.format_tag, raw.extensible) {
            (WAVE_FORMAT_IEEE_FLOAT, _) => (SampleType::Float, raw.bits_per_sample, None),
            (WAVE_FORMAT_PCM, _) => (SampleType::Int, raw.bits_per_sample, None),
            (WAVE_FORMAT_EXTENSIBLE, Some(ext)) => {
                let sample_type = match ext.sub_format {
                    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT => SampleType::Float,
                    KSDATAFORMAT_SUBTYPE_PCM => SampleType::Int,
                    _ => SampleType::Unknown,
                };
                // A zero valid-bits field means "same as the container".
                let valid = if ext.valid_bits_per_sample == 0 {
                    raw.bits_per_sample
                } else {
                    ext.valid_bits_per_sample
                };
                (sample_type, valid, Some(ext.channel_mask))
            }
            _ => (SampleType::Unknown, raw.bits_per_sample, None),
        };
        Self {
            sample_rate: raw.samples_per_sec,
            channels: raw.channels,
            sample_type,
            bits_per_sample: raw.bits_per_sample,
            valid_bits_per_sample: valid_bits,
            channel_mask,
            format_tag: raw.format_tag,
        }
    }

    /// Rate and channel count.
    pub fn stream_format(&self) -> StreamFormat {
        StreamFormat {
            sample_rate: self.sample_rate,
            channels: self.channels,
        }
    }

    /// Short human description, e.g. `48000 Hz, 2 ch, 32-bit float`.
    pub fn describe(&self) -> String {
        let kind = match self.sample_type {
            SampleType::Float => format!("{}-bit float", self.bits_per_sample),
            SampleType::Int if self.valid_bits_per_sample != self.bits_per_sample => format!(
                "{}-bit int in {}-bit container",
                self.valid_bits_per_sample, self.bits_per_sample
            ),
            SampleType::Int => format!("{}-bit int", self.bits_per_sample),
            SampleType::Unknown => format!(
                "unknown encoding (tag 0x{:04x}, {} bits)",
                self.format_tag, self.bits_per_sample
            ),
        };
        format!("{} Hz, {} ch, {kind}", self.sample_rate, self.channels)
    }
}

/// Result of checking a mix format against the 48 kHz / stereo rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatCheck {
    /// Whether gamemix can open this endpoint without conversion.
    pub accepted: bool,
    /// Sample encoding of the mix format (float or int when accepted).
    pub sample_type: SampleType,
    /// Every rule the format breaks; empty when accepted.
    pub reasons: Vec<String>,
    /// One-line verdict for humans.
    pub message: String,
}

/// Size of `WAVEFORMATEX` on the wire (packed, without the `cbSize` extra bytes).
pub const WAVEFORMATEX_SIZE: usize = 18;
/// `cbSize` a `WAVEFORMATEXTENSIBLE` needs to carry its tail.
pub const EXTENSIBLE_TAIL_SIZE: u16 = 22;

/// Why a `WAVEFORMATEX` byte buffer could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WaveFormatError {
    /// The buffer is shorter than the structure it claims to hold.
    #[error("format buffer truncated: {available} bytes, needs {needed}")]
    Truncated {
        /// Bytes the header (and its `cbSize`) require.
        needed: usize,
        /// Bytes actually present.
        available: usize,
    },
    /// `WAVE_FORMAT_EXTENSIBLE` with a `cbSize` too small for the extensible tail.
    #[error("WAVE_FORMAT_EXTENSIBLE with cbSize {cb_size}, needs at least {EXTENSIBLE_TAIL_SIZE}")]
    ExtensibleTooShort {
        /// The `cbSize` found.
        cb_size: u16,
    },
}

/// Bytes the OS structure at the start of `header` occupies: 18 for `WAVE_FORMAT_PCM` (whose
/// `cbSize` is documented as ignored), otherwise `18 + cbSize`. `None` if `header` is shorter
/// than 18 bytes. Lets the FFI side build exactly the slice [`parse_wave_format`] needs.
pub fn wave_format_len(header: &[u8]) -> Option<usize> {
    let header = header.get(..WAVEFORMATEX_SIZE)?;
    let tag = u16::from_le_bytes([header[0], header[1]]);
    let cb_size = u16::from_le_bytes([header[16], header[17]]);
    Some(if tag == WAVE_FORMAT_PCM {
        WAVEFORMATEX_SIZE
    } else {
        WAVEFORMATEX_SIZE + usize::from(cb_size)
    })
}

/// Parse a little-endian `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` byte buffer (as returned by
/// `IAudioClient::GetMixFormat` or stored in `PKEY_AudioEngine_DeviceFormat`), with length
/// checks. Fields are copied verbatim; interpretation (e.g. zero valid bits) happens in
/// [`MixFormat::from_raw`].
pub fn parse_wave_format(bytes: &[u8]) -> Result<RawWaveFormat, WaveFormatError> {
    let needed = wave_format_len(bytes).unwrap_or(WAVEFORMATEX_SIZE);
    if bytes.len() < needed {
        return Err(WaveFormatError::Truncated {
            needed,
            available: bytes.len(),
        });
    }
    let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let u32_at =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let format_tag = u16_at(0);
    let cb_size = u16_at(16);
    let extensible = if format_tag == WAVE_FORMAT_EXTENSIBLE {
        if cb_size < EXTENSIBLE_TAIL_SIZE {
            return Err(WaveFormatError::ExtensibleTooShort { cb_size });
        }
        // GUID layout: Data1 u32 LE, Data2 u16 LE, Data3 u16 LE, Data4 [u8; 8]; packed into a
        // u128 the same way as `windows::core::GUID::to_u128`.
        let mut data4 = [0u8; 8];
        data4.copy_from_slice(&bytes[32..40]);
        let sub_format = (u128::from(u32_at(24)) << 96)
            | (u128::from(u16_at(28)) << 80)
            | (u128::from(u16_at(30)) << 64)
            | u128::from(u64::from_be_bytes(data4));
        Some(RawExtensible {
            valid_bits_per_sample: u16_at(18),
            channel_mask: u32_at(20),
            sub_format,
        })
    } else {
        None
    };
    Ok(RawWaveFormat {
        format_tag,
        channels: u16_at(2),
        samples_per_sec: u32_at(4),
        bits_per_sample: u16_at(14),
        extensible,
    })
}

/// Check a mix format: accept only 48 kHz, 2 channels, 32-bit float or 16/24/32-bit int.
///
/// A refusal names every failing property and how to fix each one in Windows settings.
pub fn check_mix_format(format: &MixFormat) -> FormatCheck {
    let mut reasons = Vec::new();
    let mut fixes = Vec::new();
    if format.sample_rate != REQUIRED_SAMPLE_RATE {
        reasons.push(format!(
            "sample rate is {} Hz, needs {REQUIRED_SAMPLE_RATE} Hz",
            format.sample_rate
        ));
        fixes.push(
            "set Default Format to 48000 Hz in Sound settings > device properties > Advanced",
        );
    }
    if format.channels != REQUIRED_CHANNELS {
        reasons.push(format!(
            "{} channels, needs {REQUIRED_CHANNELS}",
            format.channels
        ));
        fixes.push(
            "set the device to 2 channels (Stereo) and disable Spatial sound              (Sound settings > device properties)",
        );
    }
    let mut bad_encoding = |reason: String| {
        reasons.push(reason);
        fixes.push("pick a 48000 Hz, 16/24-bit Default Format in the device's Advanced tab");
    };
    match format.sample_type {
        SampleType::Float if format.bits_per_sample != 32 => bad_encoding(format!(
            "{}-bit float samples, needs 32-bit float or integer PCM",
            format.bits_per_sample
        )),
        SampleType::Float if format.valid_bits_per_sample != 32 => bad_encoding(format!(
            "32-bit float container with {} valid bits, needs 32",
            format.valid_bits_per_sample
        )),
        SampleType::Int if !matches!(format.bits_per_sample, 16 | 24 | 32) => {
            bad_encoding(format!(
                "{}-bit integer container, needs 16, 24 or 32",
                format.bits_per_sample
            ))
        }
        SampleType::Int if format.valid_bits_per_sample > format.bits_per_sample => {
            bad_encoding(format!(
                "{} valid bits in a {}-bit container",
                format.valid_bits_per_sample, format.bits_per_sample
            ))
        }
        SampleType::Unknown => bad_encoding("unknown sample encoding".to_owned()),
        SampleType::Float | SampleType::Int => {}
    }
    fixes.dedup();
    let accepted = reasons.is_empty();
    let message = if accepted {
        format!("accepted: {}", format.describe())
    } else {
        format!(
            "refused: {} ({}); fix: {} (gamemix never converts formats)",
            format.describe(),
            reasons.join("; "),
            fixes.join("; ")
        )
    };
    FormatCheck {
        accepted,
        sample_type: format.sample_type,
        reasons,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(tag: u16, rate: u32, ch: u16, bits: u16) -> RawWaveFormat {
        RawWaveFormat {
            format_tag: tag,
            channels: ch,
            samples_per_sec: rate,
            bits_per_sample: bits,
            extensible: None,
        }
    }

    fn ext(rate: u32, ch: u16, bits: u16, valid: u16, sub: u128) -> RawWaveFormat {
        RawWaveFormat {
            extensible: Some(RawExtensible {
                valid_bits_per_sample: valid,
                channel_mask: 0x3,
                sub_format: sub,
            }),
            ..raw(WAVE_FORMAT_EXTENSIBLE, rate, ch, bits)
        }
    }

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

    #[test]
    fn decodes_plain_and_extensible_formats() {
        let f = MixFormat::from_raw(raw(WAVE_FORMAT_IEEE_FLOAT, 48_000, 2, 32));
        assert_eq!(f.sample_type, SampleType::Float);
        assert_eq!(f.channel_mask, None);

        let f = MixFormat::from_raw(raw(WAVE_FORMAT_PCM, 48_000, 2, 16));
        assert_eq!(f.sample_type, SampleType::Int);
        assert_eq!(f.valid_bits_per_sample, 16);

        let f = MixFormat::from_raw(ext(48_000, 2, 32, 32, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT));
        assert_eq!(f.sample_type, SampleType::Float);
        assert_eq!(f.channel_mask, Some(0x3));

        let f = MixFormat::from_raw(ext(48_000, 2, 32, 24, KSDATAFORMAT_SUBTYPE_PCM));
        assert_eq!(f.sample_type, SampleType::Int);
        assert_eq!(f.valid_bits_per_sample, 24);
        assert_eq!(
            f.describe(),
            "48000 Hz, 2 ch, 24-bit int in 32-bit container"
        );

        let f = MixFormat::from_raw(ext(48_000, 2, 32, 0, KSDATAFORMAT_SUBTYPE_PCM));
        assert_eq!(
            f.valid_bits_per_sample, 32,
            "zero valid bits means container size"
        );

        let f = MixFormat::from_raw(ext(48_000, 2, 32, 32, 0xdead_beef));
        assert_eq!(f.sample_type, SampleType::Unknown);

        // Extensible tag with a truncated tail is not trusted.
        let f = MixFormat::from_raw(raw(WAVE_FORMAT_EXTENSIBLE, 48_000, 2, 32));
        assert_eq!(f.sample_type, SampleType::Unknown);
    }

    #[test]
    fn accepts_48k_stereo_float_and_int() {
        for f in [
            raw(WAVE_FORMAT_IEEE_FLOAT, 48_000, 2, 32),
            raw(WAVE_FORMAT_PCM, 48_000, 2, 16),
            raw(WAVE_FORMAT_PCM, 48_000, 2, 24),
            ext(48_000, 2, 32, 32, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
            ext(48_000, 2, 32, 24, KSDATAFORMAT_SUBTYPE_PCM),
        ] {
            let mix = MixFormat::from_raw(f);
            let check = check_mix_format(&mix);
            assert!(check.accepted, "{f:?}: {}", check.message);
            assert!(check.reasons.is_empty());
            assert_eq!(check.sample_type, mix.sample_type);
            assert!(check.message.starts_with("accepted: 48000 Hz, 2 ch"));
        }
    }

    #[test]
    fn refuses_other_formats_with_every_reason() {
        let check = check_mix_format(&MixFormat::from_raw(raw(WAVE_FORMAT_PCM, 44_100, 6, 16)));
        assert!(!check.accepted);
        assert_eq!(check.reasons.len(), 2, "{:?}", check.reasons);
        assert!(check.message.contains("44100 Hz"));
        assert!(check.message.contains("6 channels"));
        assert!(check.message.contains("never converts"));
        assert!(check.message.contains("48000 Hz in Sound settings"));
        assert!(check.message.contains("disable Spatial sound"));

        for f in [
            raw(WAVE_FORMAT_IEEE_FLOAT, 48_000, 2, 64),
            raw(WAVE_FORMAT_PCM, 48_000, 2, 8),
            raw(0x0055, 48_000, 2, 16),
            raw(WAVE_FORMAT_PCM, 96_000, 2, 24),
            raw(WAVE_FORMAT_IEEE_FLOAT, 48_000, 1, 32),
        ] {
            let check = check_mix_format(&MixFormat::from_raw(f));
            assert!(!check.accepted, "{f:?} should be refused");
            assert_eq!(check.reasons.len(), 1, "{f:?}: {:?}", check.reasons);
        }
    }

    #[test]
    fn refusal_names_only_the_failing_property() {
        // 7.1 / Spatial Sound at the right rate: the fix is about channels, not the rate.
        let check = check_mix_format(&MixFormat::from_raw(raw(
            WAVE_FORMAT_IEEE_FLOAT,
            48_000,
            8,
            32,
        )));
        assert!(!check.accepted);
        assert!(check.message.contains("8 channels"), "{}", check.message);
        assert!(
            check.message.contains("disable Spatial sound"),
            "{}",
            check.message
        );
        assert!(
            !check.message.contains("Default Format to 48000 Hz"),
            "{}",
            check.message
        );

        let check = check_mix_format(&MixFormat::from_raw(raw(WAVE_FORMAT_PCM, 44_100, 2, 16)));
        assert!(
            check.message.contains("Default Format to 48000 Hz"),
            "{}",
            check.message
        );
        assert!(!check.message.contains("Spatial"), "{}", check.message);
    }

    #[test]
    fn refuses_inconsistent_valid_bits() {
        let int_overflow = MixFormat::from_raw(ext(48_000, 2, 16, 24, KSDATAFORMAT_SUBTYPE_PCM));
        let check = check_mix_format(&int_overflow);
        assert!(!check.accepted, "valid bits > container must be refused");
        assert!(check.reasons[0].contains("24 valid bits in a 16-bit container"));

        let float_partial =
            MixFormat::from_raw(ext(48_000, 2, 32, 24, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT));
        let check = check_mix_format(&float_partial);
        assert!(!check.accepted, "float with 24 valid bits must be refused");
        assert!(check.reasons[0].contains("24 valid bits"));
    }

    /// Little-endian `WAVEFORMATEX` bytes with `extra` appended after `cbSize`.
    fn wfx_bytes(tag: u16, ch: u16, rate: u32, bits: u16, cb_size: u16, extra: &[u8]) -> Vec<u8> {
        let block_align = ch * bits / 8;
        let mut b = Vec::new();
        b.extend_from_slice(&tag.to_le_bytes());
        b.extend_from_slice(&ch.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * u32::from(block_align)).to_le_bytes());
        b.extend_from_slice(&block_align.to_le_bytes());
        b.extend_from_slice(&bits.to_le_bytes());
        b.extend_from_slice(&cb_size.to_le_bytes());
        b.extend_from_slice(extra);
        b
    }

    /// The 22-byte `WAVEFORMATEXTENSIBLE` tail.
    fn ext_tail(valid: u16, mask: u32, sub: u128) -> Vec<u8> {
        let mut t = Vec::new();
        t.extend_from_slice(&valid.to_le_bytes());
        t.extend_from_slice(&mask.to_le_bytes());
        t.extend_from_slice(&((sub >> 96) as u32).to_le_bytes());
        t.extend_from_slice(&((sub >> 80) as u16).to_le_bytes());
        t.extend_from_slice(&((sub >> 64) as u16).to_le_bytes());
        t.extend_from_slice(&(sub as u64).to_be_bytes());
        t
    }

    #[test]
    fn parses_pcm_16_bit() {
        // cbSize is ignored for WAVE_FORMAT_PCM, even when it is garbage.
        let bytes = wfx_bytes(WAVE_FORMAT_PCM, 2, 48_000, 16, 0xFFFF, &[]);
        assert_eq!(wave_format_len(&bytes), Some(18));
        let raw = parse_wave_format(&bytes).unwrap();
        assert_eq!(
            raw,
            RawWaveFormat {
                format_tag: WAVE_FORMAT_PCM,
                channels: 2,
                samples_per_sec: 48_000,
                bits_per_sample: 16,
                extensible: None,
            }
        );
        assert!(check_mix_format(&MixFormat::from_raw(raw)).accepted);
    }

    #[test]
    fn parses_extensible_float() {
        let bytes = wfx_bytes(
            WAVE_FORMAT_EXTENSIBLE,
            2,
            48_000,
            32,
            22,
            &ext_tail(32, 0x3, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT),
        );
        assert_eq!(bytes.len(), 40);
        assert_eq!(wave_format_len(&bytes), Some(40));
        let raw = parse_wave_format(&bytes).unwrap();
        assert_eq!(
            raw.extensible,
            Some(RawExtensible {
                valid_bits_per_sample: 32,
                channel_mask: 0x3,
                sub_format: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            })
        );
        let mix = MixFormat::from_raw(raw);
        assert_eq!(mix.sample_type, SampleType::Float);
        assert!(check_mix_format(&mix).accepted);
    }

    #[test]
    fn rejects_short_extensible_and_truncated_buffers() {
        let short = wfx_bytes(WAVE_FORMAT_EXTENSIBLE, 2, 48_000, 32, 10, &[0; 10]);
        assert_eq!(
            parse_wave_format(&short),
            Err(WaveFormatError::ExtensibleTooShort { cb_size: 10 })
        );

        let full = wfx_bytes(
            WAVE_FORMAT_EXTENSIBLE,
            2,
            48_000,
            32,
            22,
            &ext_tail(32, 0x3, KSDATAFORMAT_SUBTYPE_PCM),
        );
        assert_eq!(
            parse_wave_format(&full[..39]),
            Err(WaveFormatError::Truncated {
                needed: 40,
                available: 39
            })
        );
        assert_eq!(
            parse_wave_format(&full[..10]),
            Err(WaveFormatError::Truncated {
                needed: 18,
                available: 10
            })
        );
        assert_eq!(wave_format_len(&full[..17]), None);
        assert!(parse_wave_format(&[]).is_err());
    }

    #[test]
    fn parses_valid_bits_verbatim() {
        let zero = wfx_bytes(
            WAVE_FORMAT_EXTENSIBLE,
            2,
            48_000,
            32,
            22,
            &ext_tail(0, 0x3, KSDATAFORMAT_SUBTYPE_PCM),
        );
        let raw = parse_wave_format(&zero).unwrap();
        assert_eq!(raw.extensible.unwrap().valid_bits_per_sample, 0);
        let mix = MixFormat::from_raw(raw);
        assert_eq!(mix.valid_bits_per_sample, 32, "zero means container size");
        assert!(check_mix_format(&mix).accepted);

        let over = wfx_bytes(
            WAVE_FORMAT_EXTENSIBLE,
            2,
            48_000,
            16,
            22,
            &ext_tail(24, 0x3, KSDATAFORMAT_SUBTYPE_PCM),
        );
        let raw = parse_wave_format(&over).unwrap();
        assert_eq!(raw.extensible.unwrap().valid_bits_per_sample, 24);
        assert!(!check_mix_format(&MixFormat::from_raw(raw)).accepted);
    }
}
