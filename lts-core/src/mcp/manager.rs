//! MCP server registry (pure Rust): connect configured servers, discover
//! tools/resources/prompts, expose `mcp__<server>__<tool>` names, and isolate
//! per-server failures with retry/backoff.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::RwLock;

use crate::mcp::http::{HttpTransport, OAuthRefresh};
use crate::mcp::protocol::{self, McpTool};
use crate::mcp::stdio::StdioTransport;
use crate::mcp::transport::McpTransport;
use crate::pattern::allowed_by_patterns;

pub const MAX_CONNECT_ATTEMPTS: usize = 3;
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(150), Duration::from_millis(600)];
const MAX_PAGES: usize = 16;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpServerConfig {
    pub name: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub url: Option<String>,
    pub headers: HashMap<String, String>,
    pub enabled: bool,
    pub oauth: Option<OAuthRefresh>,
    /// Tool allow list (globs); empty allows everything.
    pub allow: Vec<String>,
    /// Tool deny list (globs); deny wins over allow.
    pub deny: Vec<String>,
}

impl McpServerConfig {
    pub fn stdio(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            command: Some(command.into()),
            enabled: true,
            ..Self::default()
        }
    }

    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            url: Some(url.into()),
            enabled: true,
            ..Self::default()
        }
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(key.into(), value.into());
        self
    }

    pub fn tool_allowed(&self, tool: &str) -> bool {
        allowed_by_patterns(tool, &self.allow, &self.deny)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpStatus {
    Disabled,
    Connecting,
    Ready,
    Failed(String),
}

impl McpStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            McpStatus::Disabled => "disabled",
            McpStatus::Connecting => "connecting",
            McpStatus::Ready => "ready",
            McpStatus::Failed(_) => "failed",
        }
    }

    pub fn is_ready(&self) -> bool {
        matches!(self, McpStatus::Ready)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub status: &'static str,
    pub tools: usize,
    pub resources: usize,
    pub prompts: usize,
    pub error: Option<String>,
}

impl McpServerStatus {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "status": self.status,
            "tools": self.tools,
            "resources": self.resources,
            "prompts": self.prompts,
            "error": self.error,
        })
    }
}

#[derive(Default)]
struct Runtime {
    status: Option<McpStatus>,
    transport: Option<Arc<dyn McpTransport>>,
    tools: Vec<McpTool>,
    resources: usize,
    prompts: usize,
}

pub struct McpServer {
    config: McpServerConfig,
    runtime: RwLock<Runtime>,
}

