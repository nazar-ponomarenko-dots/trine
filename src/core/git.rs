use std::path::{Path, PathBuf};
use std::process::Command;

use crate::core::config::data_dir;

/// Max checkpoints kept in the undo stack (older ones are dropped).
const STACK_LIMIT: usize = 20;

fn git_init(store: &Path) -> Option<()> {
    let out = Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(store)
        .output()
        .ok()?;
    out.status.success().then_some(())
}
fn git(git_dir: &Path, work_tree: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work_tree.display()))
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_commit(git_dir: &Path, work_tree: &Path, message: &str) -> Option<String> {
    if git(
        git_dir,
        work_tree,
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
        git(git_dir, work_tree, &["rev-parse", "--verify", "HEAD"])?;
    }
    git(git_dir, work_tree, &["rev-parse", "--short", "HEAD"])
}

fn has_changes(git_dir: &Path, work_tree: &Path) -> bool {
    git(git_dir, work_tree, &["status", "--porcelain"])
        .map(|status| !status.is_empty())
        .unwrap_or(false)
}

/// Stable per-workspace folder name derived from the canonical path.
fn workspace_key(workspace: &Path) -> String {
    let canonical = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let bytes = canonical.to_string_lossy();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Turn checkpoints kept outside the user's repository: a private bare git
/// store under the trine data dir, with the workspace as its work tree. The
/// user's own `.git`, HEAD and index are never touched, so agent turns leave
/// no commits in their history.
pub struct GitCheckpoints {
    stack: Vec<String>,
    enabled: bool,
    store: Option<PathBuf>,
    #[cfg(test)]
    store_root: Option<PathBuf>,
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
            store: None,
            #[cfg(test)]
            store_root: None,
        }
    }

    /// Tests point the shadow store at a temp dir instead of the data dir.
    #[cfg(test)]
    fn with_store_root(mut self, root: PathBuf) -> Self {
        self.store_root = Some(root);
        self
    }

    pub fn ensure_repo(&mut self, workspace: &Path) -> Option<String> {
        #[cfg(test)]
        let root = self.store_root.clone().unwrap_or_else(data_dir);
        #[cfg(not(test))]
        let root = data_dir();
        let store = root.join("checkpoints").join(workspace_key(workspace));
        if !store.join("HEAD").try_exists().ok()? {
            std::fs::create_dir_all(&store).ok()?;
            git_init(&store)?;
            // Keep trine's own state (sessions, memory, logs) out of snapshots.
            let exclude = store.join("info").join("exclude");
            let _ = std::fs::create_dir_all(exclude.parent()?);
            let _ = std::fs::write(&exclude, ".trine/\n");
        }
        if !store.join("HEAD").try_exists().ok()? {
            return None;
        }
        self.store = Some(store);
        self.stack.clear();
        self.enabled = true;
        let store = self.store.as_deref()?;
        if git(store, workspace, &["rev-parse", "--verify", "HEAD"]).is_none() {
            git(store, workspace, &["add", "-A"])?;
            git_commit(store, workspace, "trine: initial checkpoint")?;
        }
        git(store, workspace, &["rev-parse", "--short", "HEAD"])
    }

    pub fn snapshot_before_turn(&mut self, workspace: &Path, label: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let store = self.store.as_deref()?.to_path_buf();
        git(&store, workspace, &["add", "-A"])?;
        if has_changes(&store, workspace) {
            git_commit(
                &store,
                workspace,
                &format!("trine: checkpoint before turn — {label}"),
            )?;
        }
        let hash = git(&store, workspace, &["rev-parse", "--short", "HEAD"])?;
        self.stack.push(hash.clone());
        if self.stack.len() > STACK_LIMIT {
            self.stack.remove(0);
        }
        Some(hash)
    }

    pub fn commit_after_turn(&self, workspace: &Path, label: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let store = self.store.as_deref()?;
        git(store, workspace, &["add", "-A"])?;
        if has_changes(store, workspace) {
            git_commit(store, workspace, &format!("trine: turn done — {label}"))
        } else {
            None
        }
    }

    pub fn rollback_last(&mut self, workspace: &Path) -> Option<String> {
        let hash = self.stack.pop()?;
        self.rollback_to(workspace, &hash)
    }

    /// Recent trine checkpoint commits in this workspace's store: (short hash,
    /// subject), newest first.
    pub fn list(&self, _workspace: &Path, limit: usize) -> Vec<(String, String)> {
        let Some(store) = self.store.as_deref() else {
            return Vec::new();
        };
        let work_tree = _workspace;
        git(
            store,
            work_tree,
            &["log", &format!("-n {limit}"), "--format=%h%x1f%s"],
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
        let store = self.store.as_deref()?;
        git(store, workspace, &["reset", "-q", "--hard", hash])?;
        git(store, workspace, &["clean", "-qfd"])?;
        Some(hash.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempWorkspace {
        dir: PathBuf,
    }

    impl TempWorkspace {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "trine-git-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn checkpoints(&self) -> GitCheckpoints {
            GitCheckpoints::new().with_store_root(self.dir.join("data"))
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn checkpoint_cycle_leaves_user_repo_alone() {
        let temp = TempWorkspace::new("cycle");
        let ws = temp.dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("code.txt"), "v1").unwrap();
        // A user repository that must stay untouched.
        assert!(Command::new("git").arg("-C").arg(&ws).args(["init", "-q"]).status().unwrap().success());

        let mut ck = temp.checkpoints();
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

        // The user's repository saw none of it.
        let user_log = Command::new("git")
            .arg("-C")
            .arg(&ws)
            .args(["log", "--oneline"])
            .output()
            .unwrap();
        assert!(
            !user_log.status.success() || user_log.stdout.is_empty(),
            "no commits in the user repository: {}",
            String::from_utf8_lossy(&user_log.stdout)
        );
        let stored = temp.dir.join("data/checkpoints").join(workspace_key(&ws));
        assert!(stored.exists(), "shadow store lives in the data dir");
    }

    #[test]
    fn rollback_all_returns_to_first_checkpoint() {
        let temp = TempWorkspace::new("all");
        let ws = temp.dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("code.txt"), "v1").unwrap();
        let mut ck = temp.checkpoints();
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
    }

    #[test]
    fn session_history_survives_rollback() {
        let temp = TempWorkspace::new("session");
        let ws = temp.dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("code.txt"), "seed").unwrap();
        let mut ck = temp.checkpoints();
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
    }
}
