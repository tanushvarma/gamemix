//! `dsp-eval score` end to end: manifest -> report JSON, and the held-out guard (plan R8).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;
use dsp_eval::write_stereo_wav;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("dsp-eval-score-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_stem(path: &Path, s: &dsp_eval::attribution::Stereo) {
    let l: Vec<f32> = s.left.iter().map(|&v| v as f32).collect();
    let r: Vec<f32> = s.right.iter().map(|&v| v as f32).collect();
    write_stereo_wav(path, &l, &r).unwrap();
}

/// One self gunshot and one isolated enemy, 1 s, `gain:-6` vs the unprocessed input.
fn setup(dir: &Path, split: &str) -> PathBuf {
    let len = SR as usize;
    let me = [ev(0.1, 0.2, "gunshot", 0.0, 0.0)];
    let en = [ev(0.5, 0.6, "footstep", 90.0, 15.0)];
    write_stem(
        &dir.join("self.wav"),
        &burst_stem(len, &me, 0.5, 1, 0.0, 0.0),
    );
    write_stem(
        &dir.join("enemy.wav"),
        &burst_stem(len, &en, 0.1, 2, 400.0, 4.0),
    );
    let manifest = dir.join("m.toml");
    std::fs::write(
        &manifest,
        format!(
            r#"split = "{split}"

[chain]
processed = "gain:-6"

[[stems]]
name = "self"
role = "self"
wav = "self.wav"
events = [{{ start_s = 0.1, end_s = 0.2, class = "gunshot" }}]

[[stems]]
name = "enemy"
role = "enemy"
wav = "enemy.wav"
events = [{{ start_s = 0.5, end_s = 0.6, class = "footstep", azimuth_deg = 90, distance_m = 15 }}]

[score]
baseline = "input"
loudness_normalize = false
require_full_coverage = false
"#
        ),
    )
    .unwrap();
    manifest
}

fn dsp_eval(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_dsp-eval"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn score_writes_report_with_known_answers() {
    let dir = TempDir::new("dev");
    let manifest = setup(&dir.0, "dev");
    let out = dir.0.join("report.json");
    let o = dsp_eval(&[
        "score",
        "--manifest",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&o.stdout);
    // 6 dB of enemy loss breaks the 1 dB isolated-loss threshold: scored, failed -> exit 2.
    assert_eq!(
        o.status.code(),
        Some(2),
        "{stdout}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(stdout.contains("pass=false"), "{stdout}");

    let r: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(r["schema_version"], 1);
    let atten = r["self_events"][0]["atten_db"].as_f64().unwrap();
    assert!((atten - 6.0).abs() <= 0.05, "{atten}");
    let e = &r["enemy_events"][0];
    assert_eq!(e["regime"], "isolated");
    assert_eq!(e["stratum"]["azimuth_deg"], 90.0);
    assert!((e["loss_db"].as_f64().unwrap() - 6.0).abs() <= 0.05);
    let failing: Vec<_> = r["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] == "fail")
        .map(|c| c["metric"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        failing.contains(&"enemy_isolated_loss_db".to_owned()),
        "{failing:?}"
    );
    // Dev runs without an ack are not logged.
    assert!(!dir.0.join("evaluation-log.jsonl").exists());
}

#[test]
fn held_out_guard_refuses_without_ack_and_logs_with_it() {
    let dir = TempDir::new("held-out");
    let manifest = setup(&dir.0, "held_out");
    let out = dir.0.join("report.json");
    let log = dir.0.join("evaluation-log.jsonl");
    let m = manifest.to_str().unwrap();
    let o = out.to_str().unwrap();

    let refused = dsp_eval(&["score", "--manifest", m, "--out", o]);
    assert_eq!(refused.status.code(), Some(1));
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(
        err.contains("held_out") && err.contains("--held-out-ack"),
        "{err}"
    );
    assert!(!out.exists(), "no report without the ack");
    assert!(!log.exists(), "refused runs are not evaluations");

    let empty = dsp_eval(&["score", "--manifest", m, "--out", o, "--held-out-ack", " "]);
    assert_eq!(empty.status.code(), Some(1));
    assert!(!out.exists());

    for reason in ["release gate v0.1", "re-run after fix"] {
        let ok = dsp_eval(&[
            "score",
            "--manifest",
            m,
            "--out",
            o,
            "--held-out-ack",
            reason,
        ]);
        assert_eq!(
            ok.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }
    assert!(out.exists());
    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "appended, not overwritten");
    assert_eq!(lines[0]["reason"], "release gate v0.1");
    assert_eq!(lines[1]["reason"], "re-run after fix");
    for l in &lines {
        assert_eq!(l["split"], "held_out");
        assert_eq!(l["outcome"], "fail");
        assert!(l["chain"].as_str().unwrap().contains("gain:-6"));
        let ts = l["timestamp"].as_str().unwrap();
        assert!(ts.len() == 20 && ts.ends_with('Z'), "{ts}");
        let sha = l["git_sha"].as_str().unwrap();
        assert!(sha == "unknown" || sha.len() >= 40, "{sha}");
    }

    // An explicit --eval-log path is honoured.
    let custom = dir.0.join("custom.jsonl");
    dsp_eval(&[
        "score",
        "--manifest",
        m,
        "--out",
        o,
        "--held-out-ack",
        "x",
        "--eval-log",
        custom.to_str().unwrap(),
    ]);
    assert_eq!(std::fs::read_to_string(&custom).unwrap().lines().count(), 1);
}
