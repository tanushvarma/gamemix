//! Offline evaluation of gamemix DSP chains: WAV in, WAV out.
//!
//! Only 48 kHz stereo input is accepted (same contract as the realtime path). Output is
//! always 32-bit float so the chain output is written without requantization. The output is
//! not latency-trimmed; [`ProcessReport::latency_samples`] says how far it lags the input.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod attribution;
pub mod manifest;
pub mod score;
pub mod spatial;
pub mod stoi;

use std::path::Path;

use dsp_core::{lookahead_budget_samples, AudioStage, Chain, Gain, Identity};

/// Required input sample rate.
pub const SAMPLE_RATE: u32 = 48_000;
/// Required input channel count.
pub const CHANNELS: u16 = 2;
/// Block size used for offline processing.
pub const BLOCK: usize = 512;
/// Accepted range for `gain:<dB>` stages (the range `dsp_core::Gain` clamps to; the CLI
/// rejects rather than silently clamps).
pub const GAIN_DB_RANGE: std::ops::RangeInclusive<f32> =
    dsp_core::GAIN_DB_MIN..=dsp_core::GAIN_DB_MAX;

/// Errors from `dsp-eval`.
#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    /// The chain spec could not be parsed.
    #[error("invalid chain spec {spec:?}: {reason}")]
    ChainSpec {
        /// The offending spec text.
        spec: String,
        /// Why it was rejected.
        reason: String,
    },
    /// Input is not 48 kHz stereo.
    #[error(
        "unsupported input format {sample_rate} Hz / {channels} ch; dsp-eval requires 48000 Hz stereo (resample/remix first)"
    )]
    UnsupportedFormat {
        /// Input sample rate.
        sample_rate: u32,
        /// Input channel count.
        channels: u16,
    },
    /// Planar channels have different lengths.
    #[error("channel length mismatch: left {left} samples, right {right} samples")]
    ChannelLengthMismatch {
        /// Left channel length.
        left: usize,
        /// Right channel length.
        right: usize,
    },
    /// The input ends in the middle of a stereo frame.
    #[error("input has {0} samples, not a whole number of stereo frames")]
    TruncatedFrame(usize),
    /// Sample encoding hound can read but we do not support.
    #[error("unsupported sample encoding: {0}")]
    UnsupportedEncoding(String),
    /// WAV read/write failure.
    #[error("wav: {0}")]
    Wav(#[from] hound::Error),
}

/// One stage in a chain spec.
#[derive(Debug, Clone, PartialEq)]
pub enum StageSpec {
    /// Pass-through.
    Identity,
    /// Static gain in dB, identical on L and R.
    Gain(f32),
}

/// Parsed `--chain` argument: comma-separated stages, e.g. `identity` or `gain:-6,identity`.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainSpec(pub Vec<StageSpec>);

impl std::str::FromStr for ChainSpec {
    type Err = EvalError;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        let err = |reason: &str| EvalError::ChainSpec {
            spec: spec.to_owned(),
            reason: reason.to_owned(),
        };
        let mut stages = Vec::new();
        for part in spec.split(',').map(str::trim) {
            let (name, arg) = match part.split_once(':') {
                Some((n, a)) => (n.trim(), Some(a.trim())),
                None => (part, None),
            };
            let stage = match (name, arg) {
                ("identity", None) => StageSpec::Identity,
                ("gain", Some(db)) => {
                    let db: f32 = db.parse().map_err(|_| err("gain needs a dB number"))?;
                    if !GAIN_DB_RANGE.contains(&db) {
                        return Err(err("gain must be within -120..=24 dB"));
                    }
                    StageSpec::Gain(db)
                }
                ("gain", None) => return Err(err("gain needs a value, e.g. gain:-6")),
                ("identity", Some(_)) => return Err(err("identity takes no argument")),
                ("", _) => return Err(err("empty stage")),
                _ => return Err(err("unknown stage (expected identity | gain:<dB>)")),
            };
            stages.push(stage);
        }
        Ok(ChainSpec(stages))
    }
}

impl ChainSpec {
    /// Build an unprepared [`Chain`].
    pub fn build(&self) -> Chain {
        let stages = self
            .0
            .iter()
            .map(|s| -> Box<dyn AudioStage> {
                match *s {
                    StageSpec::Identity => Box::new(Identity),
                    StageSpec::Gain(db) => Box::new(Gain::new(db)),
                }
            })
            .collect();
        Chain::new(stages)
    }
}

/// Summary of one offline run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessReport {
    /// Stereo frames processed.
    pub frames: usize,
    /// Chain latency: output lags input by this many samples.
    pub latency_samples: usize,
}

impl ProcessReport {
    /// Warning text if the chain latency exceeds the DSP lookahead budget (ADR-0002).
    pub fn latency_warning(&self) -> Option<String> {
        latency_warning(self.latency_samples, SAMPLE_RATE)
    }
}

/// Warning text if `latency_samples` exceeds the 1 ms DSP lookahead budget (ADR-0002).
pub fn latency_warning(latency_samples: usize, sample_rate: u32) -> Option<String> {
    let budget = lookahead_budget_samples(sample_rate);
    (latency_samples > budget).then(|| {
        format!(
            "chain latency {latency_samples} samples exceeds the {budget}-sample (1 ms) DSP lookahead budget (ADR-0002)"
        )
    })
}

