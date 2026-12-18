//! `--selftest` report: JSON schema, pass/warn/fail evaluation and text rendering.
//!
//! The Windows backend only gathers facts ([`SelftestInput`]); every judgement is made here, in
//! platform-neutral code, so it is unit-tested on any OS.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::device::{DefaultRole, Direction, EndpointInfo, VbCableRole};
use crate::format::FormatCheck;
use crate::io::AUDCLNT_E_SERVICE_NOT_RUNNING;
use crate::period::{DevicePeriodProbe, EnginePeriodProbe, OsFailure};

/// Bumped whenever a field is removed or changes meaning.
pub const SCHEMA_VERSION: u32 = 1;

/// First Windows build with WASAPI process loopback (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`).
pub const PROCESS_LOOPBACK_MIN_BUILD: u32 = 20_348;

/// Process exit codes of `audio-win --selftest`.
pub mod exit_code {
    /// Every check passed.
    pub const PASS: u8 = 0;
    /// Usable, but at least one check needs attention.
    pub const WARN: u8 = 1;
    /// At least one check failed; gamemix will not work as configured.
    pub const FAIL: u8 = 2;
    /// No active audio endpoints (e.g. a CI runner).
    pub const NO_ENDPOINTS: u8 = 3;
    /// Not running on Windows.
    pub const UNSUPPORTED_PLATFORM: u8 = 4;
    /// The selftest itself could not finish: the probes timed out or crashed, endpoint
    /// enumeration failed unexpectedly, or the JSON file could not be written.
    pub const ERROR: u8 = 5;
    /// Bad command line.
    pub const USAGE: u8 = 64;
}

/// Windows version from `RtlGetVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsVersion {
    /// Major version (10 for Windows 10 and 11).
    pub major: u32,
    /// Minor version.
    pub minor: u32,
    /// Build number (Windows 11 starts at 22000).
    pub build: u32,
}

/// Operating-system facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsInfo {
    /// `std::env::consts::OS` (`windows`, `macos`, ...).
    pub platform: String,
    /// Windows version, when known.
    pub version: Option<OsVersion>,
    /// Why `version` is missing.
    pub version_error: Option<String>,
}

impl OsInfo {
    /// Whether WASAPI process loopback is available (build >= 20348).
    pub fn process_loopback_eligible(&self) -> bool {
        self.version
            .is_some_and(|v| v.build >= PROCESS_LOOPBACK_MIN_BUILD)
    }
}

/// Result of registering a scratch thread with MMCSS "Pro Audio".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MmcssResult {
    /// `AvSetMmThreadCharacteristicsW` succeeded.
    Registered {
        /// Task index MMCSS assigned.
        task_index: u32,
        /// `AvRevertMmThreadCharacteristics` failure, if any.
        revert_error: Option<OsFailure>,
    },
    /// Registration failed.
    Failed(OsFailure),
    /// Not attempted (non-Windows, or the probe thread did not answer in time).
    NotRun {
        /// Why.
        reason: String,
    },
}

/// Endpoint enumeration failed for one data flow, or entirely (`direction: None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumerationError {
    /// The flow whose list could not be read; `None` when enumeration could not start at all
    /// (COM initialization, `IMMDeviceEnumerator` creation).
    pub direction: Option<Direction>,
    /// The failing call.
    pub error: OsFailure,
}

impl EnumerationError {
    /// `AUDCLNT_E_SERVICE_NOT_RUNNING`: an expected "no audio" condition, not a probe bug.
    pub fn is_service_not_running(&self) -> bool {
        self.error.code == Some(AUDCLNT_E_SERVICE_NOT_RUNNING)
    }

    fn describe(&self) -> String {
        match self.direction {
            Some(Direction::Render) => format!("render: {}", self.error.message),
            Some(Direction::Capture) => format!("capture: {}", self.error.message),
            None => self.error.message.clone(),
        }
    }
}

/// How the probe thread failed to deliver its facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeFailureKind {
    /// It did not answer within the timeout (e.g. a driver hung).
    Timeout,
    /// It panicked.
    Panicked,
    /// It could not be started.
    SpawnFailed,
}

/// The device probes did not complete; whatever was gathered before them is still reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeFailure {
    /// What went wrong.
    pub kind: ProbeFailureKind,
    /// Detail for humans.
    pub message: String,
}

/// Raw facts gathered by a platform backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelftestInput {
    /// OS facts (gathered before, and independently of, the device probes).
    pub os: OsInfo,
    /// Set when the device probes timed out, panicked or could not start.
    pub probe_failure: Option<ProbeFailure>,
    /// Enumeration failures; a failed flow does not discard the other flow's endpoints.
    pub enumeration_errors: Vec<EnumerationError>,
    /// All render and capture endpoints, in every state.
    pub endpoints: Vec<EndpointInfo>,
    /// MMCSS probe.
    pub mmcss: MmcssResult,
}

/// Outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Fine.
    Pass,
    /// Works, but look at it.
    Warn,
    /// Broken.
    Fail,
}

/// One named check with its verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// Stable identifier, e.g. `default_render_format`.
    pub name: String,
    /// Verdict.
    pub status: CheckStatus,
    /// What was found and what to do about it.
    pub message: String,
}

impl Check {
    fn new(name: &str, status: CheckStatus, message: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            status,
            message: message.into(),
        }
    }
}

/// Overall result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryStatus {
    /// All checks passed.
    Pass,
    /// Some check warned.
    Warn,
    /// Some check failed.
    Fail,
    /// No active audio endpoints, or the Windows Audio service is not running.
    NoEndpoints,
    /// Not Windows.
    UnsupportedPlatform,
    /// The device probes did not answer in time.
    ProbeTimeout,
    /// The device probes crashed or could not start, or enumeration failed unexpectedly.
    ProbeError,
}

impl SummaryStatus {
    /// Process exit code for this status.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Pass => exit_code::PASS,
            Self::Warn => exit_code::WARN,
            Self::Fail => exit_code::FAIL,
            Self::NoEndpoints => exit_code::NO_ENDPOINTS,
            Self::UnsupportedPlatform => exit_code::UNSUPPORTED_PLATFORM,
            Self::ProbeTimeout | Self::ProbeError => exit_code::ERROR,
        }
    }
}

/// Overall result plus the exit code the binary returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// Overall status.
    pub status: SummaryStatus,
    /// `audio-win` process exit code.
    pub exit_code: u8,
    /// One-line explanation.
    pub message: String,
}

/// VB-CABLE presence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VbCableStatus {
    /// Both "CABLE Input" (render) and "CABLE Output" (capture) are active.
    pub present: bool,
    /// ID of the active "CABLE Input" render endpoint.
    pub input_id: Option<String>,
    /// ID of the active "CABLE Output" capture endpoint.
    pub output_id: Option<String>,
    /// Matching endpoints that exist but are not active (disabled, not present).
    pub inactive_ids: Vec<String>,
}

/// The default render (console) endpoint and its format verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultRenderCheck {
    /// Endpoint ID.
    pub id: String,
    /// Friendly name.
    pub name: String,
    /// 48 kHz / stereo verdict (missing if the mix format could not be read).
    pub format_check: Option<FormatCheck>,
}

/// The full `--selftest` report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelftestReport {
    /// [`SCHEMA_VERSION`].
    pub schema_version: u32,
    /// `audio-win` crate version.
    pub tool_version: String,
    /// OS facts.
    pub os: OsInfo,
    /// Process loopback available (Windows build >= 20348).
    pub process_loopback_eligible: bool,
    /// Device probe failure (timeout, panic), if any.
    pub probe_failure: Option<ProbeFailure>,
    /// Endpoint enumeration failures, per flow.
    pub enumeration_errors: Vec<EnumerationError>,
    /// Every endpoint found.
    pub endpoints: Vec<EndpointInfo>,
    /// VB-CABLE presence.
    pub vb_cable: VbCableStatus,
    /// Default render endpoint format verdict.
    pub default_render: Option<DefaultRenderCheck>,
    /// MMCSS "Pro Audio" probe.
    pub mmcss: MmcssResult,
    /// Individual checks, in a stable order.
    pub checks: Vec<Check>,
    /// Overall result.
    pub summary: Summary,
}

