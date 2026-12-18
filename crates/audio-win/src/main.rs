//! `audio-win --selftest [--json out.json]`: probe the PC's audio setup and report.

use std::io::{self, Write as _};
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

    // Write the JSON before printing, so a closed stdout can never lose the file.
    let json_error = cli.json.as_ref().and_then(|path| {
        serde_json::to_string_pretty(&report)
            .map_err(|e| e.to_string())
            .and_then(|json| std::fs::write(path, json + "\n").map_err(|e| e.to_string()))
            .err()
            .map(|e| format!("could not write {}: {e}", path.display()))
    });

    let mut text = report.render_text();
    if let (Some(path), None) = (&cli.json, &json_error) {
        text.push_str(&format!("JSON report written to {}\n", path.display()));
    }
    if let Err(e) = print_stdout(&text) {
        eprintln!("error: could not print the report: {e}");
        return ExitCode::from(exit_code::ERROR);
    }

    if let Some(e) = json_error {
        eprintln!("error: {e}");
        return ExitCode::from(exit_code::ERROR);
    }
    ExitCode::from(report.summary.exit_code)
}

/// Print to stdout; a closed pipe (e.g. `| head`) is not an error, unlike `print!`'s panic.
fn print_stdout(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}
