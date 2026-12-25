//! Embeds the git commit (short and full hash) and commit date into the binary.
//!
//! Source archives from GitHub have no `.git`; the installer passes
//! `TRINE_GIT_COMMIT*` environment variables so such builds still carry a
//! usable commit identity.

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=TRINE_GIT_COMMIT");
    println!("cargo:rerun-if-env-changed=TRINE_GIT_COMMIT_FULL");
    println!("cargo:rerun-if-env-changed=TRINE_GIT_COMMIT_DATE");

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let git_dir = Path::new(&manifest_dir).join(".git");
    if git_dir.exists() {
        println!("cargo:rerun-if-changed=.git/HEAD");
        if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD"))
            && let Some(reference) = head.trim().strip_prefix("ref: ")
        {
            if git_dir.join(reference).exists() {
                println!("cargo:rerun-if-changed=.git/{reference}");
            }
            if git_dir.join("packed-refs").exists() {
                println!("cargo:rerun-if-changed=.git/packed-refs");
            }
        }
    }

    let full = env_value("TRINE_GIT_COMMIT_FULL")
        .or_else(|| git(&["rev-parse", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_string());
    let short = env_value("TRINE_GIT_COMMIT")
        .or_else(|| git(&["rev-parse", "--short=7", "HEAD"]))
        .unwrap_or_else(|| full.chars().take(7).collect::<String>());
    let date = env_value("TRINE_GIT_COMMIT_DATE")
        .or_else(|| git(&["show", "-s", "--format=%cI", "HEAD"]))
        .unwrap_or_default();

    println!("cargo:rustc-env=TRINE_GIT_COMMIT={short}");
    println!("cargo:rustc-env=TRINE_GIT_COMMIT_FULL={full}");
    println!("cargo:rustc-env=TRINE_GIT_COMMIT_DATE={date}");
}