impl SelftestReport {
    /// Judge the gathered facts.
    pub fn evaluate(input: SelftestInput) -> Self {
        let SelftestInput {
            os,
            probe_failure,
            enumeration_errors,
            endpoints,
            mmcss,
        } = input;

        let vb_cable = vb_cable_status(&endpoints);
        let default_render = endpoints
            .iter()
            .find(|e| {
                e.direction == Direction::Render
                    && e.is_active()
                    && e.is_default(DefaultRole::Console)
            })
            .map(|e| DefaultRenderCheck {
                id: e.id.clone(),
                name: e.name.clone(),
                format_check: e.format_check.clone(),
            });

        let mut report = Self {
            schema_version: SCHEMA_VERSION,
            tool_version: env!("CARGO_PKG_VERSION").to_owned(),
            process_loopback_eligible: os.process_loopback_eligible(),
            os,
            probe_failure,
            enumeration_errors,
            endpoints,
            vb_cable,
            default_render,
            mmcss,
            checks: Vec::new(),
            summary: Summary {
                status: SummaryStatus::Pass,
                exit_code: exit_code::PASS,
                message: String::new(),
            },
        };

        if report.os.platform != "windows" {
            report.checks.push(Check::new(
                "platform",
                CheckStatus::Fail,
                format!(
                    "the WASAPI selftest only runs on Windows (this is {})",
                    report.os.platform
                ),
            ));
            report.summary = summary(
                SummaryStatus::UnsupportedPlatform,
                "unsupported platform: run this on the Windows PC",
            );
            return report;
        }

        report.checks = build_checks(&report);
        let active = report.endpoints.iter().filter(|e| e.is_active()).count();
        let unexpected_enumeration_error = report
            .enumeration_errors
            .iter()
            .find(|e| !e.is_service_not_running());
        report.summary = if let Some(pf) = &report.probe_failure {
            let status = match pf.kind {
                ProbeFailureKind::Timeout => SummaryStatus::ProbeTimeout,
                ProbeFailureKind::Panicked | ProbeFailureKind::SpawnFailed => {
                    SummaryStatus::ProbeError
                }
            };
            summary(
                status,
                format!("ERROR: device probes failed: {}", pf.message),
            )
        } else if active == 0 {
            match unexpected_enumeration_error {
                Some(err) => summary(
                    SummaryStatus::ProbeError,
                    format!("ERROR: endpoint enumeration failed ({})", err.describe()),
                ),
                None if report.enumeration_errors.is_empty() => summary(
                    SummaryStatus::NoEndpoints,
                    "no audio endpoints: no active render or capture device",
                ),
                None => summary(
                    SummaryStatus::NoEndpoints,
                    "no audio endpoints: the Windows Audio service is not running",
                ),
            }
        } else {
            let worst = report.checks.iter().map(|c| c.status).max();
            let failing: Vec<&str> = report
                .checks
                .iter()
                .filter(|c| Some(c.status) == worst && c.status != CheckStatus::Pass)
                .map(|c| c.name.as_str())
                .collect();
            match worst {
                Some(CheckStatus::Fail) => {
                    summary(SummaryStatus::Fail, format!("FAIL: {}", failing.join(", ")))
                }
                Some(CheckStatus::Warn) => {
                    summary(SummaryStatus::Warn, format!("WARN: {}", failing.join(", ")))
                }
                _ => summary(SummaryStatus::Pass, "PASS: all checks passed"),
            }
        };
        report
    }

    /// Human-readable rendering for the terminal.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        // Writing to a String cannot fail.
        let _ = self.write_text(&mut out);
        out
    }

    fn write_text(&self, out: &mut String) -> std::fmt::Result {
        writeln!(
            out,
            "gamemix audio selftest (audio-win {})",
            self.tool_version
        )?;
        match self.os.version {
            Some(v) => writeln!(
                out,
                "OS: {} {}.{} build {} (process loopback: {})",
                self.os.platform,
                v.major,
                v.minor,
                v.build,
                if self.process_loopback_eligible {
                    "yes"
                } else {
                    "no"
                }
            )?,
            None => writeln!(
                out,
                "OS: {} (version unknown{})",
                self.os.platform,
                self.os
                    .version_error
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            )?,
        }
        if let Some(pf) = &self.probe_failure {
            writeln!(out, "Device probes failed: {}", pf.message)?;
        }
        for err in &self.enumeration_errors {
            writeln!(out, "Endpoint enumeration failed: {}", err.describe())?;
        }

        writeln!(out, "\nEndpoints ({}):", self.endpoints.len())?;
        for e in &self.endpoints {
            let dir = match e.direction {
                Direction::Render => "render ",
                Direction::Capture => "capture",
            };
            let mut tags = Vec::new();
            if !e.default_roles.is_empty() {
                let roles: Vec<&str> = e
                    .default_roles
                    .iter()
                    .map(|r| match r {
                        DefaultRole::Console => "console",
                        DefaultRole::Multimedia => "multimedia",
                        DefaultRole::Communications => "communications",
                    })
                    .collect();
                tags.push(format!("default: {}", roles.join("/")));
            }
            if let Some(role) = e.vb_cable {
                tags.push(match role {
                    VbCableRole::Input => "VB-CABLE input".to_owned(),
                    VbCableRole::Output => "VB-CABLE output".to_owned(),
                });
            }
            writeln!(
                out,
                "  [{dir}] {} ({:?}){}",
                e.name,
                e.state,
                if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(", "))
                }
            )?;
            if let Some(check) = &e.format_check {
                writeln!(out, "      format: {}", check.message)?;
            }
            for err in &e.errors {
                writeln!(out, "      error: {err}")?;
            }
        }

        let probed: Vec<&EndpointInfo> = self
            .endpoints
            .iter()
            .filter(|e| e.periods.is_some())
            .collect();
        if !probed.is_empty() {
            writeln!(
                out,
                "\nPeriods (engine: default/fundamental/min/max frames = ms; device: default/min ms):"
            )?;
            for e in probed {
                let Some(p) = &e.periods else { continue };
                let engine = match &p.engine {
                    EnginePeriodProbe::Ok(ep) => format!(
                        "{}/{}/{}/{} = {:.2}/{:.2}/{:.2}/{:.2} ms",
                        ep.default_frames,
                        ep.fundamental_frames,
                        ep.min_frames,
                        ep.max_frames,
                        ep.default_ms,
                        ep.fundamental_ms,
                        ep.min_ms,
                        ep.max_ms
                    ),
                    EnginePeriodProbe::NotSupported { detail } => format!("n/a ({detail})"),
                    EnginePeriodProbe::Error(f) => format!("error: {}", f.message),
                };
                let device = match &p.device {
                    DevicePeriodProbe::Ok(dp) => {
                        format!("{:.2}/{:.2} ms", dp.default_ms, dp.minimum_ms)
                    }
                    DevicePeriodProbe::Error(f) => format!("error: {}", f.message),
                };
                writeln!(out, "  {}\n      engine {engine}; device {device}", e.name)?;
            }
        }

        writeln!(out, "\nChecks:")?;
        for c in &self.checks {
            let tag = match c.status {
                CheckStatus::Pass => "PASS",
                CheckStatus::Warn => "WARN",
                CheckStatus::Fail => "FAIL",
            };
            writeln!(out, "  {tag} {}: {}", c.name, c.message)?;
        }
        writeln!(
            out,
            "\nSummary: {} (exit code {})",
            self.summary.message, self.summary.exit_code
        )
    }
}

