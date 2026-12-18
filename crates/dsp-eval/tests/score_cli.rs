//! `dsp-eval score` end to end: manifest -> report JSON, and the held-out guard (plan R8).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;
use dsp_eval::write_stereo_wav;
use tempfile::TempDir;

fn tmp() -> TempDir {
    tempfile::Builder::new()
        .prefix("dsp-eval-score-")
        .tempdir()
        .unwrap()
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
    let dir = tmp();
    let manifest = setup(dir.path(), "dev");
    let out = dir.path().join("report.json");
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
    assert!(!dir.path().join("evaluation-log.jsonl").exists());
}

#[test]
fn held_out_guard_refuses_without_ack_and_logs_with_it() {
    let dir = tmp();
    let manifest = setup(dir.path(), "held_out");
    let out = dir.path().join("report.json");
    let log = dir.path().join("evaluation-log.jsonl");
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
        // Run from an unrelated CWD: the logged SHA is the build's, not the CWD's.
        let ok = Command::new(env!("CARGO_BIN_EXE_dsp-eval"))
            .current_dir(std::env::temp_dir())
            .args([
                "score",
                "--manifest",
                m,
                "--out",
                o,
                "--held-out-ack",
                reason,
            ])
            .output()
            .unwrap();
        assert_eq!(
            ok.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }
    assert!(out.exists());
    let lines = read_log(&log);
    assert_eq!(lines.len(), 4, "intent + result per run, appended");
    let phases: Vec<_> = lines.iter().map(|l| l["phase"].as_str().unwrap()).collect();
    assert_eq!(phases, ["intent", "result", "intent", "result"]);
    assert_eq!(lines[0]["reason"], "release gate v0.1");
    assert_eq!(lines[2]["reason"], "re-run after fix");
    assert_eq!(lines[0]["run_id"], lines[1]["run_id"]);
    assert_ne!(lines[0]["run_id"], lines[2]["run_id"]);
    assert!(lines[0].get("outcome").is_none());
    let manifest_sha = dsp_eval::manifest::sha256_hex(&std::fs::read(&manifest).unwrap());
    let self_sha =
        dsp_eval::manifest::sha256_hex(&std::fs::read(dir.path().join("self.wav")).unwrap());
    for l in &lines {
        assert_eq!(l["split"], "held_out");
        assert!(l["chain"].as_str().unwrap().contains("gain:-6"));
        let ts = l["timestamp"].as_str().unwrap();
        assert!(ts.len() == 20 && ts.ends_with('Z'), "{ts}");
        assert_eq!(l["git_sha"], dsp_eval::manifest::BUILD_GIT_SHA);
        assert_eq!(l["manifest_sha256"], manifest_sha.as_str());
        assert_eq!(l["thresholds_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(l["score_config_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(l["stems"][0]["name"], "self");
        assert_eq!(l["stems"].as_array().unwrap().len(), 2);
        // Intent lines precede any stem read; result lines carry the scored bytes' hash.
        let want = if l["phase"] == "intent" {
            dsp_eval::manifest::PENDING_HASH
        } else {
            self_sha.as_str()
        };
        assert_eq!(l["stems"][0]["sha256"], want, "{l}");
    }
    assert_eq!(lines[1]["outcome"], "fail");
    assert_eq!(lines[3]["outcome"], "fail");

    // --eval-log adds a second copy; the canonical log is still appended.
    let custom = dir.path().join("custom.jsonl");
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
    assert_eq!(read_log(&custom).len(), 2);
    assert_eq!(read_log(&log).len(), 6);
    // Pointing --eval-log at the canonical log does not double-log.
    dsp_eval(&[
        "score",
        "--manifest",
        m,
        "--out",
        o,
        "--held-out-ack",
        "y",
        "--eval-log",
        log.to_str().unwrap(),
    ]);
    assert_eq!(read_log(&log).len(), 8);
}

fn read_log(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn intent_is_logged_before_scoring_and_report() {
    let dir = tmp();
    let manifest = setup(dir.path(), "held_out");
    let m = manifest.to_str().unwrap();
    let out = dir.path().join("report.json");
    let o = out.to_str().unwrap();
    let log = dir.path().join("evaluation-log.jsonl");

    // Unwritable canonical log: refused before scoring, no report.
    std::fs::create_dir(&log).unwrap();
    let r = dsp_eval(&["score", "--manifest", m, "--out", o, "--held-out-ack", "a"]);
    assert_eq!(r.status.code(), Some(1));
    assert!(!out.exists(), "report written without an intent line");
    std::fs::remove_dir(&log).unwrap();

    // Scoring error after the intent line: both lines present, result records the error.
    std::fs::write(dir.path().join("enemy.wav"), b"not a wav").unwrap();
    let r = dsp_eval(&["score", "--manifest", m, "--out", o, "--held-out-ack", "b"]);
    assert_eq!(r.status.code(), Some(1));
    assert!(!out.exists());
    let lines = read_log(&log);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["phase"], "intent");
    assert_eq!(lines[1]["phase"], "result");
    assert!(lines[1]["outcome"].as_str().unwrap().starts_with("error:"));
}

#[test]
fn dev_manifest_under_held_out_marker_is_refused() {
    let dir = tmp();
    let data = dir.path().join("frozen");
    std::fs::create_dir_all(&data).unwrap();
    let manifest = setup(&data, "dev");
    std::fs::write(data.join("HELD_OUT"), b"").unwrap();
    let out = data.join("report.json");
    let r = dsp_eval(&[
        "score",
        "--manifest",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ]);
    assert_eq!(r.status.code(), Some(1));
    let err = String::from_utf8_lossy(&r.stderr);
    assert!(err.contains("HELD_OUT"), "{err}");
    assert!(!out.exists());
    // Declared honestly, the same data scores with an ack.
    let manifest = setup(&data, "held_out");
    let r = dsp_eval(&[
        "score",
        "--manifest",
        manifest.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--held-out-ack",
        "ok",
    ]);
    assert_eq!(
        r.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
}

#[test]
fn report_may_not_alias_an_input_or_a_log() {
    let dir = tmp();
    let manifest = setup(dir.path(), "held_out");
    let m = manifest.to_str().unwrap();
    let before = std::fs::read(&manifest).unwrap();
    let log = dir.path().join("evaluation-log.jsonl");
    let extra = dir.path().join("extra.jsonl");
    // `sub/..` spellings must resolve to the same file even before it exists.
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let via_sub = |name: &str| dir.path().join("sub").join("..").join(name);
    for out in [
        manifest.clone(),
        via_sub("self.wav"),
        via_sub("evaluation-log.jsonl"),
        extra.clone(),
    ] {
        let r = dsp_eval(&[
            "score",
            "--manifest",
            m,
            "--out",
            out.to_str().unwrap(),
            "--held-out-ack",
            "a",
            "--eval-log",
            extra.to_str().unwrap(),
        ]);
        let err = String::from_utf8_lossy(&r.stderr);
        assert_eq!(r.status.code(), Some(1), "{out:?}: {err}");
        assert!(err.contains("aliases"), "{err}");
    }
    // The extra log may not alias an input either.
    let r = dsp_eval(&[
        "score",
        "--manifest",
        m,
        "--out",
        dir.path().join("report.json").to_str().unwrap(),
        "--held-out-ack",
        "a",
        "--eval-log",
        via_sub("enemy.wav").to_str().unwrap(),
    ]);
    assert_eq!(r.status.code(), Some(1));
    // Nothing was written by any refused run.
    assert_eq!(std::fs::read(&manifest).unwrap(), before);
    assert!(!log.exists() && !extra.exists());
    assert!(!dir.path().join("report.json").exists());
}

#[test]
fn eval_log_dedupes_by_resolved_location_before_it_exists() {
    let dir = tmp();
    let manifest = setup(dir.path(), "held_out");
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let alias = dir
        .path()
        .join("sub")
        .join("..")
        .join("evaluation-log.jsonl");
    let log = dir.path().join("evaluation-log.jsonl");
    assert!(!log.exists());
    dsp_eval(&[
        "score",
        "--manifest",
        manifest.to_str().unwrap(),
        "--out",
        dir.path().join("report.json").to_str().unwrap(),
        "--held-out-ack",
        "a",
        "--eval-log",
        alias.to_str().unwrap(),
    ]);
    assert_eq!(
        read_log(&log).len(),
        2,
        "one intent + one result, not doubled"
    );
}

#[test]
fn partial_log_line_does_not_merge_with_next_entry() {
    let dir = tmp();
    let manifest = setup(dir.path(), "held_out");
    let log = dir.path().join("evaluation-log.jsonl");
    std::fs::write(&log, b"{\"phase\":\"intent\",\"cut").unwrap();
    let r = dsp_eval(&[
        "score",
        "--manifest",
        manifest.to_str().unwrap(),
        "--out",
        dir.path().join("report.json").to_str().unwrap(),
        "--held-out-ack",
        "a",
    ]);
    assert_eq!(
        r.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert_eq!(lines[0], "{\"phase\":\"intent\",\"cut");
    for l in &lines[1..] {
        serde_json::from_str::<serde_json::Value>(l).unwrap();
    }
    assert!(text.ends_with('\n'));
}
