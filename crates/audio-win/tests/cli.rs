//! End-to-end checks of the `audio-win` binary's exit-code and JSON contract.
//!
//! On macOS/Linux the selftest must report "unsupported platform". On Windows CI runners (no
//! audio devices) it must take the "no audio endpoints" path; on a machine with devices any
//! evaluated status is acceptable, as long as the exit code matches the JSON.

use std::path::PathBuf;
use std::process::Command;

use audio_win::report::{exit_code, SelftestReport, SummaryStatus};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_audio-win"))
}

fn json_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name)
}

#[test]
fn selftest_writes_json_matching_exit_code() {
    let path = json_path("selftest-report.json");
    let _ = std::fs::remove_file(&path);
    let out = bin()
        .args(["--selftest", "--json"])
        .arg(&path)
        .output()
        .expect("run audio-win");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let code = out.status.code().expect("exited normally");

    let report: SelftestReport =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("JSON written"))
            .expect("JSON parses as SelftestReport");
    assert_eq!(i32::from(report.summary.exit_code), code, "{stdout}");
    assert!(stdout.contains("Summary:"), "{stdout}");

    if cfg!(windows) {
        assert_ne!(report.summary.status, SummaryStatus::UnsupportedPlatform);
        if report.endpoints.iter().all(|e| !e.is_active()) {
            assert_eq!(report.summary.status, SummaryStatus::NoEndpoints);
            assert_eq!(code, i32::from(exit_code::NO_ENDPOINTS));
            assert!(stdout.contains("no audio endpoints"), "{stdout}");
        }
    } else {
        assert_eq!(report.summary.status, SummaryStatus::UnsupportedPlatform);
        assert_eq!(code, i32::from(exit_code::UNSUPPORTED_PLATFORM));
    }
}

#[test]
fn unwritable_json_path_is_an_error() {
    let path = json_path("missing-dir/sub/report.json");
    let out = bin()
        .args(["--selftest", "--json"])
        .arg(&path)
        .output()
        .expect("run audio-win");
    assert_eq!(out.status.code(), Some(i32::from(exit_code::ERROR)));
}

#[test]
fn usage_errors_use_the_usage_exit_code() {
    for args in [&[][..], &["--bogus"][..], &["--json", "x.json"][..]] {
        let out = bin().args(args).output().expect("run audio-win");
        assert_eq!(
            out.status.code(),
            Some(i32::from(exit_code::USAGE)),
            "args {args:?}"
        );
    }
    let help = bin().arg("--help").output().expect("run audio-win");
    assert_eq!(help.status.code(), Some(0));
}