impl McpServer {
    fn new(config: McpServerConfig) -> Self {
        Self {
            config,
            runtime: RwLock::new(Runtime::default()),
        }
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub async fn status(&self) -> McpServerStatus {
        let runtime = self.runtime.read().await;
        let status = runtime.status.clone().unwrap_or(if self.config.enabled {
            McpStatus::Connecting
        } else {
            McpStatus::Disabled
        });
        McpServerStatus {
            name: self.config.name.clone(),
            status: status.as_str(),
            tools: runtime.tools.len(),
            resources: runtime.resources,
            prompts: runtime.prompts,
            error: match status {
                McpStatus::Failed(error) => Some(error),
                _ => None,
            },
        }
    }

    async fn set_status(&self, status: McpStatus) {
        self.runtime.write().await.status = Some(status);
    }

    pub async fn connect_with_backoff(&self) {
        if !self.config.enabled {
            self.set_status(McpStatus::Disabled).await;
            return;
        }
        self.set_status(McpStatus::Connecting).await;
        let mut last_error = String::new();
        for attempt in 0..MAX_CONNECT_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(RETRY_DELAYS[(attempt - 1).min(RETRY_DELAYS.len() - 1)]).await;
            }
            match self.connect_once().await {
                Ok(()) => return,
                Err(error) => last_error = error,
            }
        }
        self.set_status(McpStatus::Failed(last_error)).await;
    }

    async fn connect_once(&self) -> Result<(), String> {
        let transport = self.open_transport().await?;
        let initialize = transport
            .request(protocol::initialize_request(protocol::next_id()))
            .await?;
        protocol::parse_response(&initialize)?;
        transport
            .notify(protocol::initialized_notification())
            .await?;

        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let response = transport
                .request(protocol::tools_list_request(
                    protocol::next_id(),
                    cursor.as_deref(),
                ))
                .await?;
            let page = protocol::parse_response(&response)?;
            let (mut listed, next) = protocol::parse_tools(&page);
            tools.append(&mut listed);
            match next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let resources = self.count_pages(&transport, "resources").await;
        let prompts = self.count_pages(&transport, "prompts").await;

        let mut runtime = self.runtime.write().await;
        runtime.transport = Some(transport);
        runtime.tools = tools;
        runtime.resources = resources;
        runtime.prompts = prompts;
        runtime.status = Some(McpStatus::Ready);
        Ok(())
    }

    async fn open_transport(&self) -> Result<Arc<dyn McpTransport>, String> {
        if let Some(command) = self.config.command.as_deref() {
            let transport =
                StdioTransport::spawn(command, &self.config.args, &self.config.env).await?;
            return Ok(Arc::new(transport));
        }
        if let Some(url) = self.config.url.as_deref() {
            let mut transport = HttpTransport::new(url, self.config.headers.clone());
            if let Some(oauth) = self.config.oauth.clone() {
                transport = transport.with_oauth_refresh(oauth);
            }
            return Ok(Arc::new(transport));
        }
        Err(format!(
            "MCP server `{}` has neither `command` nor `url`",
            self.config.name
        ))
    }

    async fn count_pages(&self, transport: &Arc<dyn McpTransport>, kind: &str) -> usize {
        let mut total = 0usize;
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let request = if kind == "resources" {
                protocol::resources_list_request(protocol::next_id(), cursor.as_deref())
            } else {
                protocol::prompts_list_request(protocol::next_id(), cursor.as_deref())
            };
            let Ok(response) = transport.request(request).await else {
                break;
            };
            let Ok(page) = protocol::parse_response(&response) else {
                break;
            };
            total += protocol::parse_count(&page, kind);
            match protocol::next_cursor(&page) {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        total
    }

    pub async fn tool_definitions(&self) -> Vec<(String, crate::types::ToolDefinition)> {
        let runtime = self.runtime.read().await;
        runtime
            .tools
            .iter()
            .filter(|tool| self.config.tool_allowed(&tool.name))
            .map(|tool| {
                let prefixed = prefixed_name(&self.config.name, &tool.name);
                (
                    prefixed.clone(),
                    crate::types::ToolDefinition {
                        name: prefixed,
                        description: format!(
                            "[MCP {}] {}",
                            self.config.name,
                            if tool.description.trim().is_empty() {
                                tool.name.as_str()
                            } else {
                                tool.description.as_str()
                            }
                        ),
                        parameters: tool.input_schema.clone(),
                    },
                )
            })
            .collect()
    }

    pub async fn call_tool(&self, tool: &str, arguments: &Value) -> Result<String, String> {
        let runtime = self.runtime.read().await;
        let original = runtime
            .tools
            .iter()
            .filter(|candidate| self.config.tool_allowed(&candidate.name))
            .find(|candidate| prefixed_name(&self.config.name, &candidate.name) == tool)
            .map(|candidate| candidate.name.clone())
            .ok_or_else(|| format!("unknown MCP tool `{tool}` on server `{}`", self.config.name))?;
        let transport = runtime
            .transport
            .clone()
            .ok_or_else(|| format!("MCP server `{}` is not connected", self.config.name))?;
        drop(runtime);
        let response = transport
            .request(protocol::tools_call_request(
                protocol::next_id(),
                &original,
                arguments,
            ))
            .await?;
        let result = protocol::parse_response(&response)?;
        protocol::parse_tool_result(&result)
    }
}

pub struct McpManager {
    servers: Vec<Arc<McpServer>>,
}

impl Default for McpManager {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
        }
    }
}

