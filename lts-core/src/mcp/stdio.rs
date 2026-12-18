//! Stdio MCP transport: spawn `command args…` and speak newline-delimited
//! JSON-RPC over stdin/stdout, matching responses to requests by id.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, oneshot};

use super::transport::{McpTransport, async_trait};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const STDERR_KEEP_BYTES: usize = 4_000;

pub struct StdioTransport {
    stdin: Mutex<tokio::process::ChildStdin>,
    /// Kept alive for the transport's lifetime: dropping the child with
    /// `kill_on_drop` would kill the server mid-session.
    _child: Mutex<tokio::process::Child>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    stderr_tail: Arc<Mutex<String>>,
    next_id: AtomicU64,
    request_timeout: Duration,
}

impl StdioTransport {
    pub async fn spawn(
        command: &str,
        args: &[String],
        env: &HashMap<String, String>,
    ) -> Result<Self, String> {
        let mut child = tokio::process::Command::new(command)
            .args(args)
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("cannot spawn MCP server `{command}`: {error}"))?;
        let stdin = child.stdin.take().ok_or("MCP server has no stdin")?;
        let stdout = child.stdout.take().ok_or("MCP server has no stdout")?;
        let stderr = child.stderr.take();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail = Arc::new(Mutex::new(String::new()));

        let reader_pending = pending.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(id) = value.get("id").and_then(Value::as_u64) else {
                    // Notification or server request: nothing to match.
                    continue;
                };
                if let Some(waiter) = reader_pending.lock().await.remove(&id) {
                    let _ = waiter.send(value);
                }
            }
        });

        if let Some(stderr) = stderr {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut tail = tail.lock().await;
                    tail.push_str(&line);
                    tail.push('\n');
                    if tail.len() > STDERR_KEEP_BYTES {
                        let cut = tail.len() - STDERR_KEEP_BYTES;
                        let cut = (cut..tail.len())
                            .find(|i| tail.is_char_boundary(*i))
                            .unwrap_or(tail.len());
                        tail.drain(..cut);
                    }
                }
            });
        }

        Ok(Self {
            stdin: Mutex::new(stdin),
            _child: Mutex::new(child),
            pending,
            stderr_tail,
            next_id: AtomicU64::new(1),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn write(&self, value: &Value) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(&bytes)
            .await
            .map_err(|error| format!("cannot write to MCP server: {error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("cannot flush MCP server: {error}"))
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn request(&self, request: Value) -> Result<Value, String> {
        let id = request
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("MCP request without a numeric id")?;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        if let Err(error) = self.write(&request).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        match tokio::time::timeout(self.request_timeout, rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err("MCP server dropped the request".to_string()),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(format!(
                    "MCP server did not answer within {:?}",
                    self.request_timeout
                ))
            }
        }
    }

    async fn notify(&self, notification: Value) -> Result<(), String> {
        self.write(&notification).await
    }

    async fn close(&self) {
        let _ = self.stdin.lock().await.shutdown().await;
    }

    fn stderr_tail(&self) -> String {
        self.stderr_tail
            .try_lock()
            .map(|tail| tail.clone())
            .unwrap_or_default()
    }
}
