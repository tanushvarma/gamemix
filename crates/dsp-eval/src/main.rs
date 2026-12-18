use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use dsp_eval::manifest::{score_manifest, ScoreRun};
use dsp_eval::{process_file, ChainSpec};

/// Offline evaluation tool for gamemix DSP chains.
#[derive(Debug, Parser)]
#[command(name = "dsp-eval", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a chain over a 48 kHz stereo WAV and write a 32-bit float WAV.
    Process {
        /// Input WAV (48 kHz, 2 channels).
        #[arg(long = "in")]
        input: PathBuf,
        /// Output WAV path.
        #[arg(long = "out")]
        output: PathBuf,
        /// Comma-separated stages: identity | gain:<dB>.
        #[arg(long, default_value = "identity")]
        chain: ChainSpec,
    },
    /// Score a chain on labelled stems (plan R2/R3) and write a JSON report.
    ///
    /// Exit status: 0 = every gated check passed, 1 = error, 2 = scored but failed.
    Score {
        /// Manifest TOML (stems, labels, chain spec, score config).
        #[arg(long)]
        manifest: PathBuf,
        /// Report JSON path.
        #[arg(long = "out")]
        output: PathBuf,
        /// Required to evaluate a `split = "held_out"` manifest; the reason is logged.
        #[arg(long, value_name = "REASON")]
        held_out_ack: Option<String>,
        /// Evaluation log (JSON Lines). Default: evaluation-log.jsonl next to the manifest.
        #[arg(long, value_name = "PATH")]
        eval_log: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Process {
            input,
            output,
            chain,
        } => match process_file(&input, &output, &chain) {
            Ok(report) => {
                if let Some(warning) = report.latency_warning() {
                    eprintln!("warning: {warning}");
                }
                println!("frames={}", report.frames);
                println!("latency_samples={}", report.latency_samples);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Score {
            manifest,
            output,
            held_out_ack,
            eval_log,
        } => {
            let run = ScoreRun {
                manifest: &manifest,
                out: &output,
                held_out_ack: held_out_ack.as_deref(),
                eval_log: eval_log.as_deref(),
            };
            match score_manifest(&run) {
                Ok(report) => {
                    if let Some(w) =
                        dsp_eval::latency_warning(report.latency_samples, dsp_eval::SAMPLE_RATE)
                    {
                        eprintln!("warning: {w}");
                    }
                    let failed = report
                        .checks
                        .iter()
                        .filter(|c| c.status == dsp_eval::score::Status::Fail)
                        .count();
                    println!("pass={}", report.pass);
                    println!("checks={} failed={failed}", report.checks.len());
                    println!("report={}", output.display());
                    if report.pass {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(2)
                    }
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