fn summary(status: SummaryStatus, message: impl Into<String>) -> Summary {
    Summary {
        status,
        exit_code: status.exit_code(),
        message: message.into(),
    }
}

fn vb_cable_status(endpoints: &[EndpointInfo]) -> VbCableStatus {
    let active_id = |role| {
        endpoints
            .iter()
            .find(|e| e.vb_cable == Some(role) && e.is_active())
            .map(|e| e.id.clone())
    };
    let input_id = active_id(VbCableRole::Input);
    let output_id = active_id(VbCableRole::Output);
    VbCableStatus {
        present: input_id.is_some() && output_id.is_some(),
        input_id,
        output_id,
        inactive_ids: endpoints
            .iter()
            .filter(|e| e.vb_cable.is_some() && !e.is_active())
            .map(|e| e.id.clone())
            .collect(),
    }
}

fn build_checks(report: &SelftestReport) -> Vec<Check> {
    use CheckStatus::{Fail, Pass, Warn};
    let mut checks = Vec::new();

    if let Some(pf) = &report.probe_failure {
        checks.push(Check::new(
            "probe",
            Fail,
            format!("device probes did not complete: {}", pf.message),
        ));
    }

    // OS build / process loopback eligibility.
    checks.push(match report.os.version {
        Some(v) if v.build >= PROCESS_LOOPBACK_MIN_BUILD => Check::new(
            "os_build",
            Pass,
            format!("build {}: process loopback available", v.build),
        ),
        Some(v) => Check::new(
            "os_build",
            Warn,
            format!(
                "build {} < {PROCESS_LOOPBACK_MIN_BUILD}: process loopback unavailable, VB-CABLE only",
                v.build
            ),
        ),
        None => Check::new(
            "os_build",
            Warn,
            format!(
                "Windows build unknown ({})",
                report.os.version_error.as_deref().unwrap_or("no detail")
            ),
        ),
    });

    // Endpoints.
    let count = |dir| {
        report
            .endpoints
            .iter()
            .filter(|e| e.direction == dir && e.is_active())
            .count()
    };
    let (render, capture) = (count(Direction::Render), count(Direction::Capture));
    let enumeration_detail = report
        .enumeration_errors
        .iter()
        .map(EnumerationError::describe)
        .collect::<Vec<_>>()
        .join("; ");
    checks.push(if render + capture == 0 {
        Check::new(
            "endpoints",
            Fail,
            if enumeration_detail.is_empty() {
                "no audio endpoints".to_owned()
            } else {
                format!("no audio endpoints (enumeration failed: {enumeration_detail})")
            },
        )
    } else {
        Check::new(
            "endpoints",
            Pass,
            format!("{render} active render, {capture} active capture"),
        )
    });
    if render + capture > 0 && !enumeration_detail.is_empty() {
        checks.push(Check::new(
            "endpoint_enumeration",
            Warn,
            format!("some endpoints could not be listed: {enumeration_detail}"),
        ));
    }
    let probe_errors: Vec<&str> = report
        .endpoints
        .iter()
        .filter(|e| e.is_active() && !e.errors.is_empty())
        .map(|e| e.name.as_str())
        .collect();
    if !probe_errors.is_empty() {
        checks.push(Check::new(
            "endpoint_probe",
            Warn,
            format!("could not fully probe: {}", probe_errors.join(", ")),
        ));
    }

    // Default render device format.
    checks.push(match &report.default_render {
        None => Check::new(
            "default_render_format",
            Fail,
            "no active default render device",
        ),
        Some(DefaultRenderCheck {
            name,
            format_check: Some(fc),
            ..
        }) => Check::new(
            "default_render_format",
            if fc.accepted { Pass } else { Fail },
            format!("{name}: {}", fc.message),
        ),
        Some(DefaultRenderCheck { name, .. }) => Check::new(
            "default_render_format",
            Fail,
            format!("{name}: mix format could not be read"),
        ),
    });

    // Default render device low-latency periods.
    if let Some(dr) = &report.default_render {
        let periods = report
            .endpoints
            .iter()
            .find(|e| e.id == dr.id)
            .and_then(|e| e.periods.as_ref());
        checks.push(match periods.map(|p| &p.engine) {
            Some(EnginePeriodProbe::Ok(ep)) if ep.supports_low_latency() => Check::new(
                "default_render_period",
                Pass,
                format!(
                    "low-latency shared mode down to {} frames ({:.2} ms)",
                    ep.min_frames, ep.min_ms
                ),
            ),
            Some(EnginePeriodProbe::Ok(ep)) => Check::new(
                "default_render_period",
                Warn,
                format!(
                    "engine period fixed at {} frames ({:.2} ms); the driver offers no low-latency periods",
                    ep.default_frames, ep.default_ms
                ),
            ),
            Some(EnginePeriodProbe::NotSupported { detail }) => Check::new(
                "default_render_period",
                Warn,
                format!("no low-latency shared mode ({detail}); the default device period applies"),
            ),
            Some(EnginePeriodProbe::Error(f)) => Check::new(
                "default_render_period",
                Warn,
                format!("engine period query failed: {}", f.message),
            ),
            None => Check::new("default_render_period", Warn, "periods not probed"),
        });
    }

    // VB-CABLE.
    let vb = &report.vb_cable;
    checks.push(if vb.present {
        Check::new("vb_cable", Pass, "CABLE Input and CABLE Output are active")
    } else {
        let mut missing = Vec::new();
        if vb.input_id.is_none() {
            missing.push("CABLE Input (render)");
        }
        if vb.output_id.is_none() {
            missing.push("CABLE Output (capture)");
        }
        let hint = if vb.inactive_ids.is_empty() {
            "install VB-CABLE from https://vb-cable.com"
        } else {
            "VB-CABLE is installed but disabled; enable it in Sound settings"
        };
        Check::new(
            "vb_cable",
            Warn,
            format!("missing {}; {hint}", missing.join(" and ")),
        )
    });
    if vb.input_id.is_some() || vb.output_id.is_some() {
        let refused: Vec<String> = report
            .endpoints
            .iter()
            .filter(|e| e.vb_cable.is_some() && e.is_active())
            .filter_map(|e| match &e.format_check {
                Some(fc) if fc.accepted => None,
                Some(fc) => Some(format!("{}: {}", e.name, fc.message)),
                None => Some(format!("{}: mix format could not be read", e.name)),
            })
            .collect();
        checks.push(if !refused.is_empty() {
            Check::new("vb_cable_format", Fail, refused.join(" | "))
        } else if vb.present {
            Check::new(
                "vb_cable_format",
                Pass,
                "CABLE Input and CABLE Output are 48000 Hz stereo",
            )
        } else {
            // Only one side is active: it is fine, but the pair cannot be vouched for.
            Check::new(
                "vb_cable_format",
                Warn,
                "only one VB-CABLE endpoint is active; the other side's format is unchecked",
            )
        });
    }

    // MMCSS.
    checks.push(match &report.mmcss {
        MmcssResult::Registered {
            task_index,
            revert_error: None,
        } => Check::new(
            "mmcss",
            Pass,
            format!("\"Pro Audio\" registration ok (task index {task_index}), reverted"),
        ),
        MmcssResult::Registered {
            revert_error: Some(f),
            ..
        } => Check::new(
            "mmcss",
            Warn,
            format!("\"Pro Audio\" registered but revert failed: {}", f.message),
        ),
        MmcssResult::Failed(f) => Check::new(
            "mmcss",
            Fail,
            format!("\"Pro Audio\" registration failed: {}", f.message),
        ),
        MmcssResult::NotRun { reason } => Check::new("mmcss", Fail, format!("not run: {reason}")),
    });

    checks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{EndpointState, FormatSource};
    use crate::format::{check_mix_format, MixFormat, SampleType};
    use crate::period::{DevicePeriod, EnginePeriod, PeriodReport};

    fn mix(rate: u32, channels: u16) -> MixFormat {
        MixFormat {
            sample_rate: rate,
            channels,
            sample_type: SampleType::Float,
            bits_per_sample: 32,
            valid_bits_per_sample: 32,
            channel_mask: Some(0x3),
            format_tag: crate::format::WAVE_FORMAT_EXTENSIBLE,
        }
    }

    fn endpoint(id: &str, name: &str, dir: Direction, rate: u32) -> EndpointInfo {
        let mf = mix(rate, 2);
        EndpointInfo {
            id: id.to_owned(),
            name: name.to_owned(),
            direction: dir,
            state: EndpointState::Active,
            default_roles: Vec::new(),
            vb_cable: crate::device::vb_cable_role(name, dir),
            mix_format: Some(mf),
            format_source: Some(FormatSource::MixFormat),
            format_check: Some(check_mix_format(&mf)),
            periods: Some(PeriodReport {
                device: DevicePeriodProbe::Ok(DevicePeriod::from_hns(100_000, 30_000)),
                engine: EnginePeriodProbe::Ok(EnginePeriod::from_frames(rate, 480, 48, 144, 480)),
            }),
            errors: Vec::new(),
        }
    }

    fn windows_os(build: u32) -> OsInfo {
        OsInfo {
            platform: "windows".to_owned(),
            version: Some(OsVersion {
                major: 10,
                minor: 0,
                build,
            }),
            version_error: None,
        }
    }

    fn mmcss_ok() -> MmcssResult {
        MmcssResult::Registered {
            task_index: 1,
            revert_error: None,
        }
    }

    fn healthy_pc() -> SelftestInput {
        let mut headset = endpoint("{h}", "Headphones (USB Audio)", Direction::Render, 48_000);
        headset.default_roles = vec![DefaultRole::Console, DefaultRole::Multimedia];
        SelftestInput {
            os: windows_os(26_100),
            probe_failure: None,
            enumeration_errors: Vec::new(),
            endpoints: vec![
                headset,
                endpoint(
                    "{ci}",
                    "CABLE Input (VB-Audio Virtual Cable)",
                    Direction::Render,
                    48_000,
                ),
                endpoint(
                    "{co}",
                    "CABLE Output (VB-Audio Virtual Cable)",
                    Direction::Capture,
                    48_000,
                ),
            ],
            mmcss: mmcss_ok(),
        }
    }

    fn check<'a>(r: &'a SelftestReport, name: &str) -> &'a Check {
        r.checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("missing check {name}: {:?}", r.checks))
    }

    #[test]
    fn healthy_pc_passes() {
        let r = SelftestReport::evaluate(healthy_pc());
        assert_eq!(r.summary.status, SummaryStatus::Pass, "{:#?}", r.checks);
        assert_eq!(r.summary.exit_code, 0);
        assert!(r.vb_cable.present);
        assert_eq!(r.vb_cable.input_id.as_deref(), Some("{ci}"));
        assert_eq!(r.vb_cable.output_id.as_deref(), Some("{co}"));
        assert!(r.process_loopback_eligible);
        assert_eq!(
            r.default_render.as_ref().map(|d| d.id.as_str()),
            Some("{h}")
        );
        assert!(r.checks.iter().all(|c| c.status == CheckStatus::Pass));
    }

    #[test]
    fn missing_vb_cable_warns_with_install_hint() {
        let mut input = healthy_pc();
        input.endpoints.retain(|e| e.vb_cable.is_none());
        let r = SelftestReport::evaluate(input);
        assert_eq!(r.summary.status, SummaryStatus::Warn);
        assert_eq!(r.summary.exit_code, exit_code::WARN);
        let c = check(&r, "vb_cable");
        assert!(c.message.contains("vb-cable.com"), "{}", c.message);
        assert!(r.checks.iter().all(|c| c.name != "vb_cable_format"));
    }

    #[test]
    fn disabled_vb_cable_says_enable() {
        let mut input = healthy_pc();
        input.endpoints[2].state = EndpointState::Disabled;
        let r = SelftestReport::evaluate(input);
        assert!(!r.vb_cable.present);
        assert_eq!(r.vb_cable.inactive_ids, vec!["{co}".to_owned()]);
        assert!(check(&r, "vb_cable").message.contains("enable it"));
    }

    #[test]
    fn wrong_default_render_format_fails() {
        let mut input = healthy_pc();
        let mf = mix(44_100, 2);
        input.endpoints[0].mix_format = Some(mf);
        input.endpoints[0].format_check = Some(check_mix_format(&mf));
        let r = SelftestReport::evaluate(input);
        assert_eq!(r.summary.status, SummaryStatus::Fail);
        assert_eq!(r.summary.exit_code, exit_code::FAIL);
        assert!(r.summary.message.contains("default_render_format"));
        assert!(check(&r, "default_render_format").message.contains("44100"));
    }

    #[test]
    fn wrong_vb_cable_format_fails() {
        let mut input = healthy_pc();
        let mf = mix(44_100, 2);
        input.endpoints[2].format_check = Some(check_mix_format(&mf));
        let r = SelftestReport::evaluate(input);
        assert_eq!(check(&r, "vb_cable_format").status, CheckStatus::Fail);
        assert_eq!(r.summary.status, SummaryStatus::Fail);
    }

    #[test]
    fn old_build_and_no_iaudioclient3_warn() {
        let mut input = healthy_pc();
        input.os = windows_os(19_045);
        input.endpoints[0].periods.as_mut().unwrap().engine = EnginePeriodProbe::NotSupported {
            detail: "E_NOTIMPL".to_owned(),
        };
        let r = SelftestReport::evaluate(input);
        assert!(!r.process_loopback_eligible);
        assert_eq!(check(&r, "os_build").status, CheckStatus::Warn);
        assert_eq!(check(&r, "default_render_period").status, CheckStatus::Warn);
        assert_eq!(r.summary.status, SummaryStatus::Warn);
        assert!(r.summary.message.contains("os_build"));
        assert!(r.summary.message.contains("default_render_period"));
    }

    #[test]
    fn no_default_render_fails() {
        let mut input = healthy_pc();
        input.endpoints[0].default_roles.clear();
        let r = SelftestReport::evaluate(input);
        assert_eq!(check(&r, "default_render_format").status, CheckStatus::Fail);
        assert!(r.default_render.is_none());
    }

    #[test]
    fn mmcss_failure_fails() {
        let mut input = healthy_pc();
        input.mmcss = MmcssResult::Failed(OsFailure {
            code: Some(1552),
            message: "The specified task name is invalid.".to_owned(),
        });
        let r = SelftestReport::evaluate(input);
        assert_eq!(check(&r, "mmcss").status, CheckStatus::Fail);
        assert_eq!(r.summary.status, SummaryStatus::Fail);
    }

    fn service_not_running(direction: Option<Direction>) -> EnumerationError {
        EnumerationError {
            direction,
            error: OsFailure {
                code: Some(AUDCLNT_E_SERVICE_NOT_RUNNING),
                message: "audio service not running".to_owned(),
            },
        }
    }

    #[test]
    fn zero_endpoints_is_its_own_exit_path() {
        for enumeration_errors in [
            Vec::new(),
            vec![service_not_running(None)],
            vec![
                service_not_running(Some(Direction::Render)),
                service_not_running(Some(Direction::Capture)),
            ],
        ] {
            let r = SelftestReport::evaluate(SelftestInput {
                os: windows_os(20_348),
                probe_failure: None,
                enumeration_errors: enumeration_errors.clone(),
                endpoints: Vec::new(),
                mmcss: MmcssResult::Failed(OsFailure {
                    code: None,
                    message: "no MMCSS on this runner".to_owned(),
                }),
            });
            assert_eq!(r.summary.status, SummaryStatus::NoEndpoints);
            assert_eq!(r.summary.exit_code, exit_code::NO_ENDPOINTS);
            assert!(r.summary.message.contains("no audio endpoints"));
            if !enumeration_errors.is_empty() {
                assert!(r.summary.message.contains("service is not running"));
            }
            assert!(!r.vb_cable.present);
        }
    }

    #[test]
    fn unexpected_enumeration_failure_is_an_error_not_no_endpoints() {
        let r = SelftestReport::evaluate(SelftestInput {
            os: windows_os(26_100),
            probe_failure: None,
            enumeration_errors: vec![EnumerationError {
                direction: None,
                error: OsFailure {
                    code: Some(0x8000_4005),
                    message: "Unspecified error (0x80004005)".to_owned(),
                },
            }],
            endpoints: Vec::new(),
            mmcss: mmcss_ok(),
        });
        assert_eq!(r.summary.status, SummaryStatus::ProbeError);
        assert_eq!(r.summary.exit_code, exit_code::ERROR);
        assert!(
            r.summary.message.contains("0x80004005"),
            "{}",
            r.summary.message
        );
    }

    #[test]
    fn probe_failures_are_errors_and_keep_os_facts() {
        for (kind, status) in [
            (ProbeFailureKind::Timeout, SummaryStatus::ProbeTimeout),
            (ProbeFailureKind::Panicked, SummaryStatus::ProbeError),
            (ProbeFailureKind::SpawnFailed, SummaryStatus::ProbeError),
        ] {
            let r = SelftestReport::evaluate(SelftestInput {
                os: windows_os(26_100),
                probe_failure: Some(ProbeFailure {
                    kind,
                    message: "probes did not finish within 60 s".to_owned(),
                }),
                enumeration_errors: Vec::new(),
                endpoints: Vec::new(),
                mmcss: MmcssResult::NotRun {
                    reason: "probe thread failed".to_owned(),
                },
            });
            assert_eq!(r.summary.status, status, "{kind:?}");
            assert_eq!(r.summary.exit_code, exit_code::ERROR, "{kind:?}");
            assert_ne!(r.summary.exit_code, exit_code::NO_ENDPOINTS);
            assert_eq!(r.os.version.map(|v| v.build), Some(26_100));
            assert!(r.process_loopback_eligible);
            assert_eq!(check(&r, "probe").status, CheckStatus::Fail);
            assert_eq!(check(&r, "os_build").status, CheckStatus::Pass);
        }
    }

    #[test]
    fn capture_enumeration_failure_keeps_render_endpoints() {
        let mut input = healthy_pc();
        input.endpoints.retain(|e| e.direction == Direction::Render);
        input.enumeration_errors.push(EnumerationError {
            direction: Some(Direction::Capture),
            error: OsFailure {
                code: Some(0x8007_000E),
                message: "out of memory".to_owned(),
            },
        });
        let r = SelftestReport::evaluate(input);
        assert_eq!(r.summary.status, SummaryStatus::Warn, "{:#?}", r.checks);
        assert_eq!(check(&r, "default_render_format").status, CheckStatus::Pass);
        let c = check(&r, "endpoint_enumeration");
        assert_eq!(c.status, CheckStatus::Warn);
        assert!(
            c.message.contains("capture: out of memory"),
            "{}",
            c.message
        );
    }

    #[test]
    fn one_sided_vb_cable_format_does_not_pass() {
        let mut input = healthy_pc();
        input
            .endpoints
            .retain(|e| e.vb_cable != Some(VbCableRole::Output));
        let r = SelftestReport::evaluate(input);
        assert_eq!(check(&r, "vb_cable_format").status, CheckStatus::Warn);
    }

    #[test]
    fn inactive_only_endpoints_count_as_none() {
        let mut input = healthy_pc();
        for e in &mut input.endpoints {
            e.state = EndpointState::Unplugged;
        }
        let r = SelftestReport::evaluate(input);
        assert_eq!(r.summary.status, SummaryStatus::NoEndpoints);
    }

    #[test]
    fn non_windows_is_unsupported() {
        let r = SelftestReport::evaluate(SelftestInput {
            os: OsInfo {
                platform: "macos".to_owned(),
                version: None,
                version_error: None,
            },
            probe_failure: None,
            enumeration_errors: Vec::new(),
            endpoints: Vec::new(),
            mmcss: MmcssResult::NotRun {
                reason: "not Windows".to_owned(),
            },
        });
        assert_eq!(r.summary.status, SummaryStatus::UnsupportedPlatform);
        assert_eq!(r.summary.exit_code, exit_code::UNSUPPORTED_PLATFORM);
        assert_eq!(r.checks.len(), 1);
    }

    #[test]
    fn exit_codes_are_distinct() {
        let mut codes = vec![
            exit_code::PASS,
            exit_code::WARN,
            exit_code::FAIL,
            exit_code::NO_ENDPOINTS,
            exit_code::UNSUPPORTED_PLATFORM,
            exit_code::ERROR,
            exit_code::USAGE,
        ];
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), 7);
    }

    #[test]
    fn json_round_trip() {
        let mut input = healthy_pc();
        input.endpoints[1].periods.as_mut().unwrap().engine = EnginePeriodProbe::Error(OsFailure {
            code: Some(0x8889_0008),
            message: "unsupported format".to_owned(),
        });
        input.endpoints[2].periods.as_mut().unwrap().device = DevicePeriodProbe::Error(OsFailure {
            code: None,
            message: "x".to_owned(),
        });
        input.endpoints.push(EndpointInfo {
            id: "{off}".to_owned(),
            name: "Speakers".to_owned(),
            direction: Direction::Render,
            state: EndpointState::NotPresent,
            default_roles: Vec::new(),
            vb_cable: None,
            mix_format: None,
            format_source: None,
            format_check: None,
            periods: None,
            errors: vec!["activate failed".to_owned()],
        });
        input.mmcss = MmcssResult::Registered {
            task_index: 7,
            revert_error: Some(OsFailure {
                code: Some(6),
                message: "invalid handle".to_owned(),
            }),
        };
        let report = SelftestReport::evaluate(input);
        let json = serde_json::to_string_pretty(&report).unwrap();
        let back: SelftestReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, report);

        // Spot-check the wire format the docs describe.
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["schema_version"], SCHEMA_VERSION);
        assert_eq!(v["summary"]["status"], "warn");
        assert_eq!(v["mmcss"]["status"], "registered");
        assert_eq!(v["endpoints"][0]["direction"], "render");
        assert_eq!(v["endpoints"][0]["periods"]["engine"]["status"], "ok");
        assert_eq!(v["endpoints"][0]["periods"]["engine"]["min_frames"], 144);
        assert_eq!(v["endpoints"][1]["periods"]["engine"]["status"], "error");
        assert_eq!(v["endpoints"][1]["vb_cable"], "input");
        assert_eq!(v["endpoints"][0]["format_check"]["sample_type"], "float");
    }

    #[test]
    fn text_rendering_mentions_key_facts() {
        let text = SelftestReport::evaluate(healthy_pc()).render_text();
        for needle in [
            "build 26100",
            "Headphones (USB Audio)",
            "VB-CABLE output",
            "default: console/multimedia",
            "480/48/144/480 = 10.00/1.00/3.00/10.00 ms",
            "PASS mmcss",
            "Summary: PASS",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
    }
}
