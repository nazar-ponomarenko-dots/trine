//! MCP registry backed by `lts-core` (pure Rust).
//!
//! `lts-core` owns configuration, transports (stdio child processes and
//! Streamable HTTP), initialization and tool calls. This module keeps trine's
//! public surface - prefixed `mcp__<server>__<tool>` names, deferred catalog
//! support, per-server statuses, allow/deny lists - and converts between JSON
//! and trine's types.

use serde_json::Value;

use crate::core::types::ToolDefinition;

pub use lts_core::mcp::{
    MAX_CONNECT_ATTEMPTS, McpServerConfig, McpServerStatus, McpStatus, OAuthRefresh, prefixed_name,
};

/// trine's MCP facade over the frozen pure-Rust implementation.
pub struct McpManager {
    inner: lts_core::mcp::McpManager,
    definitions: Vec<ToolDefinition>,
}

impl McpManager {
    pub async fn connect_all(configs: Vec<McpServerConfig>) -> Self {
        let inner = lts_core::mcp::McpManager::connect_all(configs).await;
        let mut manager = Self {
            inner,
            definitions: Vec::new(),
        };
        manager.refresh().await;
        manager
    }

    pub async fn refresh(&mut self) {
        self.definitions = self
            .inner
            .tool_definitions()
            .await
            .into_iter()
            .map(|definition| ToolDefinition {
                name: definition.name,
                description: definition.description,
                parameters: definition.parameters,
            })
            .collect();
    }

    pub fn cached_definitions(&self) -> Vec<ToolDefinition> {
        self.definitions.clone()
    }

    pub fn cached_tool_names(&self) -> Vec<String> {
        self.definitions
            .iter()
            .map(|definition| definition.name.clone())
            .collect()
    }

    pub async fn statuses(&self) -> Vec<McpServerStatus> {
        self.inner.statuses().await
    }

    pub async fn tool_definitions(&self) -> Vec<ToolDefinition> {
        self.cached_definitions()
    }

    pub async fn tool_names(&self) -> Vec<String> {
        self.cached_tool_names()
    }

    /// Call a prefixed tool (`mcp__server__tool`).
    pub async fn call(&self, prefixed: &str, arguments: &Value) -> Result<String, String> {
        self.inner.call(prefixed, arguments).await
    }

    pub async fn close_all(&self) {
        self.inner.close_all().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixed_names_are_sanitized() {
        assert_eq!(
            prefixed_name("my server", "read.file"),
            "mcp__my_server__read_file"
        );
    }

    #[test]
    fn allow_and_deny_lists_filter_tools() {
        let mut config = McpServerConfig::stdio("srv", "true");
        assert!(config.tool_allowed("anything"));
        config.deny = vec!["delete*".to_string()];
        assert!(!config.tool_allowed("delete_all"));
        assert!(config.tool_allowed("read"));
    }

    #[test]
    fn status_json_is_stable_for_the_tui() {
        let status = McpServerStatus {
            name: "s".into(),
            status: "ready",
            tools: 2,
            resources: 1,
            prompts: 0,
            error: None,
        };
        let json = status.to_json();
        assert_eq!(json["name"], "s");
        assert_eq!(json["status"], "ready");
        assert_eq!(json["tools"], 2);
        assert_eq!(json["resources"], 1);
    }
}
