//! `dsp-eval score` manifests and the frozen-test-set guard (plan R8).
//!
//! ```toml
//! split = "dev"                 # "dev" (default) | "held_out"
//!
//! [chain]
//! processed = "gain:-6"         # same syntax as `dsp-eval process --chain`
//! reference = "gain:-6"         # self-attenuator disabled; defaults to `processed`
//!
//! [[stems]]
//! name = "me"
//! role = "self"                 # self | enemy | ambient | voip
//! wav = "me.wav"                # relative to the manifest; 48 kHz stereo
//! events = [
//!   { start_s = 0.5, end_s = 0.7, class = "gunshot" },
//! ]
//!
//! [score]                       # optional ScoreConfig overrides
//! baseline = "reference"
//! ```

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::attribution::{ChainFactory, ChainVariant, Stereo};
use crate::score::{EventLabel, ScoreConfig, Stem, StemRole};
use crate::{read_stereo_wav, ChainSpec, EvalError};
use dsp_core::Chain;

/// Which data split a manifest evaluates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    /// Development data: no guard.
    #[default]
    Dev,
    /// Frozen held-out test set: needs an explicit acknowledgement and is logged.
    HeldOut,
}

/// `[chain]` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainSection {
    /// Chain under test.
    pub processed: String,
    /// Same chain with the self-attenuator disabled; defaults to `processed`.
    #[serde(default)]
    pub reference: Option<String>,
}

/// One `[[stems]]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StemEntry {
    /// Name used in reports (must be unique).
    pub name: String,
    /// Role.
    pub role: StemRole,
    /// WAV path, relative to the manifest file.
    pub wav: PathBuf,
    /// Labelled events.
    #[serde(default)]
    pub events: Vec<EventLabel>,
}

/// Parsed manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Data split.
    #[serde(default)]
    pub split: Split,
    /// Chains.
    pub chain: ChainSection,
    /// Stems (mixed by summation).
    pub stems: Vec<StemEntry>,
    /// Scoring configuration overrides.
    #[serde(default)]
    pub score: ScoreConfig,
}

/// Manifest / guard failures.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// File I/O.
    #[error("{path}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Cause.
        source: std::io::Error,
    },
    /// TOML syntax or schema error.
    #[error("{path}: {source}")]
    Parse {
        /// Manifest path.
        path: PathBuf,
        /// Cause.
        source: toml::de::Error,
    },
    /// Semantically invalid manifest.
    #[error("invalid manifest: {0}")]
    Invalid(String),
    /// A WAV or chain spec could not be loaded.
    #[error(transparent)]
    Eval(#[from] EvalError),
    /// Held-out split without `--held-out-ack`.
    #[error(
        "manifest is a frozen held_out split; pass --held-out-ack <reason> to evaluate it (the run is logged)"
    )]
    HeldOutNotAcknowledged,
    /// `--held-out-ack` given with an empty reason.
    #[error("--held-out-ack needs a non-empty reason")]
    EmptyAck,
}

impl Manifest {
    /// Read and parse `path`.
    pub fn load(path: &Path) -> Result<Self, ManifestError> {
        let text = std::fs::read_to_string(path).map_err(|source| ManifestError::Io {
            path: path.to_owned(),
            source,
        })?;
        Self::parse(&text).map_err(|e| match e {
            ManifestError::Parse { source, .. } => ManifestError::Parse {
                path: path.to_owned(),
                source,
            },
            other => other,
        })
    }

