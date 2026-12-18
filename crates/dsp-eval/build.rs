//! Embeds the git commit the binary was built from as `DSP_EVAL_GIT_SHA` (plan R8: the
//! evaluation log records the code that produced a score, not whatever the caller's working
//! directory happens to be). `-dirty` is appended when the tree had uncommitted changes at
//! build time; `unknown` outside a git checkout.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    let workspace = manifest_dir.join("../..");

    // Rebuild when HEAD moves or any tracked source changes (dirty flag).
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        let dir = Path::new(&dir);
        println!("cargo:rerun-if-changed={}", dir.join("HEAD").display());
        println!("cargo:rerun-if-changed={}", dir.join("index").display());
    }
    if let Some(common) = git(&["rev-parse", "--git-common-dir"]) {
        let common = Path::new(&common);
        println!(
            "cargo:rerun-if-changed={}",
            common.join("packed-refs").display()
        );
        if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"]) {
            println!("cargo:rerun-if-changed={}", common.join(r).display());
        }
    }
    for p in ["crates", "Cargo.toml", "Cargo.lock", "docs", "scripts"] {
        println!("cargo:rerun-if-changed={}", workspace.join(p).display());
    }

    let sha = match git(&["rev-parse", "HEAD"]) {
        Some(sha) if !sha.is_empty() => match git(&["status", "--porcelain"]) {
            Some(s) if !s.is_empty() => format!("{sha}-dirty"),
            _ => sha,
        },
        _ => "unknown".to_owned(),
    };
    println!("cargo:rustc-env=DSP_EVAL_GIT_SHA={sha}");
}