impl McpManager {
    pub async fn connect_all(configs: Vec<McpServerConfig>) -> Self {
        let servers: Vec<Arc<McpServer>> = configs
            .into_iter()
            .map(|config| Arc::new(McpServer::new(config)))
            .collect();
        for server in &servers {
            server.connect_with_backoff().await;
        }
        Self { servers }
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn servers(&self) -> &[Arc<McpServer>] {
        &self.servers
    }

    pub async fn statuses(&self) -> Vec<McpServerStatus> {
        let mut statuses = Vec::with_capacity(self.servers.len());
        for server in &self.servers {
            statuses.push(server.status().await);
        }
        statuses
    }

    pub async fn tool_definitions(&self) -> Vec<crate::types::ToolDefinition> {
        let mut definitions = Vec::new();
        for server in &self.servers {
            for (_, definition) in server.tool_definitions().await {
                definitions.push(definition);
            }
        }
        definitions.sort_by(|a, b| a.name.cmp(&b.name));
        definitions
    }

    pub async fn tool_names(&self) -> Vec<String> {
        self.tool_definitions()
            .await
            .into_iter()
            .map(|definition| definition.name)
            .collect()
    }

    pub async fn call(&self, prefixed: &str, arguments: &Value) -> Result<String, String> {
        for server in &self.servers {
            let matches = server
                .tool_definitions()
                .await
                .iter()
                .any(|(name, _)| name == prefixed);
            if matches {
                return server.call_tool(prefixed, arguments).await;
            }
        }
        Err(format!("unknown MCP tool `{prefixed}`"))
    }

    pub async fn close_all(&self) {
        for server in &self.servers {
            let transport = { server.runtime.read().await.transport.clone() };
            if let Some(transport) = transport {
                transport.close().await;
            }
        }
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Canonical `mcp__<server>__<tool>` name.
pub fn prefixed_name(server: &str, tool: &str) -> String {
    format!("mcp__{}__{}", sanitize(server), sanitize(tool))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_server_script(dir: &std::path::Path) -> String {
        let path = dir.join("fake-mcp.sh");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *tools/list*)
      if printf '%s' "$line" | grep -q '"cursor"'; then
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo2","description":"Second page","inputSchema":{"type":"object"}}]}}\n' "$id"
      else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo the input","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}}}],"nextCursor":"page2"}}\n' "$id"
      fi ;;
    *tools/call*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echoed: ok"}],"isError":false}}\n' "$id" ;;
    *resources/list*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[{"uri":"file://a","name":"a"}]}}\n' "$id" ;;
    *prompts/list*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"prompts":[]}}\n' "$id" ;;
    *notifications/initialized*)
      : ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"unknown"}}\n' "$id" ;;
  esac
done
"#;
        std::fs::write(&path, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().to_string()
    }

    #[tokio::test]
    async fn stdio_server_is_discovered_and_called() {
        let dir = tempfile::tempdir().unwrap();
        let command = fake_server_script(dir.path());
        let manager = McpManager::connect_all(vec![McpServerConfig::stdio("fake", command)]).await;
        let statuses = manager.statuses().await;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].status, "ready", "{statuses:?}");
        assert_eq!(statuses[0].tools, 2, "pagination must be followed");
        assert_eq!(statuses[0].resources, 1);
        assert_eq!(
            manager.tool_names().await,
            vec![
                "mcp__fake__echo".to_string(),
                "mcp__fake__echo2".to_string()
            ]
        );
        let answer = manager
            .call("mcp__fake__echo", &serde_json::json!({"text": "hi"}))
            .await
            .unwrap();
        assert_eq!(answer, "echoed: ok");
        assert!(
            manager
                .call("mcp__fake__missing", &Value::Null)
                .await
                .is_err()
        );
        manager.close_all().await;
    }

    #[tokio::test]
    async fn broken_server_is_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let command = fake_server_script(dir.path());
        let manager = McpManager::connect_all(vec![
            McpServerConfig::stdio("broken", "/nonexistent/mcp-binary"),
            McpServerConfig::stdio("fake", command),
        ])
        .await;
        let statuses = manager.statuses().await;
        assert_eq!(statuses[0].status, "failed");
        assert!(
            statuses[0].error.as_deref().unwrap_or("").contains("spawn"),
            "{statuses:?}"
        );
        assert_eq!(statuses[1].status, "ready");
        manager.close_all().await;
    }

    #[tokio::test]
    async fn allow_and_deny_lists_filter_tools() {
        let dir = tempfile::tempdir().unwrap();
        let command = fake_server_script(dir.path());
        let mut config = McpServerConfig::stdio("fake", command);
        config.deny = vec!["echo2".to_string()];
        let manager = McpManager::connect_all(vec![config]).await;
        assert_eq!(
            manager.tool_names().await,
            vec!["mcp__fake__echo".to_string()]
        );
        assert!(
            manager
                .call("mcp__fake__echo2", &Value::Null)
                .await
                .is_err()
        );
        manager.close_all().await;
    }

    #[tokio::test]
    async fn disabled_servers_are_not_spawned() {
        let mut config = McpServerConfig::stdio("off", "/nonexistent/binary");
        config.enabled = false;
        let manager = McpManager::connect_all(vec![config]).await;
        assert_eq!(manager.statuses().await[0].status, "disabled");
        assert!(manager.tool_definitions().await.is_empty());
    }

    #[test]
    fn prefixed_names_are_sanitized() {
        assert_eq!(
            prefixed_name("my server", "read.file"),
            "mcp__my_server__read_file"
        );
    }
}
