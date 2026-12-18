use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::io::AsyncBufReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{Instant as TokioInstant, timeout};

pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_HARD_TIMEOUT: Duration = Duration::from_secs(180);
pub const SPILL_THRESHOLD_BYTES: usize = 12 * 1024;
pub const SPILL_FIRST_LINES: usize = 30;
pub const SPILL_LAST_LINES: usize = 80;
const KILL_GRACE: Duration = Duration::from_millis(1000);

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("command timed out after {duration:?}")]
    TimedOut { duration: Duration },
    #[error("failed to spawn bash: {source}")]
    Spawn { source: std::io::Error },
    #[error("failed to reap bash process: {source}")]
    Wait { source: std::io::Error },
    #[error("failed to write artifact {}: {source}", path.display())]
    Artifact {
        path: PathBuf,
        source: std::io::Error,
    },
}

#[derive(Debug, Clone)]
pub struct ExecOptions {
    pub idle_timeout: Duration,
    pub hard_timeout: Duration,
    pub artifact_dir: PathBuf,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            hard_timeout: DEFAULT_HARD_TIMEOUT,
            artifact_dir: PathBuf::from(".trine/artifacts"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub artifact_path: Option<String>,
}

impl ExecOutput {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "command": self.command,
            "exit_code": self.exit_code,
            "timed_out": self.timed_out,
            "duration_ms": self.duration_ms,
            "stdout": self.stdout,
            "stderr": self.stderr,
            "artifact_path": self.artifact_path,
        })
    }
}

pub struct ProcessGroupGuard {
    pgid: Option<i32>,
}

impl ProcessGroupGuard {
    pub fn new(pgid: i32) -> Self {
        Self { pgid: Some(pgid) }
    }

    pub fn signal(&mut self, sig: i32) {
        if let Some(pgid) = self.pgid {
            unsafe {
                libc::kill(-pgid, sig);
            }
        }
    }

    pub fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

pub fn strip_ansi(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            // CSI: parameter bytes 0x30-0x3F, intermediates 0x20-0x2F,
            // then exactly one final byte 0x40-0x7E.
            let mut j = i + 2;
            while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
                j += 1;
            }
            while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            i = j;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn spawn_line_reader<R>(stream: R) -> (mpsc::UnboundedReceiver<String>, tokio::task::JoinHandle<()>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    let handle = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(stream);
        let mut buf: Vec<u8> = Vec::new();
        while let Ok(n) = reader.read_until(b'\n', &mut buf).await {
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&buf).to_string();
            buf.clear();
            let line = strip_ansi(&line).trim_end_matches(['\r', '\n']).to_string();
            if !line.is_empty() && tx.send(line).is_err() {
                break;
            }
        }
    });
    (rx, handle)
}

