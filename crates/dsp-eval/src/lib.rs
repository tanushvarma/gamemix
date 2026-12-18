//! Offline evaluation of gamemix DSP chains: WAV in, WAV out.
//!
//! Only 48 kHz stereo input is accepted (same contract as the realtime path). Output is
//! always 32-bit float so the chain output is written without requantization. The output is
//! not latency-trimmed; [`ProcessReport::latency_samples`] says how far it lags the input.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::Path;

use dsp_core::{AudioStage, Chain, Gain, Identity};

/// Required input sample rate.
pub const SAMPLE_RATE: u32 = 48_000;
/// Required input channel count.
pub const CHANNELS: u16 = 2;
/// Block size used for offline processing.
pub const BLOCK: usize = 512;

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
                    if !db.is_finite() {
                        return Err(err("gain must be finite"));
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

/// Read a 48 kHz stereo WAV as planar `f32` in `[-1, 1)`.
pub fn read_stereo_wav(path: &Path) -> Result<(Vec<f32>, Vec<f32>), EvalError> {
    let mut reader = hound::WavReader::open(path)?;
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
    let frames = interleaved.len() / 2;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for &[l, r] in interleaved.as_chunks::<2>().0 {
        left.push(l);
        right.push(r);
    }
    Ok((left, right))
}

/// Write planar stereo as a 48 kHz 32-bit float WAV.
pub fn write_stereo_wav(path: &Path, left: &[f32], right: &[f32]) -> Result<(), EvalError> {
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
pub fn process_buffers(chain: &mut Chain, left: &mut [f32], right: &mut [f32]) {
    chain.prepare(SAMPLE_RATE, BLOCK);
    for (l, r) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)) {
        chain.process(l, r);
    }
}

/// Read `input`, run the chain described by `spec`, write `output`.
pub fn process_file(
    input: &Path,
    output: &Path,
    spec: &ChainSpec,
) -> Result<ProcessReport, EvalError> {
    let (mut left, mut right) = read_stereo_wav(input)?;
    let mut chain = spec.build();
    process_buffers(&mut chain, &mut left, &mut right);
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
        ] {
            assert!(bad.parse::<ChainSpec>().is_err(), "{bad:?} should fail");
        }
    }
}
