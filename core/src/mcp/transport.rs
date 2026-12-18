//! Transport abstraction shared by the stdio and HTTP MCP clients.

use serde_json::Value;

pub use async_trait::async_trait;

#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Send a JSON-RPC request and wait for the matching response.
    async fn request(&self, request: Value) -> Result<Value, String>;
    /// Send a JSON-RPC notification (no response expected).
    async fn notify(&self, notification: Value) -> Result<(), String>;
    /// Release the underlying connection/process.
    async fn close(&self);
    /// Last stderr output, for diagnostics on connection failures.
    fn stderr_tail(&self) -> String {
        String::new()
    }
}
