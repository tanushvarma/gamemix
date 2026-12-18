//! Runs the platform probes for `--selftest` and evaluates them into a [`SelftestReport`].

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::report::{MmcssResult, OsInfo, SelftestInput, SelftestReport};

/// How long the probes may take before the selftest gives up and reports the timeout.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Gather facts on a worker thread (so a misbehaving driver cannot hang the CLI) and judge them.
pub fn run() -> SelftestReport {
    SelftestReport::evaluate(gather_with_timeout(PROBE_TIMEOUT))
}

fn gather_with_timeout(timeout: Duration) -> SelftestInput {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("selftest-probe".to_owned())
        .spawn(move || {
            // The receiver may have timed out and gone away; nothing to do then.
            let _ = tx.send(gather());
        });
    let failure = match spawned {
        Ok(_) => match rx.recv_timeout(timeout) {
            Ok(input) => return input,
            Err(_) => format!("probes did not finish within {} s", timeout.as_secs()),
        },
        Err(e) => format!("could not start probe thread: {e}"),
    };
    SelftestInput {
        os: OsInfo {
            platform: std::env::consts::OS.to_owned(),
            version: None,
            version_error: Some(failure.clone()),
        },
        enumeration_error: Some(failure.clone()),
        endpoints: Vec::new(),
        mmcss: MmcssResult::NotRun { reason: failure },
    }
}

#[cfg(windows)]
fn gather() -> SelftestInput {
    crate::wasapi::gather_selftest_input()
}

#[cfg(not(windows))]
fn gather() -> SelftestInput {
    SelftestInput {
        os: OsInfo {
            platform: std::env::consts::OS.to_owned(),
            version: None,
            version_error: Some("not Windows".to_owned()),
        },
        enumeration_error: None,
        endpoints: Vec::new(),
        mmcss: MmcssResult::NotRun {
            reason: "MMCSS is Windows-only".to_owned(),
        },
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use crate::report::SummaryStatus;

    #[test]
    fn non_windows_selftest_is_unsupported() {
        let r = run();
        assert_eq!(r.summary.status, SummaryStatus::UnsupportedPlatform);
        assert_eq!(r.os.platform, std::env::consts::OS);
    }
}