fn group_is_empty(pgid: i32) -> bool {
    if unsafe { libc::kill(-pgid, 0) } == -1 {
        return true;
    }
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return false;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((comm, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let _ = comm;
        let mut fields = rest.split_whitespace();
        let state = fields.next().unwrap_or("");
        let pgrp = fields.nth(2).and_then(|s| s.parse::<i32>().ok());
        if pgrp == Some(pgid) && state != "Z" {
            return false;
        }
    }
    true
}

pub async fn run(command: &str, opts: &ExecOptions) -> Result<ExecOutput, ExecError> {
    let started = Instant::now();
    let bash = "/bin/bash";
    let bash = if std::path::Path::new(bash).exists() {
        bash
    } else {
        "bash"
    };
    let mut std_cmd = std::process::Command::new(bash);
    std_cmd
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in [
        ("CI", "true"),
        ("TERM", "dumb"),
        ("NO_COLOR", "1"),
        ("PAGER", "cat"),
        ("GIT_PAGER", "cat"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("DEBIAN_FRONTEND", "noninteractive"),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
    ] {
        std_cmd.env(k, v);
    }
    unsafe {
        std_cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = Command::from(std_cmd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(false)
        .spawn()
        .map_err(|source| ExecError::Spawn { source })?;
    let pgid = child.id().expect("child just spawned") as libc::pid_t;
    let mut guard = ProcessGroupGuard::new(pgid);

    let (mut out_rx, out_handle) = spawn_line_reader(child.stdout.take().expect("child stdout"));
    let (mut err_rx, err_handle) = spawn_line_reader(child.stderr.take().expect("child stderr"));

    let hard_deadline = TokioInstant::now() + opts.hard_timeout;
    let mut ob = String::new();
    let mut eb = String::new();
    let mut command_finished = false;
    let mut waited_status: Option<std::process::ExitStatus> = None;
    let mut out_done = false;
    let mut err_done = false;
    let mut timed_out = false;
    while !(out_done && err_done) {
        if let Ok(Some(status)) = child.try_wait() {
            waited_status = Some(status);
            command_finished = true;
            break;
        }
        let now = TokioInstant::now();
        if now >= hard_deadline {
            timed_out = true;
            break;
        }
        let wait = (hard_deadline - now).min(opts.idle_timeout);
        tokio::select! {
            finished = child.wait() => {
                if let Ok(status) = finished {
                    waited_status = Some(status);
                    command_finished = true;
                }
                break;
            }
            r = tokio::time::timeout(wait, out_rx.recv()),
                if !out_done => {
                match r {
                    Ok(Some(m)) => {
                        ob.push_str(&m);
                        ob.push('\n');
                    }
                    Ok(None) => out_done = true,
                    Err(_) => {
                        timed_out = true;
                        break;
                    }
                }
            }
            r = tokio::time::timeout(wait, err_rx.recv()),
                if !err_done => {
                match r {
                    Ok(Some(m)) => {
                        eb.push_str(&m);
                        eb.push('\n');
                    }
                    Ok(None) => err_done = true,
                    Err(_) => {
                        timed_out = true;
                        break;
                    }
                }
            }
        }
    }
    if !command_finished && !(out_done && err_done) {
        timed_out = true;
    }

    if command_finished {
        guard.signal(libc::SIGTERM);
    } else {
        guard.signal(libc::SIGTERM);
        let grace_deadline = Instant::now() + KILL_GRACE;
        while Instant::now() < grace_deadline && !group_is_empty(pgid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !group_is_empty(pgid) {
            guard.signal(libc::SIGKILL);
        }
    }
    let status = match waited_status {
        Some(s) => s,
        None => child
            .wait()
            .await
            .map_err(|source| ExecError::Wait { source })?,
    };
    guard.disarm();
    let mut st: libc::c_int = 0;
    while unsafe { libc::waitpid(-pgid, &mut st, libc::WNOHANG) } > 0 {}
    let _ = timeout(Duration::from_secs(2), out_handle).await;
    let _ = timeout(Duration::from_secs(2), err_handle).await;
    while let Ok(m) = out_rx.try_recv() {
        ob.push_str(&m);
        ob.push('\n');
    }
    while let Ok(m) = err_rx.try_recv() {
        eb.push_str(&m);
        eb.push('\n');
    }
    while ob.ends_with("\n\n") {
        ob.pop();
    }
    while eb.ends_with("\n\n") {
        eb.pop();
    }
    let stdout = ob;
    let stderr = eb;

    let duration_ms = started.elapsed().as_millis() as u64;
    let exit_code = status.code();

    let mut full_log = stdout.clone();
    if !stderr.is_empty() {
        full_log.push_str("\n[stderr]\n");
        full_log.push_str(&stderr);
    }
    if !full_log.ends_with('\n') {
        full_log.push('\n');
    }
    let lines: Vec<&str> = full_log.lines().collect();
    let too_long = full_log.len() > SPILL_THRESHOLD_BYTES || lines.len() > 150;
    let (ret_stdout, ret_stderr, artifact_path) = if too_long {
        let artifact_path = opts.artifact_dir.join(format!("cmd_{}.log", pgid));
        std::fs::create_dir_all(&opts.artifact_dir).map_err(|source| ExecError::Artifact {
            path: opts.artifact_dir.clone(),
            source,
        })?;
        std::fs::write(&artifact_path, &full_log).map_err(|source| ExecError::Artifact {
            path: artifact_path.clone(),
            source,
        })?;
        let first: Vec<&str> = lines.iter().take(SPILL_FIRST_LINES).copied().collect();
        let last: Vec<&str> = lines
            .iter()
            .rev()
            .take(SPILL_LAST_LINES)
            .rev()
            .copied()
            .collect();
        (
            first.join("\n"),
            last.join("\n"),
            Some(artifact_path.to_string_lossy().to_string()),
        )
    } else {
        (stdout.clone(), stderr.clone(), None)
    };

    Ok(ExecOutput {
        command: command.to_string(),
        exit_code,
        timed_out,
        duration_ms,
        stdout: ret_stdout,
        stderr: ret_stderr,
        artifact_path,
    })
}

#[derive(Debug, Clone)]
pub struct ExecTool {
    pub opts: ExecOptions,
}

impl ExecTool {
    pub fn new(opts: ExecOptions) -> Self {
        Self { opts }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(dir: &std::path::Path) -> ExecOptions {
        ExecOptions {
            idle_timeout: Duration::from_secs(60),
            hard_timeout: Duration::from_secs(60),
            artifact_dir: dir.to_path_buf(),
        }
    }

    #[tokio::test]
    async fn exec_captures_stdout_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let out = run("echo hello; echo err >&2", &opts(dir.path()))
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
        assert!(out.stdout.contains("hello"));
        assert!(out.stderr.contains("err"));
        assert_eq!(out.artifact_path, None);
    }

    #[tokio::test]
    async fn exec_long_output_spills_to_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let out = run("seq 1 300", &opts(dir.path())).await.unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
        let artifact = out.artifact_path.expect("spill artifact path");
        let artifact_path = std::path::PathBuf::from(&artifact);
        assert!(artifact_path.exists());
        let full = std::fs::read_to_string(&artifact_path).unwrap();
        assert_eq!(full.lines().count(), 300);

        let out_lines: Vec<&str> = out.stdout.lines().collect();
        assert!(out_lines.len() <= 30);
        assert_eq!(out_lines.first().copied(), Some("1"));
        assert_eq!(out_lines.last().copied(), Some("30"));
        assert!(!out_lines.contains(&"31"));
        assert!(!out_lines.contains(&"150"));
    }

    #[tokio::test]
    async fn hard_timeout_kills_process_tree() {
        let dir = tempfile::tempdir().unwrap();
        let o = ExecOptions {
            idle_timeout: Duration::from_secs(60),
            hard_timeout: Duration::from_millis(200),
            artifact_dir: dir.path().to_path_buf(),
        };
        let start = Instant::now();
        let out = run("sleep 60 & echo $!; sleep 60", &o).await.unwrap();
        let elapsed = start.elapsed();
        assert!(out.timed_out);
        assert!(elapsed.as_secs() < 2);

        let child_pid: i32 = out.stdout.trim().parse().unwrap();
        let mut last = String::from("not checked");
        let mut dead = false;
        for _ in 0..20 {
            let rc = unsafe { libc::kill(child_pid, 0) };
            if rc == -1 {
                last = format!("kill={:?}", std::io::Error::last_os_error());
                dead = true;
                break;
            }
            match std::fs::read_to_string(format!("/proc/{child_pid}/stat")) {
                Ok(stat) => {
                    let state = stat
                        .rsplit_once(')')
                        .and_then(|(_, rest)| rest.split_whitespace().next())
                        .unwrap_or("?");
                    last = format!("state={state}");
                    if state == "Z" {
                        dead = true;
                        break;
                    }
                }
                Err(_) => {
                    last = "proc gone".to_string();
                    dead = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            dead,
            "background child still alive after group kill: {last}"
        );
    }
}
