use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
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
    }
}