/// Read a 48 kHz stereo WAV as planar `f32` in `[-1, 1)`.
pub fn read_stereo_wav(path: &Path) -> Result<(Vec<f32>, Vec<f32>), EvalError> {
    decode_stereo_wav(hound::WavReader::open(path)?)
}

/// Decode an in-memory 48 kHz stereo WAV (the exact bytes a caller has already hashed).
pub fn decode_stereo_wav_bytes(bytes: &[u8]) -> Result<(Vec<f32>, Vec<f32>), EvalError> {
    decode_stereo_wav(hound::WavReader::new(std::io::Cursor::new(bytes))?)
}

fn decode_stereo_wav<R: std::io::Read>(
    mut reader: hound::WavReader<R>,
) -> Result<(Vec<f32>, Vec<f32>), EvalError> {
    let spec = reader.spec();
    if spec.sample_rate != SAMPLE_RATE || spec.channels != CHANNELS {
        return Err(EvalError::UnsupportedFormat {
            sample_rate: spec.sample_rate,
            channels: spec.channels,
        });
    }
    let interleaved: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => reader.samples::<f32>().collect::<Result<_, _>>()?,
        (hound::SampleFormat::Int, bits @ 8..=32) => {
            let scale = 1.0 / (1u64 << (bits - 1)) as f64;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| (v as f64 * scale) as f32))
                .collect::<Result<_, _>>()?
        }
        (fmt, bits) => {
            return Err(EvalError::UnsupportedEncoding(format!(
                "{fmt:?} {bits}-bit"
            )));
        }
    };
    if !interleaved.len().is_multiple_of(2) {
        return Err(EvalError::TruncatedFrame(interleaved.len()));
    }
    let frames = interleaved.len() / 2;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for &[l, r] in interleaved.as_chunks::<2>().0 {
        left.push(l);
        right.push(r);
    }
    Ok((left, right))
}

fn check_lengths(left: &[f32], right: &[f32]) -> Result<(), EvalError> {
    if left.len() == right.len() {
        Ok(())
    } else {
        Err(EvalError::ChannelLengthMismatch {
            left: left.len(),
            right: right.len(),
        })
    }
}

/// Write planar stereo as a 48 kHz 32-bit float WAV. Channels must have equal length.
pub fn write_stereo_wav(path: &Path, left: &[f32], right: &[f32]) -> Result<(), EvalError> {
    check_lengths(left, right)?;
    let spec = hound::WavSpec {
        channels: CHANNELS,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    for (&l, &r) in left.iter().zip(right) {
        writer.write_sample(l)?;
        writer.write_sample(r)?;
    }
    writer.finalize()?;
    Ok(())
}

/// Run `chain` over planar buffers in place, in blocks of [`BLOCK`].
pub fn process_buffers(
    chain: &mut Chain,
    left: &mut [f32],
    right: &mut [f32],
) -> Result<(), EvalError> {
    check_lengths(left, right)?;
    chain.prepare(SAMPLE_RATE, BLOCK);
    for (l, r) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)) {
        chain.process(l, r);
    }
    Ok(())
}

/// Read `input`, run the chain described by `spec`, write `output`.
pub fn process_file(
    input: &Path,
    output: &Path,
    spec: &ChainSpec,
) -> Result<ProcessReport, EvalError> {
    let (mut left, mut right) = read_stereo_wav(input)?;
    let mut chain = spec.build();
    process_buffers(&mut chain, &mut left, &mut right)?;
    write_stereo_wav(output, &left, &right)?;
    Ok(ProcessReport {
        frames: left.len(),
        latency_samples: chain.latency_samples(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chain_specs() {
        assert_eq!(
            "identity".parse::<ChainSpec>().unwrap(),
            ChainSpec(vec![StageSpec::Identity])
        );
        assert_eq!(
            "gain:-6, identity".parse::<ChainSpec>().unwrap(),
            ChainSpec(vec![StageSpec::Gain(-6.0), StageSpec::Identity])
        );
        for bad in [
            "",
            "gain",
            "gain:x",
            "gain:inf",
            "identity:1",
            "eq:3",
            "identity,",
            "gain:NaN",
            "gain:-121",
            "gain:24.5",
        ] {
            assert!(bad.parse::<ChainSpec>().is_err(), "{bad:?} should fail");
        }
        for ok in ["gain:-120", "gain:24", "gain:0"] {
            assert!(ok.parse::<ChainSpec>().is_ok(), "{ok:?} should parse");
        }
    }

    #[test]
    fn warns_when_latency_exceeds_lookahead_budget() {
        assert_eq!(latency_warning(0, SAMPLE_RATE), None);
        assert_eq!(latency_warning(48, SAMPLE_RATE), None);
        let w = latency_warning(49, SAMPLE_RATE).expect("49 > 48 samples");
        assert!(w.contains("49 samples") && w.contains("ADR-0002"), "{w}");
    }

    #[test]
    fn mismatched_channels_are_rejected() {
        let mut chain = ChainSpec(vec![StageSpec::Identity]).build();
        let (mut l, mut r) = (vec![0.0; 10], vec![0.0; 9]);
        assert!(matches!(
            process_buffers(&mut chain, &mut l, &mut r),
            Err(EvalError::ChannelLengthMismatch { left: 10, right: 9 })
        ));
        let path =
            std::env::temp_dir().join(format!("dsp-eval-mismatch-{}.wav", std::process::id()));
        assert!(matches!(
            write_stereo_wav(&path, &l, &r),
            Err(EvalError::ChannelLengthMismatch { .. })
        ));
        assert!(!path.exists());
    }
}
