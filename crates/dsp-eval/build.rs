//! Embeds the git commit the binary was built from as `DSP_EVAL_GIT_SHA` (plan R8: the
//! evaluation log records the code that produced a score, not whatever the caller's working
//! directory happens to be). `-dirty` is appended when `git status --porcelain` reports any
//! change at build time (tracked edits, staged changes or untracked files); `unknown`
//! outside a git checkout.
//!
//! Reliability: no finite `rerun-if-changed` set covers every way the tree can become dirty
//! (an untracked file anywhere, an edit outside the watched dirs, a checkout that leaves
//! mtimes alone). So the script watches a path that never exists, which makes cargo rerun
//! it on every build. Cost: the `git` calls plus an incremental recompile of `dsp-eval`
//! (lib, bin and its test binaries; ~0.7 s on a no-op `cargo test --no-run`). Its
//! dependencies, including `dsp-core`, stay fresh.

use std::path::PathBuf;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn main() {
    // Rerun on every build (see the module doc): cargo treats a missing path as changed.
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets it"));
    println!(
        "cargo:rerun-if-changed={}",
        out_dir.join("always-rerun.sentinel").display()
    );

    let sha = match git(&["rev-parse", "HEAD"]) {
        Some(sha) if !sha.is_empty() => match git(&["status", "--porcelain"]) {
            Some(s) if !s.is_empty() => format!("{sha}-dirty"),
            _ => sha,
        },
        _ => "unknown".to_owned(),
    };
    println!("cargo:rustc-env=DSP_EVAL_GIT_SHA={sha}");
}
