//! `dsp-eval score` manifests and the frozen-test-set guard (plan R8).
//!
//! ```toml
//! split = "dev"                 # required: "dev" | "held_out"
//!
//! [chain]
//! processed = "gain:-6"         # same syntax as `dsp-eval process --chain`
//! reference = "gain:-6"         # self-attenuator disabled; defaults to `processed`
//!
//! [[stems]]
//! name = "me"
//! role = "self"                 # self | enemy | ambient | voip
//! wav = "me.wav"                # relative to the manifest, no `..`; 48 kHz stereo
//! events = [
//!   { start_s = 0.5, end_s = 0.7, class = "gunshot" },
//! ]
//!
//! [score]                       # optional ScoreConfig overrides
//! baseline = "reference"
//! ```
//!
//! # Frozen-test-set guard
//!
//! A `held_out` manifest is scored only with `--held-out-ack <reason>`. Every acknowledged run
//! appends two JSON lines to `evaluation-log.jsonl` next to the manifest (always; `--eval-log`
//! only adds a second copy): an `intent` line *before* any stem is read or any report is
//! written, and a `result` line afterwards. Both carry the build's git SHA (embedded at
//! compile time), the manifest content hash, the effective score-config/threshold hashes and
//! every stem file's hash. Stem paths must be relative without `..`, and a `dev` manifest
//! whose stems resolve under a directory containing a `HELD_OUT` marker file is refused.
//!
//! The guard prevents accidents and casual misuse (scoring the test set without noticing,
//! tuning against it unlogged). It is not a security boundary: anyone who can edit the
//! manifest, the log or this code locally can defeat it.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::attribution::{ChainFactory, ChainVariant, Stereo};
use crate::score::{EventLabel, ScoreConfig, Stem, StemRole};
use crate::{read_stereo_wav, ChainSpec, EvalError};
use dsp_core::Chain;

/// Which data split a manifest evaluates. Mandatory in every manifest (no default), so a
/// held-out manifest cannot lose its guard by omission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    /// Development data: no ack needed (refused if a stem lies under a `HELD_OUT` marker).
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
    /// Data split (required).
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
    /// A `dev` manifest points at stems inside a held-out directory.
    #[error(
        "stem {stem:?} resolves under {marker_dir}, which contains a HELD_OUT marker; mark the manifest split = \"held_out\""
    )]
    HeldOutMarker {
        /// Offending stem name.
        stem: String,
        /// Directory holding the `HELD_OUT` marker.
        marker_dir: PathBuf,
    },
}

/// Name of the marker file that flags a directory tree as held-out data.
pub const HELD_OUT_MARKER: &str = "HELD_OUT";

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
        for e in &m.stems {
            let escapes = e.wav.components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            });
            if escapes || e.wav.as_os_str().is_empty() {
                return Err(ManifestError::Invalid(format!(
                    "stem {:?}: wav path {} must be relative to the manifest without `..`",
                    e.name,
                    e.wav.display()
                )));
            }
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

/// Phase of an evaluation-log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogPhase {
    /// Written before any stem is read or any report written.
    Intent,
    /// Written after scoring (or after scoring failed).
    Result,
}

/// SHA-256 of one stem file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StemHash {
    /// Stem name.
    pub name: String,
    /// Path as written in the manifest.
    pub wav: PathBuf,
    /// Hex SHA-256 of the file bytes.
    pub sha256: String,
}

/// One line of the evaluation log (JSON Lines). Each acknowledged run writes an
/// [`LogPhase::Intent`] line and then a [`LogPhase::Result`] line with the same `run_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalLogEntry {
    /// Correlates the intent and result lines of one run.
    pub run_id: String,
    /// Intent or result.
    pub phase: LogPhase,
    /// UTC time, RFC 3339.
    pub timestamp: String,
    /// Git commit the `dsp-eval` binary was built from (`-dirty` if the tree had uncommitted
    /// changes at build time; `unknown` outside a checkout). See [`BUILD_GIT_SHA`].
    pub git_sha: String,
    /// The `--held-out-ack` reason.
    pub reason: String,
    /// Manifest path as given.
    pub manifest: String,
    /// Hex SHA-256 of the manifest file bytes.
    pub manifest_sha256: String,
    /// Hex SHA-256 of the effective thresholds (canonical JSON).
    pub thresholds_sha256: String,
    /// Hex SHA-256 of the full effective score config (canonical JSON).
    pub score_config_sha256: String,
    /// Every stem file's hash, in manifest order.
    pub stems: Vec<StemHash>,
    /// Split evaluated.
    pub split: Split,
    /// Chain description.
    pub chain: String,
    /// Result lines only: `pass`, `fail`, or `error: <message>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// Append `entry` as one JSON line to `path` (created if missing) and fsync.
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

/// Git commit this crate was built from, embedded by `build.rs` (`-dirty` / `unknown` as in
/// [`EvalLogEntry::git_sha`]). Independent of the caller's working directory.
pub const BUILD_GIT_SHA: &str = env!("DSP_EVAL_GIT_SHA");

/// Hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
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
    /// Extra copy of the evaluation log. The canonical `evaluation-log.jsonl` next to the
    /// manifest is always written; this never replaces it.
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

/// Canonical evaluation log for a manifest: `evaluation-log.jsonl` in its directory.
pub fn canonical_eval_log(manifest: &Path) -> PathBuf {
    manifest
        .parent()
        .unwrap_or(Path::new("."))
        .join("evaluation-log.jsonl")
}