    /// Parse manifest text.
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let m: Manifest = toml::from_str(text).map_err(|source| ManifestError::Parse {
            path: PathBuf::new(),
            source,
        })?;
        if m.stems.is_empty() {
            return Err(ManifestError::Invalid("no stems".into()));
        }
        let mut names: Vec<&str> = m.stems.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
            return Err(ManifestError::Invalid(format!(
                "duplicate stem name {:?}",
                w[0]
            )));
        }
        m.factory()?;
        Ok(m)
    }

    /// Chain factory for the `[chain]` table.
    pub fn factory(&self) -> Result<SpecFactory, ManifestError> {
        let reference_text = self
            .chain
            .reference
            .clone()
            .unwrap_or_else(|| self.chain.processed.clone());
        Ok(SpecFactory {
            processed: self.chain.processed.parse()?,
            reference: reference_text.parse()?,
            processed_text: self.chain.processed.clone(),
            reference_text,
        })
    }

    /// Read every stem WAV (paths relative to `base_dir`). All stems must be equally long.
    pub fn load_stems(&self, base_dir: &Path) -> Result<Vec<Stem>, ManifestError> {
        let mut out: Vec<Stem> = Vec::with_capacity(self.stems.len());
        for entry in &self.stems {
            let (l, r) = read_stereo_wav(&base_dir.join(&entry.wav))?;
            if let Some(first) = out.first() {
                if first.audio.len() != l.len() {
                    return Err(ManifestError::Invalid(format!(
                        "stem {:?} has {} frames, stem {:?} has {}",
                        entry.name,
                        l.len(),
                        first.name,
                        first.audio.len()
                    )));
                }
            }
            out.push(Stem {
                name: entry.name.clone(),
                role: entry.role,
                audio: Stereo::from_f32(&l, &r),
                events: entry.events.clone(),
            });
        }
        Ok(out)
    }
}

/// [`ChainFactory`] built from chain spec strings.
#[derive(Debug, Clone)]
pub struct SpecFactory {
    processed: ChainSpec,
    reference: ChainSpec,
    processed_text: String,
    reference_text: String,
}

impl ChainFactory for SpecFactory {
    fn build(&self, variant: ChainVariant) -> Chain {
        match variant {
            ChainVariant::Processed => self.processed.build(),
            ChainVariant::Reference => self.reference.build(),
        }
    }

    fn describe(&self) -> String {
        format!(
            "processed={} reference={}",
            self.processed_text, self.reference_text
        )
    }
}

/// Enforce the frozen-test-set rule: a `held_out` manifest needs a non-empty ack reason.
/// Returns the trimmed reason (if any) to log.
pub fn held_out_guard(split: Split, ack: Option<&str>) -> Result<Option<String>, ManifestError> {
    let ack = ack.map(str::trim);
    match (split, ack) {
        (_, Some("")) => Err(ManifestError::EmptyAck),
        (Split::HeldOut, None) => Err(ManifestError::HeldOutNotAcknowledged),
        (_, a) => Ok(a.map(str::to_owned)),
    }
}

/// One line of the evaluation log (JSON Lines).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalLogEntry {
    /// UTC time, RFC 3339.
    pub timestamp: String,
    /// `git rev-parse HEAD` of the working directory (`unknown` outside a repo), with
    /// `-dirty` appended when the tree has uncommitted changes.
    pub git_sha: String,
    /// The `--held-out-ack` reason.
    pub reason: String,
    /// Manifest path as given.
    pub manifest: String,
    /// Split evaluated.
    pub split: Split,
    /// Chain description.
    pub chain: String,
    /// `pass`, `fail`, or `error: <message>`.
    pub outcome: String,
}

/// Append `entry` as one JSON line to `path` (created if missing).
pub fn append_eval_log(path: &Path, entry: &EvalLogEntry) -> Result<(), ManifestError> {
    let io = |source| ManifestError::Io {
        path: path.to_owned(),
        source,
    };
    let mut line = serde_json::to_string(entry).expect("log entry serialises");
    line.push('\n');
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(io)?;
    f.write_all(line.as_bytes()).map_err(io)?;
    f.sync_all().map_err(io)
}

/// Current git commit of the working directory, `-dirty` if modified, else `unknown`.
pub fn git_sha() -> String {
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    };
    match run(&["rev-parse", "HEAD"]) {
        Some(sha) if !sha.is_empty() => match run(&["status", "--porcelain"]) {
            Some(s) if !s.is_empty() => format!("{sha}-dirty"),
            _ => sha,
        },
        _ => "unknown".to_owned(),
    }
}

/// `secs` since the Unix epoch as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn rfc3339_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// Now as RFC 3339 UTC.
pub fn now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    rfc3339_utc(secs)
}

/// Options for [`score_manifest`].
#[derive(Debug, Clone)]
pub struct ScoreRun<'a> {
    /// Manifest path.
    pub manifest: &'a Path,
    /// Report destination (JSON).
    pub out: &'a Path,
    /// `--held-out-ack` reason.
    pub held_out_ack: Option<&'a str>,
    /// Evaluation log; defaults to `evaluation-log.jsonl` next to the manifest.
    pub eval_log: Option<&'a Path>,
}

