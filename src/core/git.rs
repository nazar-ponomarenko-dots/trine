use std::path::Path;
use std::process::Command;

fn git(workspace: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(workspace.to_str()?)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn add_history(workspace: &Path) -> Option<()> {
    if workspace.join(".trine").try_exists().ok() != Some(true) {
        return Some(());
    }
    git(workspace, &["add", "-f", "--", ".trine"]).map(|_| ())
}

fn git_commit(workspace: &Path, message: &str) -> Option<String> {
    if git(
        workspace,
        &[
            "-c",
            "user.name=trine",
            "-c",
            "user.email=trine@local",
            "commit",
            "-q",
            "-m",
            message,
        ],
    )
    .is_none()
    {
        git(workspace, &["rev-parse", "--verify", "HEAD"])?;
    }
    git(workspace, &["rev-parse", "--short", "HEAD"])
}

pub struct GitCheckpoints {
    stack: Vec<String>,
    enabled: bool,
}

impl Default for GitCheckpoints {
    fn default() -> Self {
        Self::new()
    }
}

impl GitCheckpoints {
    pub fn new() -> Self {
        Self {
            stack: Vec::new(),
            enabled: true,
        }
    }

    pub fn ensure_repo(&mut self, workspace: &Path) -> Option<String> {
        if workspace.join(".git").try_exists().ok() != Some(true) {
            git(workspace, &["init", "-q"])?;
        }
        if git(workspace, &["rev-parse", "--verify", "HEAD"]).is_none() {
            git(workspace, &["add", "-A"])?;
            add_history(workspace)?;
            git_commit(workspace, "trine: initial checkpoint")?;
        }
        self.stack.clear();
        self.enabled = true;
        git(workspace, &["rev-parse", "--short", "HEAD"])
    }

    pub fn snapshot_before_turn(&mut self, workspace: &Path, label: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        git(workspace, &["add", "-A"])?;
        add_history(workspace)?;
        if git(workspace, &["status", "--porcelain"])
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        {
            git_commit(
                workspace,
                &format!("trine: checkpoint before turn — {label}"),
            )?;
        }
        let hash = git(workspace, &["rev-parse", "--short", "HEAD"])?;
        self.stack.push(hash.clone());
        if self.stack.len() > 20 {
            self.stack.remove(0);
        }
        Some(hash)
    }

    pub fn commit_after_turn(&self, workspace: &Path, label: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        git(workspace, &["add", "-A"])?;
        add_history(workspace)?;
        if git(workspace, &["status", "--porcelain"])
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        {
            git_commit(workspace, &format!("trine: turn done — {label}"))
        } else {
            None
        }
    }

    pub fn rollback_last(&mut self, workspace: &Path) -> Option<String> {
        let hash = self.stack.pop()?;
        self.rollback_to(workspace, &hash)
    }

    /// Recent trine checkpoint commits: (short hash, subject), newest first.
    pub fn list(&self, workspace: &Path, limit: usize) -> Vec<(String, String)> {
        git(
            workspace,
            &[
                "log",
                &format!("-n {limit}"),
                "--format=%h%x1f%s",
                "--grep=^trine:",
            ],
        )
        .map(|out| {
            out.lines()
                .filter_map(|line| line.split_once('\x1f'))
                .map(|(hash, subject)| (hash.to_string(), subject.to_string()))
                .collect()
        })
        .unwrap_or_default()
    }

    pub fn rollback_all(&mut self, workspace: &Path) -> Option<String> {
        let hash = self.stack.first()?.clone();
        self.stack.clear();
        self.rollback_to(workspace, &hash)
    }

    fn rollback_to(&self, workspace: &Path, hash: &str) -> Option<String> {
        let trine = workspace.join(".trine");
        let backup = std::env::temp_dir().join(format!(
            "trine-rollback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos()
        ));
        let had_history = trine.try_exists().ok() == Some(true);
        if had_history {
            copy_dir(&trine, &backup).ok()?;
        }
        git(workspace, &["reset", "-q", "--hard", hash])?;
        git(workspace, &["clean", "-qfd"])?;
        if had_history {
            let _ = std::fs::remove_dir_all(&trine);
            copy_dir(&backup, &trine).ok()?;
            let _ = std::fs::remove_dir_all(&backup);
        }
        git(workspace, &["add", "-A"])?;
        add_history(workspace)?;
        git_commit(workspace, &format!("trine: rollback to {hash}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "trine-git-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn checkpoint_cycle_commits_and_rolls_back() {
        let ws = temp_workspace();
        std::fs::write(ws.join("code.txt"), "v1").unwrap();

        let mut ck = GitCheckpoints::new();
        let head = ck.ensure_repo(&ws).expect("repo ready");
        assert!(!head.is_empty(), "initial checkpoint made");

        let before = ck
            .snapshot_before_turn(&ws, "change code.txt")
            .expect("snapshot");
        std::fs::write(ws.join("code.txt"), "v2").unwrap();
        std::fs::write(ws.join("extra.txt"), "created by turn").unwrap();
        ck.commit_after_turn(&ws, "change code.txt")
            .expect("commit");
        assert_eq!(std::fs::read_to_string(ws.join("code.txt")).unwrap(), "v2");

        let log = ck.list(&ws, 10);
        assert!(
            log.iter().any(|(_, subject)| subject.contains("turn done")),
            "checkpoints listed: {log:?}"
        );

        let rolled = ck.rollback_last(&ws).expect("rollback");
        assert_eq!(rolled, before, "rollback returns to the pre-turn snapshot");
        assert_eq!(std::fs::read_to_string(ws.join("code.txt")).unwrap(), "v1");
        assert!(!ws.join("extra.txt").exists(), "turn leftovers cleaned");
        assert_eq!(head, before, "pre-turn snapshot is the initial HEAD");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn rollback_all_returns_to_first_checkpoint() {
        let ws = temp_workspace();
        std::fs::write(ws.join("code.txt"), "v1").unwrap();
        let mut ck = GitCheckpoints::new();
        let head = ck.ensure_repo(&ws).expect("repo ready");

        ck.snapshot_before_turn(&ws, "turn one").expect("snap1");
        std::fs::write(ws.join("code.txt"), "v2").unwrap();
        ck.commit_after_turn(&ws, "turn one");

        ck.snapshot_before_turn(&ws, "turn two").expect("snap2");
        std::fs::write(ws.join("code.txt"), "v3").unwrap();
        ck.commit_after_turn(&ws, "turn two");

        let reverted = ck.rollback_all(&ws).expect("revert all");
        assert_eq!(reverted, head, "back to the pre-session state");
        assert_eq!(std::fs::read_to_string(ws.join("code.txt")).unwrap(), "v1");
        assert!(
            ck.rollback_last(&ws).is_none(),
            "stack cleared — no further undo"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn session_history_survives_rollback() {
        let ws = temp_workspace();
        std::fs::write(ws.join("code.txt"), "seed").unwrap();
        let mut ck = GitCheckpoints::new();
        ck.ensure_repo(&ws).expect("repo ready");
        ck.snapshot_before_turn(&ws, "turn one").expect("snapshot");

        std::fs::create_dir_all(ws.join(".trine/sessions")).unwrap();
        std::fs::write(ws.join(".trine/sessions/s1.jsonl"), "{}\n").unwrap();
        ck.commit_after_turn(&ws, "turn one");

        ck.snapshot_before_turn(&ws, "turn two").expect("snapshot");
        std::fs::write(ws.join("code.txt"), "junk").unwrap();
        ck.rollback_last(&ws).expect("rollback");
        assert_eq!(
            std::fs::read_to_string(ws.join("code.txt")).unwrap(),
            "seed",
            "code change reverted"
        );
        assert!(
            ws.join(".trine/sessions/s1.jsonl").exists(),
            "session history survives rollback"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }
}
