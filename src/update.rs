//! Commit identity, startup update check and `trine update`.

use std::path::PathBuf;
use std::time::Duration;

pub const COMMIT: &str = env!("TRINE_GIT_COMMIT");
pub const COMMIT_FULL: &str = env!("TRINE_GIT_COMMIT_FULL");
pub const COMMIT_DATE: &str = env!("TRINE_GIT_COMMIT_DATE");

const DEFAULT_REPO: &str = "nazar-ponomarenko-dots/trine";

fn repo() -> String {
    std::env::var("TRINE_REPO")
        .ok()
        .map(|value| value.trim().trim_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_REPO.to_string())
}

/// The startup check can be disabled with `TRINE_UPDATE_CHECK=0`.
pub fn enabled() -> bool {
    !matches!(
        std::env::var("TRINE_UPDATE_CHECK")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

fn parse_date(value: &str) -> Option<i64> {
    time::OffsetDateTime::parse(value.trim(), &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|date| date.unix_timestamp())
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn is_outdated(
    local_commit: &str,
    local_full: &str,
    local_date: &str,
    remote_sha: &str,
    remote_date: &str,
) -> bool {
    if local_commit == "unknown" || remote_sha.is_empty() {
        return false;
    }
    if short(remote_sha) == short(local_commit) {
        return false;
    }
    match (parse_date(local_date), parse_date(remote_date)) {
        (Some(local), Some(remote)) => remote > local,
        _ => {
            let local_full = if local_full.is_empty() || local_full == "unknown" {
                local_commit
            } else {
                local_full
            };
            !remote_sha.starts_with(local_full)
                && !local_full.starts_with(short(remote_sha).as_str())
        }
    }
}

struct RemoteCommit {
    sha: String,
    date: String,
}

async fn latest_main() -> Option<RemoteCommit> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .user_agent(format!("trine/{COMMIT}"))
        .build()
        .ok()?;
    let url = format!("https://api.github.com/repos/{}/commits/main", repo());
    let response = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value: serde_json::Value = response.json().await.ok()?;
    let sha = value.get("sha")?.as_str()?.to_string();
    let date = value
        .pointer("/commit/committer/date")
        .or_else(|| value.pointer("/commit/author/date"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Some(RemoteCommit { sha, date })
}

/// Returns a user-facing notice when the upstream `main` commit is newer.
pub async fn check_for_update() -> Option<String> {
    if COMMIT == "unknown" {
        return None;
    }
    let remote = latest_main().await?;
    if !is_outdated(COMMIT, COMMIT_FULL, COMMIT_DATE, &remote.sha, &remote.date) {
        return None;
    }
    Some(format!(
        "update available: {} (current {}) — run: trine update",
        short(&remote.sha),
        COMMIT
    ))
}

fn install_prefix() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin_dir) = exe.parent()
        && bin_dir.file_name().and_then(|name| name.to_str()) == Some("bin")
        && let Some(prefix) = bin_dir.parent()
    {
        return prefix.to_path_buf();
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".local")
}

/// `trine update`: fetch the installer and replace the current installation.
pub async fn run_update() -> Result<(), String> {
    let repo = repo();
    let url = std::env::var("TRINE_INSTALLER_URL")
        .unwrap_or_else(|_| format!("https://raw.githubusercontent.com/{repo}/main/install.sh"));
    println!("trine {} — updating from {repo} main", COMMIT);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(format!("trine/{COMMIT}"))
        .build()
        .map_err(|error| format!("http client: {error}"))?;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|error| format!("cannot download installer {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "installer download failed: HTTP {}",
            response.status()
        ));
    }
    let script = response
        .text()
        .await
        .map_err(|error| format!("cannot read installer: {error}"))?;
    let path = std::env::temp_dir().join(format!("trine-install-{}.sh", std::process::id()));
    std::fs::write(&path, script).map_err(|error| format!("cannot write installer: {error}"))?;
    let prefix = install_prefix();
    let status = tokio::process::Command::new("bash")
        .arg(&path)
        .arg("--prefix")
        .arg(&prefix)
        .status()
        .await
        .map_err(|error| format!("cannot start installer: {error}"));
    let _ = std::fs::remove_file(&path);
    let status = status?;
    if !status.success() {
        return Err(format!("installer exited with {status}"));
    }
    println!("trine updated in {}", prefix.join("bin").display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outdated_only_when_remote_is_newer() {
        let local_date = "2025-01-01T00:00:00Z";
        let newer = "2025-01-02T00:00:00Z";
        let older = "2024-12-31T00:00:00Z";
        assert!(is_outdated(
            "aaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            local_date,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            newer
        ));
        assert!(!is_outdated(
            "aaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            local_date,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            older
        ));
        assert!(!is_outdated(
            "aaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            local_date,
            "aaaaaaabbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            newer
        ));
    }

    #[test]
    fn short_hash_is_seven_chars() {
        assert_eq!(short("0123456789abcdef"), "0123456");
        assert_eq!(short("abc"), "abc");
    }
}
