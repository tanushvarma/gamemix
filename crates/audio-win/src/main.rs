//! `audio-win --selftest [--json out.json]`: probe the PC's audio setup and report.

use std::path::PathBuf;
use std::process::ExitCode;

use audio_win::report::exit_code;
use clap::Parser;

/// gamemix audio device diagnostics.
#[derive(Debug, Parser)]
#[command(name = "audio-win", version)]
struct Cli {
    /// Probe OS build, audio endpoints, VB-CABLE, formats, periods and MMCSS, then print a report.
    #[arg(long)]
    selftest: bool,
    /// Also write the report as JSON to this path.
    #[arg(long, value_name = "PATH", requires = "selftest")]
    json: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return ExitCode::from(if e.use_stderr() { exit_code::USAGE } else { 0 });
        }
    };
    if !cli.selftest {
        eprintln!("nothing to do; run `audio-win --selftest [--json out.json]` (see --help)");
        return ExitCode::from(exit_code::USAGE);
    }

    let report = audio_win::selftest::run();
    print!("{}", report.render_text());

    if let Some(path) = &cli.json {
        let written = serde_json::to_string_pretty(&report)
            .map_err(|e| e.to_string())
            .and_then(|json| std::fs::write(path, json + "\n").map_err(|e| e.to_string()));
        match written {
            Ok(()) => println!("JSON report written to {}", path.display()),
            Err(e) => {
                eprintln!("error: could not write {}: {e}", path.display());
                return ExitCode::from(exit_code::ERROR);
            }
        }
    }
    ExitCode::from(report.summary.exit_code)
}
