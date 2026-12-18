//! Runs the platform probes for `--selftest` and evaluates them into a [`SelftestReport`].

use std::any::Any;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use crate::device::EndpointInfo;
use crate::report::{
    EnumerationError, MmcssResult, OsInfo, ProbeFailure, ProbeFailureKind, SelftestInput,
    SelftestReport,
};

/// How long the device probes may take before the selftest gives up and reports the timeout.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Facts gathered by the device probe thread.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceFacts {
    /// Per-flow enumeration failures.
    pub enumeration_errors: Vec<EnumerationError>,
    /// Every endpoint found.
    pub endpoints: Vec<EndpointInfo>,
    /// MMCSS probe.
    pub mmcss: MmcssResult,
}

/// Gather OS facts on this thread, device facts on a worker thread (so a misbehaving driver
/// cannot hang the CLI), and judge them. OS facts survive a device probe failure.
pub fn run() -> SelftestReport {
    SelftestReport::evaluate(assemble(
        os_info(),
        run_with_timeout("selftest-probe", PROBE_TIMEOUT, device_facts),
    ))
}

fn assemble(os: OsInfo, devices: Result<DeviceFacts, ProbeFailure>) -> SelftestInput {
    match devices {
        Ok(facts) => SelftestInput {
            os,
            probe_failure: None,
            enumeration_errors: facts.enumeration_errors,
            endpoints: facts.endpoints,
            mmcss: facts.mmcss,
        },
        Err(failure) => SelftestInput {
            os,
            mmcss: MmcssResult::NotRun {
                reason: format!("device probes failed: {}", failure.message),
            },
            probe_failure: Some(failure),
            enumeration_errors: Vec::new(),
            endpoints: Vec::new(),
        },
    }
}

/// Run `f` on a named worker thread and wait at most `timeout` for its result.
///
/// Distinguishes a timeout, a panic inside `f` (the channel disconnects without a value) and a
/// failure to spawn the thread.
///
/// On timeout the worker is detached, not killed: Rust cannot stop a thread blocked inside a
/// driver call. The process then exits normally and Windows terminates the thread. One caveat:
/// if that thread is stuck while holding the loader lock (e.g. inside a driver's `DllMain`),
/// `ExitProcess` can still block during DLL detach. Nothing here can prevent that, so CI also
/// bounds the step with `timeout-minutes`.
pub fn run_with_timeout<T, F>(name: &str, timeout: Duration, f: F) -> Result<T, ProbeFailure>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            // The receiver may have timed out and gone away; nothing to do then.
            let _ = tx.send(f());
        })
        .map_err(|e| ProbeFailure {
            kind: ProbeFailureKind::SpawnFailed,
            message: format!("could not start {name} thread: {e}"),
        })?;
    match rx.recv_timeout(timeout) {
        Ok(value) => Ok(value),
        Err(RecvTimeoutError::Timeout) => Err(ProbeFailure {
            kind: ProbeFailureKind::Timeout,
            message: format!(
                "{name} thread did not finish within {:.1} s",
                timeout.as_secs_f64()
            ),
        }),
        Err(RecvTimeoutError::Disconnected) => {
            // The sender was dropped without sending, so `f` unwound; collect its message.
            let detail = match handle.join() {
                Err(payload) => panic_message(payload.as_ref()),
                Ok(()) => "exited without a result".to_owned(),
            };
            Err(ProbeFailure {
                kind: ProbeFailureKind::Panicked,
                message: format!("{name} thread panicked: {detail}"),
            })
        }
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned())
}

#[cfg(windows)]
fn os_info() -> OsInfo {
    crate::wasapi::os_info()
}

#[cfg(windows)]
fn device_facts() -> DeviceFacts {
    crate::wasapi::device_facts()
}

#[cfg(not(windows))]
fn os_info() -> OsInfo {
    OsInfo {
        platform: std::env::consts::OS.to_owned(),
        version: None,
        version_error: Some("not Windows".to_owned()),
    }
}

#[cfg(not(windows))]
fn device_facts() -> DeviceFacts {
    DeviceFacts {
        enumeration_errors: Vec::new(),
        endpoints: Vec::new(),
        mmcss: MmcssResult::NotRun {
            reason: "MMCSS is Windows-only".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{OsVersion, SummaryStatus};

    #[test]
    fn timeout_runner_returns_the_value() {
        assert_eq!(
            run_with_timeout("ok", Duration::from_secs(10), || 42),
            Ok(42)
        );
    }

    #[test]
    fn timeout_runner_reports_timeouts() {
        let err = run_with_timeout("slow", Duration::from_millis(50), || {
            thread::sleep(Duration::from_secs(5));
        })
        .unwrap_err();
        assert_eq!(err.kind, ProbeFailureKind::Timeout);
        assert!(
            err.message.contains("slow thread did not finish"),
            "{}",
            err.message
        );
    }

    #[test]
    fn timeout_runner_reports_panics_promptly() {
        let started = std::time::Instant::now();
        let err = run_with_timeout("crashy", Duration::from_secs(30), || -> u32 {
            panic!("driver exploded")
        })
        .unwrap_err();
        assert_eq!(err.kind, ProbeFailureKind::Panicked);
        assert!(err.message.contains("driver exploded"), "{}", err.message);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "waited for the timeout"
        );
    }

    #[test]
    fn failed_probes_keep_os_facts() {
        let os = OsInfo {
            platform: "windows".to_owned(),
            version: Some(OsVersion {
                major: 10,
                minor: 0,
                build: 26_100,
            }),
            version_error: None,
        };
        let input = assemble(
            os.clone(),
            Err(ProbeFailure {
                kind: ProbeFailureKind::Timeout,
                message: "selftest-probe thread did not finish within 60.0 s".to_owned(),
            }),
        );
        assert_eq!(input.os, os);
        let r = SelftestReport::evaluate(input);
        assert_eq!(r.summary.status, SummaryStatus::ProbeTimeout);
        assert_eq!(r.os.version.map(|v| v.build), Some(26_100));
        assert!(matches!(r.mmcss, MmcssResult::NotRun { .. }));
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_selftest_is_unsupported() {
        let r = run();
        assert_eq!(r.summary.status, SummaryStatus::UnsupportedPlatform);
        assert_eq!(r.os.platform, std::env::consts::OS);
    }
}
