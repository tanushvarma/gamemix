//! dsp-eval end-to-end: synthetic WAVs written here, processed by the library and the CLI.

use std::path::{Path, PathBuf};
use std::process::Command;

use dsp_eval::{process_file, read_stereo_wav, write_stereo_wav, ChainSpec, EvalError};

/// Per-test scratch directory under the system temp dir, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dsp-eval-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, file: &str) -> PathBuf {
        self.0.join(file)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn synth(n: usize) -> (Vec<f32>, Vec<f32>) {
    let tau = std::f32::consts::TAU;
    let l = (0..n)
        .map(|i| 0.5 * (tau * 440.0 * i as f32 / 48_000.0).sin())
        .collect();
    let r = (0..n)
        .map(|i| {
            0.3 * (tau * 1_234.0 * i as f32 / 48_000.0).sin() + 0.1 * ((i % 97) as f32 / 97.0 - 0.5)
        })
        .collect();
    (l, r)
}

fn write_int16(path: &Path, sample_rate: u32, channels: u16, frames: usize) {
    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..frames * channels as usize {
        w.write_sample(((i * 37) % 2_000) as i16 - 1_000).unwrap();
    }
    w.finalize().unwrap();
}

fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / x.len() as f64).sqrt()
}

#[test]
fn identity_roundtrip_is_bit_exact() {
    let dir = Scratch::new("identity");
    let (l, r) = synth(48_000 + 123);
    write_stereo_wav(&dir.path("in.wav"), &l, &r).unwrap();

    let spec: ChainSpec = "identity".parse().unwrap();
    let report = process_file(&dir.path("in.wav"), &dir.path("out.wav"), &spec).unwrap();
    assert_eq!(report.frames, l.len());
    assert_eq!(report.latency_samples, 0);

    let (ol, or) = read_stereo_wav(&dir.path("out.wav")).unwrap();
    assert!(ol.iter().zip(&l).all(|(a, b)| a.to_bits() == b.to_bits()));
    assert!(or.iter().zip(&r).all(|(a, b)| a.to_bits() == b.to_bits()));
    assert_eq!((ol.len(), or.len()), (l.len(), r.len()));
}

#[test]
fn gain_minus_6_applies_6_db_to_int16_input() {
    let dir = Scratch::new("gain");
    write_int16(&dir.path("in.wav"), 48_000, 2, 24_000);
    let spec: ChainSpec = "gain:-6".parse().unwrap();
    process_file(&dir.path("in.wav"), &dir.path("out.wav"), &spec).unwrap();

    let (il, ir) = read_stereo_wav(&dir.path("in.wav")).unwrap();
    let (ol, or) = read_stereo_wav(&dir.path("out.wav")).unwrap();
    for (o, i) in [(&ol, &il), (&or, &ir)] {
        let db = 20.0 * (rms(o) / rms(i)).log10();
        assert!((db + 6.0).abs() <= 0.01, "measured {db} dB");
    }
}

#[test]
fn rejects_non_48k_stereo() {
    let dir = Scratch::new("reject");
    let spec: ChainSpec = "identity".parse().unwrap();
    for (name, rate, ch) in [
        ("44k.wav", 44_100, 2),
        ("mono.wav", 48_000, 1),
        ("6ch.wav", 48_000, 6),
    ] {
        write_int16(&dir.path(name), rate, ch, 1_000);
        let err = process_file(&dir.path(name), &dir.path("out.wav"), &spec).unwrap_err();
        assert!(
            matches!(err, EvalError::UnsupportedFormat { sample_rate, channels } if sample_rate == rate && channels == ch),
            "{err}"
        );
        assert!(err.to_string().contains("requires 48000 Hz stereo"));
        assert!(!dir.path("out.wav").exists(), "no output on rejected input");
    }
}

#[test]
fn cli_processes_and_reports_latency() {
    let dir = Scratch::new("cli");
    let (l, r) = synth(4_800);
    write_stereo_wav(&dir.path("in.wav"), &l, &r).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_dsp-eval"))
        .args(["process", "--in"])
        .arg(dir.path("in.wav"))
        .arg("--out")
        .arg(dir.path("out.wav"))
        .args(["--chain", "gain:-6"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("latency_samples=0"), "{stdout}");
    assert!(stdout.contains("frames=4800"), "{stdout}");

    write_int16(&dir.path("bad.wav"), 44_100, 2, 100);
    let out = Command::new(env!("CARGO_BIN_EXE_dsp-eval"))
        .args(["process", "--in"])
        .arg(dir.path("bad.wav"))
        .arg("--out")
        .arg(dir.path("bad-out.wav"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("44100 Hz / 2 ch") && stderr.contains("48000 Hz stereo"),
        "{stderr}"
    );

    let out = Command::new(env!("CARGO_BIN_EXE_dsp-eval"))
        .args([
            "process", "--in", "x.wav", "--out", "y.wav", "--chain", "reverb",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown stage"));
}