/// Errors from [`score_manifest`].
#[derive(Debug, thiserror::Error)]
pub enum ScoreRunError {
    /// Manifest, guard or I/O problem.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// Scoring refused the input.
    #[error(transparent)]
    Score(#[from] crate::score::ScoreError),
}

/// Load, guard, score and write the report. Held-out runs (and only those, after the guard
/// accepted them) append an [`EvalLogEntry`] whatever the outcome; an acknowledged dev run is
/// logged too.
pub fn score_manifest(run: &ScoreRun<'_>) -> Result<crate::score::Report, ScoreRunError> {
    let manifest = Manifest::load(run.manifest)?;
    let reason = held_out_guard(manifest.split, run.held_out_ack)?;
    let base_dir = run.manifest.parent().unwrap_or(Path::new("."));
    let factory = manifest.factory()?;

    let result = (|| -> Result<crate::score::Report, ScoreRunError> {
        let stems = manifest.load_stems(base_dir)?;
        let report = crate::score::score(&stems, &factory, &manifest.score)?;
        let json = serde_json::to_string_pretty(&report).expect("report serialises");
        std::fs::write(run.out, json + "\n").map_err(|source| ManifestError::Io {
            path: run.out.to_owned(),
            source,
        })?;
        Ok(report)
    })();

    if let Some(reason) = reason {
        let log_path = run
            .eval_log
            .map(Path::to_owned)
            .unwrap_or_else(|| base_dir.join("evaluation-log.jsonl"));
        let outcome = match &result {
            Ok(r) if r.pass => "pass".to_owned(),
            Ok(_) => "fail".to_owned(),
            Err(e) => format!("error: {e}"),
        };
        append_eval_log(
            &log_path,
            &EvalLogEntry {
                timestamp: now_rfc3339(),
                git_sha: git_sha(),
                reason,
                manifest: run.manifest.display().to_string(),
                split: manifest.split,
                chain: factory.describe(),
                outcome,
            },
        )?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_known_instants() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_utc(1_797_557_456), "2026-12-18T01:30:56Z");
    }

    #[test]
    fn guard_requires_nonempty_ack_for_held_out() {
        assert!(matches!(
            held_out_guard(Split::HeldOut, None),
            Err(ManifestError::HeldOutNotAcknowledged)
        ));
        assert!(matches!(
            held_out_guard(Split::HeldOut, Some("  ")),
            Err(ManifestError::EmptyAck)
        ));
        assert_eq!(
            held_out_guard(Split::HeldOut, Some(" release gate ")).unwrap(),
            Some("release gate".to_owned())
        );
        assert_eq!(held_out_guard(Split::Dev, None).unwrap(), None);
    }

    #[test]
    fn parses_manifest_and_rejects_bad_ones() {
        let m = Manifest::parse(
            r#"
            split = "held_out"
            [chain]
            processed = "gain:-6"
            [[stems]]
            name = "e"
            role = "enemy"
            wav = "e.wav"
            events = [{ start_s = 0.1, end_s = 0.2, class = "footstep", azimuth_deg = 90, distance_m = 15 }]
            [score]
            baseline = "input"
            "#,
        )
        .unwrap();
        assert_eq!(m.split, Split::HeldOut);
        assert_eq!(m.stems[0].role, StemRole::Enemy);
        assert_eq!(m.stems[0].events[0].distance_m, 15.0);
        assert!(m
            .factory()
            .unwrap()
            .describe()
            .contains("reference=gain:-6"));

        let base = "[chain]\nprocessed = \"identity\"\n";
        let stem =
            |n: &str| format!("[[stems]]\nname = \"{n}\"\nrole = \"self\"\nwav = \"x.wav\"\n");
        assert!(Manifest::parse(base).is_err(), "no stems");
        assert!(Manifest::parse(&format!("{base}{}{}", stem("a"), stem("a"))).is_err());
        assert!(Manifest::parse(&format!("{base}bogus = 1\n{}", stem("a"))).is_err());
        assert!(Manifest::parse(&format!("[chain]\nprocessed = \"eq:3\"\n{}", stem("a"))).is_err());
    }
}
