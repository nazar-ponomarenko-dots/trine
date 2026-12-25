use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::config::data_dir;

/// Max checkpoints kept in the undo stack (older ones are dropped).
const STACK_LIMIT: usize = 20;

/// Checkpoint git commands must never freeze the agent/CLI on a huge or
/// pathological workspace. Kill the child if it exceeds this budget.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Run a git command with a hard timeout while draining stdout/stderr
/// concurrently so a chatty command cannot block on a full pipe.
fn run_git(mut command: Command) -> Option<(bool, String)> {
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = stdout {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    });
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let _ = stderr_reader.join();
    let status = status?;
    Some((status.success(), String::from_utf8_lossy(&stdout).into_owned()))
}

fn git_init(store: &Path) -> Option<()> {
    let mut command = Command::new("git");
    command
        .args(["init", "-q", "--bare"])
        .arg(store);
    run_git(command)?.0.then_some(())
}

fn git(git_dir: &Path, work_tree: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    command
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work_tree.display()))
        .args(args);
    let result = run_git(command);
    if result.is_none() {
        // A killed/failed index operation may leave our private store's lock.
        let _ = std::fs::remove_file(git_dir.join("index.lock"));
        return None;
    }
    let (success, stdout) = result?;
    if !success {
        return None;
    }
    Some(stdout.trim().to_string())
}

/// Root directories, the user's home, and ancestors of home are far too broad
/// to snapshot with `git add -A` (a home directory can contain gigabytes and
/// hundreds of thousands of files). Checkpoints are meant for project
/// workspaces, so silently disable them for these roots.
fn is_broad_workspace(workspace: &Path) -> bool {
    let canonical = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    if canonical.parent().is_none() {
        return true;
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return false;
    };
    let home = home.canonicalize().unwrap_or(home);
    home.starts_with(&canonical)
}

/// Upper bounds for a checkpoint store. The size estimate is conservative
/// (logical bytes of tracked files); git blobs are usually a bit smaller.
const MAX_CHECKPOINT_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_CHECKPOINT_FILES: usize = 100_000;

#[cfg_attr(not(test), allow(dead_code))]
struct WorkspaceEstimate {
    files: usize,
    bytes: u64,
    allowed: bool,
}

/// Walk the files git would stage, honoring `.gitignore` and skipping trine's
/// own state, and stop as soon as either budget is exceeded. That keeps the
/// preflight check fast even for enormous trees.
fn estimate_workspace(workspace: &Path, max_files: usize, max_bytes: u64) -> WorkspaceEstimate {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut builder = ignore::WalkBuilder::new(workspace);
    builder
        .hidden(false)
        .ignore(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(false)
        .parents(false)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            name != ".git" && name != ".trine"
        });
    for entry in builder.build().flatten() {
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        files = files.saturating_add(1);
        if let Ok(meta) = entry.metadata() {
            bytes = bytes.saturating_add(meta.len());
        }
        if files > max_files || bytes > max_bytes {
            return WorkspaceEstimate {
                files,
                bytes,
                allowed: false,
            };
        }
    }
    WorkspaceEstimate {
        files,
        bytes,
        allowed: true,
    }
}

fn checkpoint_budget_ok(workspace: &Path) -> bool {
    estimate_workspace(workspace, MAX_CHECKPOINT_FILES, MAX_CHECKPOINT_BYTES).allowed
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
    /// Heads discarded by `/undo`, newest last, so `/redo` can re-apply them.
    redo: Vec<String>,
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
            redo: Vec::new(),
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
        if is_broad_workspace(workspace) || !checkpoint_budget_ok(workspace) {
            self.enabled = false;
            return None;
        }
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
        self.redo.clear();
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
        // New work invalidates any forward history, like an editor's redo.
        self.redo.clear();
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
        let current = self.current_head(workspace);
        let restored = self.rollback_to(workspace, &hash)?;
        if let Some(current) = current
            && current != hash
        {
            self.redo.push(current);
        }
        Some(restored)
    }

    /// Re-apply the head discarded by the most recent rollback. Undo pushes
    /// the restored head back onto the stack, so undo/redo alternate cleanly.
    pub fn redo_last(&mut self, workspace: &Path) -> Option<String> {
        let hash = self.redo.pop()?;
        let current = self.current_head(workspace);
        let restored = self.rollback_to(workspace, &hash)?;
        if let Some(current) = current
            && current != hash
        {
            self.stack.push(current);
        }
        Some(restored)
    }

    pub fn redo_available(&self) -> bool {
        !self.redo.is_empty()
    }

    fn current_head(&self, workspace: &Path) -> Option<String> {
        let store = self.store.as_deref()?;
        git(store, workspace, &["rev-parse", "--short", "HEAD"])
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
        let current = self.current_head(workspace);
        self.stack.clear();
        let restored = self.rollback_to(workspace, &hash)?;
        if let Some(current) = current
            && current != hash
        {
            self.redo.push(current);
        }
        Some(restored)
    }

    fn rollback_to(&self, workspace: &Path, hash: &str) -> Option<String> {
        let store = self.store.as_deref()?;
        git(store, workspace, &["reset", "-q", "--hard", hash])?;
        git(store, workspace, &["clean", "-qfd"])?;
        Some(hash.to_string())
    }
}

/// True when a `.gitignore` line already ignores the `.trine` directory.
fn ignores_trine(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
        return false;
    }
    let line = line.trim_start_matches('/');
    let line = line.strip_prefix("**/").unwrap_or(line);
    let line = line.trim_end_matches('/').trim_end_matches("/*");
    line == ".trine"
}