/// Refuse a `dev` manifest any of whose stems resolves (symlinks followed) under a
/// directory containing a [`HELD_OUT_MARKER`] file.
pub fn check_held_out_markers(manifest: &Manifest, base_dir: &Path) -> Result<(), ManifestError> {
    if manifest.split != Split::Dev {
        return Ok(());
    }
    for e in &manifest.stems {
        let path = base_dir.join(&e.wav);
        let resolved = std::fs::canonicalize(&path).map_err(|source| ManifestError::Io {
            path: path.clone(),
            source,
        })?;
        if let Some(dir) = resolved
            .ancestors()
            .skip(1)
            .find(|d| d.join(HELD_OUT_MARKER).exists())
        {
            return Err(ManifestError::HeldOutMarker {
                stem: e.name.clone(),
                marker_dir: dir.to_owned(),
            });
        }
    }
    Ok(())
}

fn hash_json<T: Serialize>(v: &T) -> String {
    sha256_hex(&serde_json::to_vec(v).expect("config serialises"))
}

/// Load, guard, score and write the report.
///
/// Order for an acknowledged run (held-out, or dev with `--held-out-ack`): guard -> hash
/// manifest/config/stems -> append the intent line to the canonical log (and the optional
/// copy) -> read stems, score, write the report -> append the result line, whatever the
/// outcome. A failure to write the intent line aborts before any scoring.
pub fn score_manifest(run: &ScoreRun<'_>) -> Result<crate::score::Report, ScoreRunError> {
    let io = |path: &Path| {
        let path = path.to_owned();
        move |source| ManifestError::Io { path, source }
    };
    let manifest_bytes = std::fs::read(run.manifest).map_err(io(run.manifest))?;
    let manifest = Manifest::load(run.manifest)?;
    let base_dir = run.manifest.parent().unwrap_or(Path::new("."));
    check_held_out_markers(&manifest, base_dir)?;
    let reason = held_out_guard(manifest.split, run.held_out_ack)?;
    let factory = manifest.factory()?;

    let score = || -> Result<crate::score::Report, ScoreRunError> {
        let stems = manifest.load_stems(base_dir)?;
        let report = crate::score::score(&stems, &factory, &manifest.score)?;
        let json = serde_json::to_string_pretty(&report).expect("report serialises");
        std::fs::write(run.out, json + "\n").map_err(io(run.out))?;
        Ok(report)
    };

    let Some(reason) = reason else {
        return score();
    };

    let mut logs = vec![canonical_eval_log(run.manifest)];
    if let Some(extra) = run.eval_log {
        let same = match (
            std::fs::canonicalize(&logs[0]),
            std::fs::canonicalize(extra),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => extra == logs[0],
        };
        if !same {
            logs.push(extra.to_owned());
        }
    }
    let mut stems = Vec::with_capacity(manifest.stems.len());
    for e in &manifest.stems {
        let path = base_dir.join(&e.wav);
        stems.push(StemHash {
            name: e.name.clone(),
            wav: e.wav.clone(),
            sha256: sha256_hex(&std::fs::read(&path).map_err(io(&path))?),
        });
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut entry = EvalLogEntry {
        run_id: format!("{nanos:x}-{:x}", std::process::id()),
        phase: LogPhase::Intent,
        timestamp: now_rfc3339(),
        git_sha: BUILD_GIT_SHA.to_owned(),
        reason,
        manifest: run.manifest.display().to_string(),
        manifest_sha256: sha256_hex(&manifest_bytes),
        thresholds_sha256: hash_json(&manifest.score.thresholds),
        score_config_sha256: hash_json(&manifest.score),
        stems,
        split: manifest.split,
        chain: factory.describe(),
        outcome: None,
    };
    for log in &logs {
        append_eval_log(log, &entry)?;
    }

    let result = score();

    entry.phase = LogPhase::Result;
    entry.timestamp = now_rfc3339();
    entry.outcome = Some(match &result {
        Ok(r) if r.pass => "pass".to_owned(),
        Ok(_) => "fail".to_owned(),
        Err(e) => format!("error: {e}"),
    });
    for log in &logs {
        append_eval_log(log, &entry)?;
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

        let base = "split = \"dev\"\n[chain]\nprocessed = \"identity\"\n";
        let stem =
            |n: &str| format!("[[stems]]\nname = \"{n}\"\nrole = \"self\"\nwav = \"x.wav\"\n");
        assert!(Manifest::parse(base).is_err(), "no stems");
        assert!(Manifest::parse(&format!("{base}{}{}", stem("a"), stem("a"))).is_err());
        assert!(Manifest::parse(&format!("{base}bogus = 1\n{}", stem("a"))).is_err());
        assert!(Manifest::parse(&format!(
            "split = \"dev\"\n[chain]\nprocessed = \"eq:3\"\n{}",
            stem("a")
        ))
        .is_err());
        // `split` is mandatory: omitting it must not silently default to dev.
        let no_split = format!("[chain]\nprocessed = \"identity\"\n{}", stem("a"));
        assert!(Manifest::parse(&no_split).is_err());
        assert!(Manifest::parse(&format!("{base}{}", stem("a"))).is_ok());
    }

    #[test]
    fn rejects_absolute_and_parent_stem_paths() {
        let m = |wav: &str| {
            Manifest::parse(&format!(
                "split = \"dev\"\n[chain]\nprocessed = \"identity\"\n[[stems]]\nname = \"a\"\nrole = \"self\"\nwav = \"{wav}\"\n"
            ))
        };
        assert!(m("a.wav").is_ok());
        assert!(m("./sub/a.wav").is_ok());
        for bad in ["/abs/a.wav", "../a.wav", "sub/../../a.wav", ""] {
            assert!(
                matches!(m(bad), Err(ManifestError::Invalid(_))),
                "{bad:?} accepted"
            );
        }
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(BUILD_GIT_SHA == "unknown" || BUILD_GIT_SHA.len() >= 40);
    }
}