/// Nearest directory at or above `start` that holds a `.git` entry.
fn repo_root(start: &Path) -> Option<PathBuf> {
    let mut dir = std::fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Keep trine's runtime data out of git: when the workspace lives in a git
/// repository (even a subdirectory of it), make sure `.trine/` is listed in
/// the repository root `.gitignore`.
/// Returns the file that was written, or `None` when nothing changed.
pub fn ensure_trine_ignored(workspace: &Path) -> Option<PathBuf> {
    let root = repo_root(workspace)?;
    let path = root.join(".gitignore");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing.lines().any(ignores_trine) {
        return None;
    }
    let mut next = existing;
    if !next.is_empty() {
        if !next.ends_with('\n') {
            next.push('\n');
        }
        next.push('\n');
    }
    next.push_str("# trine runtime data\n.trine/\n");
    std::fs::write(&path, next).ok()?;
    Some(path)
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
    fn trine_dir_is_added_to_gitignore_only_in_a_repo() {
        let temp = TempWorkspace::new("ignore");
        let plain = temp.dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(ensure_trine_ignored(&plain).is_none(), "no git, no file");
        assert!(!plain.join(".gitignore").exists());

        let repo = temp.dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".gitignore"), "target/\nnode_modules").unwrap();
        let written = ensure_trine_ignored(&repo).expect("gitignore updated");
        assert_eq!(written, repo.join(".gitignore"));
        let text = std::fs::read_to_string(repo.join(".gitignore")).unwrap();
        assert!(text.contains(".trine/"));
        assert!(
            text.contains("node_modules\n"),
            "missing trailing newline fixed"
        );

        // A workspace inside the repo writes to the repo root .gitignore.
        let nested = repo.join("crates/app");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        assert_eq!(
            ensure_trine_ignored(&nested),
            Some(repo.join(".gitignore")),
            "nested workspace updates the repo root"
        );

        // Second call is a no-op; an existing variant of the pattern counts.
        assert!(ensure_trine_ignored(&repo).is_none());
        for pattern in [".trine", "/.trine/", "**/.trine/*"] {
            assert!(ignores_trine(pattern), "{pattern} should count");
        }
        assert!(!ignores_trine("!.trine/"));
        assert!(!ignores_trine("# .trine/"));
        assert!(!ignores_trine(".trine-old/"));
    }

    #[test]
    fn broad_workspace_skips_checkpointing() {
        let mut ck = GitCheckpoints::new();
        assert!(ck.ensure_repo(Path::new("/")).is_none());
        assert!(!ck.enabled, "root workspace should disable checkpoints");
    }

    #[test]
    fn workspace_estimate_enforces_file_and_size_budgets() {
        let temp = TempWorkspace::new("estimate");
        let ws = temp.dir.join("ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(ws.join(".trine")).unwrap();
        std::fs::write(ws.join("a.txt"), "12345").unwrap();
        std::fs::write(ws.join("b.txt"), "12345").unwrap();
        std::fs::write(ws.join(".git/ignored-by-skip"), "x").unwrap();
        std::fs::write(ws.join(".trine/state"), "x").unwrap();
        std::fs::write(ws.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(ws.join("ignored.txt"), "x".repeat(1000)).unwrap();

        let ok = estimate_workspace(&ws, 10, 1024);
        assert!(ok.allowed);
        assert_eq!(ok.files, 3, "only git-relevant files are counted");
        assert_eq!(ok.bytes, 22, ".gitignore + two files; ignored/big state excluded");

        assert!(!estimate_workspace(&ws, 2, 1024).allowed);
        assert!(!estimate_workspace(&ws, 10, 14).allowed);
    }

    #[test]
    fn checkpoint_cycle_leaves_user_repo_alone() {
        let temp = TempWorkspace::new("cycle");
        let ws = temp.dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("code.txt"), "v1").unwrap();
        // A user repository that must stay untouched.
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&ws)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );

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
    fn undo_then_redo_restores_the_turn() {
        let temp = TempWorkspace::new("redo");
        let ws = temp.dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("code.txt"), "v1").unwrap();
        let mut ck = temp.checkpoints();
        ck.ensure_repo(&ws).expect("repo ready");

        ck.snapshot_before_turn(&ws, "turn one").expect("snapshot");
        std::fs::write(ws.join("code.txt"), "v2").unwrap();
        ck.commit_after_turn(&ws, "turn one").expect("commit");

        ck.rollback_last(&ws).expect("undo");
        assert_eq!(std::fs::read_to_string(ws.join("code.txt")).unwrap(), "v1");
        assert!(ck.redo_available(), "undo leaves a forward entry");

        ck.redo_last(&ws).expect("redo");
        assert_eq!(
            std::fs::read_to_string(ws.join("code.txt")).unwrap(),
            "v2",
            "redo re-applies the turn"
        );
        assert!(!ck.redo_available(), "redo consumed the forward entry");

        // Undo works again after a redo, alternating cleanly.
        ck.rollback_last(&ws).expect("undo again");
        assert_eq!(std::fs::read_to_string(ws.join("code.txt")).unwrap(), "v1");
    }

    #[test]
    fn a_new_turn_clears_redo() {
        let temp = TempWorkspace::new("redo-clear");
        let ws = temp.dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("code.txt"), "v1").unwrap();
        let mut ck = temp.checkpoints();
        ck.ensure_repo(&ws).expect("repo ready");

        ck.snapshot_before_turn(&ws, "turn one").expect("snapshot");
        std::fs::write(ws.join("code.txt"), "v2").unwrap();
        ck.commit_after_turn(&ws, "turn one");
        ck.rollback_last(&ws).expect("undo");
        assert!(ck.redo_available());

        ck.snapshot_before_turn(&ws, "turn two").expect("snapshot");
        assert!(!ck.redo_available(), "new work invalidates redo");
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
