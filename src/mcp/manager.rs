//! MCP server registry backed by the shared C core (`colo-core`).
//!
//! `mcp.c` owns configuration, transports (stdio child processes and
//! Streamable HTTP through libcurl), initialization and tool calls. This
//! module keeps trine's public surface - prefixed `mcp__<server>__<tool>`
//! names, deferred catalog support, per-server statuses, allow/deny lists -
//! and converts between JSON and trine's types.

#[cfg(not(feature = "lts"))]
mod colo_backend {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::RwLock;

    use serde_json::Value;

    use crate::core::types::ToolDefinition;

    /// Attempts are handled inside the C core; kept for API compatibility.
    pub const MAX_CONNECT_ATTEMPTS: usize = 3;

    /// OAuth refresh credentials for an HTTP MCP server.
    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct OAuthRefresh {
        pub token_url: String,
        pub client_id: String,
        pub client_secret: Option<String>,
        pub refresh_token: String,
    }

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

        /// Whether a server tool passes the configured allow/deny lists.
        pub fn tool_allowed(&self, tool: &str) -> bool {
            crate::core::pattern::allowed_by_patterns(tool, &self.allow, &self.deny)
        }

        fn to_json(&self) -> Value {
            serde_json::json!({
                "name": self.name,
                "enabled": self.enabled,
                "command": self.command,
                "args": self.args,
                "env": self.env,
                "url": self.url,
                "headers": self.headers,
            })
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

    pub struct McpManager {
        workspace_root: PathBuf,
        configs: Vec<McpServerConfig>,
        definitions: RwLock<Vec<ToolDefinition>>,
        /// prefixed name -> (server, original tool name)
        routes: RwLock<HashMap<String, (String, String)>>,
        statuses: RwLock<Vec<McpServerStatus>>,
    }

    impl McpManager {
        /// Configure the shared registry from trine's servers and load tools.
        pub async fn connect_all(
            workspace_root: impl Into<PathBuf>,
            configs: Vec<McpServerConfig>,
        ) -> Self {
            let workspace_root = workspace_root.into();
            let servers_json = serde_json::to_string(
                &configs
                    .iter()
                    .map(McpServerConfig::to_json)
                    .collect::<Vec<_>>(),
            )
            .unwrap_or_else(|_| "[]".to_string());
            let root = workspace_root.clone();
            let manager = Self {
                workspace_root,
                configs,
                definitions: RwLock::new(Vec::new()),
                routes: RwLock::new(HashMap::new()),
                statuses: RwLock::new(Vec::new()),
            };
            let sync = tokio::task::spawn_blocking(move || {
                colo_core_sys::mcp_sync_config(&root, &servers_json)
            })
            .await;
            if let Ok(Err(error)) = sync
                && let Ok(mut statuses) = manager.statuses.write()
            {
                statuses.push(McpServerStatus {
                    name: "config".to_string(),
                    status: "failed",
                    tools: 0,
                    resources: 0,
                    prompts: 0,
                    error: Some(error),
                });
            }
            manager.refresh().await;
            manager
        }

        /// Re-read tools and statuses from the C registry.
        pub async fn refresh(&self) {
            let root = self.workspace_root.clone();
            let (tools_json, tools_error) =
                tokio::task::spawn_blocking(move || colo_core_sys::mcp_tools_json(&root))
                    .await
                    .unwrap_or_else(|_| ("[]".to_string(), None));
            let status_json = tokio::task::spawn_blocking(colo_core_sys::mcp_status_json)
                .await
                .unwrap_or_default();

            let value: Value =
                serde_json::from_str(&tools_json).unwrap_or(Value::Array(Vec::new()));
            let mut definitions = Vec::new();
            let mut routes = HashMap::new();
            for tool in value.as_array().into_iter().flatten() {
                let server = tool["server"].as_str().unwrap_or_default();
                let name = tool["name"].as_str().unwrap_or_default();
                if server.is_empty() || name.is_empty() || !self.tool_allowed(server, name) {
                    continue;
                }
                let prefixed = prefixed_name(server, name);
                let description = tool["description"].as_str().unwrap_or("");
                definitions.push(ToolDefinition {
                    name: prefixed.clone(),
                    description: format!("[MCP {server}] {description}"),
                    parameters: tool["parameters"].clone(),
                });
                routes.insert(prefixed, (server.to_string(), name.to_string()));
            }
            definitions.sort_by(|a, b| a.name.cmp(&b.name));

            let status_value: Value =
                serde_json::from_str(&status_json).unwrap_or(Value::Array(Vec::new()));
            let statuses = status_value
                .as_array()
                .into_iter()
                .flatten()
                .map(|server| {
                    let enabled = server["enabled"].as_bool().unwrap_or(true);
                    let connected = server["connected"].as_bool().unwrap_or(false);
                    let error = server["error"].as_str().map(str::to_string);
                    let status = if !enabled {
                        "disabled"
                    } else if connected {
                        "ready"
                    } else if error.is_some() {
                        "failed"
                    } else {
                        "connecting"
                    };
                    McpServerStatus {
                        name: server["name"].as_str().unwrap_or_default().to_string(),
                        status,
                        tools: server["tool_count"].as_u64().unwrap_or(0) as usize,
                        resources: 0,
                        prompts: 0,
                        error,
                    }
                })
                .collect::<Vec<_>>();
            // Per-server listing errors ("<name>: <message>") turn a silent
            // "connecting" into a diagnostic "failed".
            let mut statuses = statuses;
            if let Some(errors) = tools_error {
                for line in errors.lines() {
                    let Some((name, message)) = line.split_once(": ") else {
                        continue;
                    };
                    if let Some(entry) = statuses
                        .iter_mut()
                        .find(|status| status.name == name && status.status != "disabled")
                    {
                        entry.status = "failed";
                        entry.error = Some(message.to_string());
                    }
                }
            }

            if let Ok(mut slot) = self.definitions.write() {
                *slot = definitions;
            }
            if let Ok(mut slot) = self.routes.write() {
                *slot = routes;
            }
            if let Ok(mut slot) = self.statuses.write() {
                *slot = statuses;
            }
        }

        fn tool_allowed(&self, server: &str, tool: &str) -> bool {
            self.configs
                .iter()
                .find(|config| config.name == server)
                .map(|config| config.tool_allowed(tool))
                .unwrap_or(true)
        }

        pub fn is_empty(&self) -> bool {
            self.configs.iter().all(|config| !config.enabled)
        }

        pub fn cached_definitions(&self) -> Vec<ToolDefinition> {
            self.definitions
                .read()
                .map(|definitions| definitions.clone())
                .unwrap_or_default()
        }

        pub fn cached_tool_names(&self) -> Vec<String> {
            self.cached_definitions()
                .into_iter()
                .map(|definition| definition.name)
                .collect()
        }

        pub async fn statuses(&self) -> Vec<McpServerStatus> {
            self.statuses
                .read()
                .map(|statuses| statuses.clone())
                .unwrap_or_default()
        }

        pub async fn tool_definitions(&self) -> Vec<ToolDefinition> {
            self.cached_definitions()
        }

        pub async fn tool_names(&self) -> Vec<String> {
            self.cached_tool_names()
        }

        /// Call a prefixed tool (`mcp__server__tool`).
        pub async fn call(&self, prefixed: &str, arguments: &Value) -> Result<String, String> {
            let (server, tool) = self
                .routes
                .read()
                .ok()
                .and_then(|routes| routes.get(prefixed).cloned())
                .ok_or_else(|| format!("unknown MCP tool `{prefixed}`"))?;
            let root = self.workspace_root.clone();
            let args = arguments.to_string();
            let (call_server, call_tool) = (server.clone(), tool.clone());
            let (text, is_error) = tokio::task::spawn_blocking(move || {
                colo_core_sys::mcp_call_json(&root, &call_server, &call_tool, &args)
            })
            .await
            .map_err(|error| error.to_string())?;
            if is_error {
                return Err(text);
            }
            Ok(strip_call_header(&text, &server, &tool))
        }

        pub async fn close_all(&self) {
            let _ = tokio::task::spawn_blocking(colo_core_sys::mcp_shutdown).await;
        }
    }

    /// mcp_execute_command prefixes successful results with `mcp call s t`.
    fn strip_call_header(text: &str, server: &str, tool: &str) -> String {
        let header = format!("mcp call {server} {tool}");
        match text.strip_prefix(&header) {
            Some(rest) => rest.strip_prefix('\n').unwrap_or(rest).to_string(),
            None => text.to_string(),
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

        #[test]
        fn prefixed_names_are_sanitized() {
            assert_eq!(
                prefixed_name("my server", "read.file"),
                "mcp__my_server__read_file"
            );
        }

        #[test]
        fn call_header_is_stripped_only_for_the_matching_tool() {
            assert_eq!(
                strip_call_header("mcp call s t\nhello\n", "s", "t"),
                "hello\n"
            );
            assert_eq!(strip_call_header("plain", "s", "t"), "plain");
            assert_eq!(
                strip_call_header("mcp call other t\nhello", "s", "t"),
                "mcp call other t\nhello"
            );
        }

        #[test]
        fn allow_and_deny_lists_filter_tools() {
            let mut config = McpServerConfig::stdio("srv", "true");
            assert!(config.tool_allowed("anything"));
            config.deny = vec!["delete*".to_string()];
            assert!(!config.tool_allowed("delete_all"));
            assert!(config.tool_allowed("read"));
            config.allow = vec!["read*".to_string()];
            assert!(config.tool_allowed("read_file"));
            assert!(!config.tool_allowed("write"));
            // deny wins over allow
            config.allow.push("delete*".to_string());
            assert!(!config.tool_allowed("delete_all"));
        }

        #[test]
        fn status_and_config_serialize_for_the_shared_registry() {
            let config = McpServerConfig::stdio("s", "npx")
                .with_args(["-y", "@mail/mcp"])
                .with_env("TOKEN", "x");
            let json = config.to_json();
            assert_eq!(json["name"], "s");
            assert_eq!(json["command"], "npx");
            assert_eq!(json["args"][1], "@mail/mcp");
            assert_eq!(json["env"]["TOKEN"], "x");
            assert_eq!(json["enabled"], true);
            let status = McpServerStatus {
                name: "s".into(),
                status: "ready",
                tools: 2,
                resources: 0,
                prompts: 0,
                error: None,
            };
            assert_eq!(status.to_json()["tools"], 2);
        }
    }
}

#[cfg(not(feature = "lts"))]
pub use colo_backend::*;

#[cfg(feature = "lts")]
mod lts_backend {
    use std::path::{Path, PathBuf};

    use serde_json::Value;

    use crate::core::types::ToolDefinition;

    pub use lts_core::mcp::{
        MAX_CONNECT_ATTEMPTS, McpServerConfig, McpServerStatus, McpStatus, OAuthRefresh,
        prefixed_name,
    };

    /// trine's MCP facade over the frozen pure-Rust LTS implementation.
    pub struct McpManager {
        inner: lts_core::mcp::McpManager,
        definitions: Vec<ToolDefinition>,
    }

    impl McpManager {
        pub async fn connect_all(
            _workspace: impl Into<PathBuf>,
            configs: Vec<McpServerConfig>,
        ) -> Self {
            let inner = lts_core::mcp::McpManager::connect_all(configs).await;
            let mut manager = Self {
                inner,
                definitions: Vec::new(),
            };
            manager.refresh().await;
            manager
        }

        pub async fn refresh(&mut self) {
            let definitions = self.inner.tool_definitions().await;
            self.definitions = definitions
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

        pub async fn call(&self, prefixed: &str, arguments: &Value) -> Result<String, String> {
            self.inner.call(prefixed, arguments).await
        }

        pub async fn close_all(&self) {
            self.inner.close_all().await;
        }
    }

    #[allow(dead_code)]
    fn _workspace_marker(_: &Path) {}
}
#[cfg(feature = "lts")]
pub use lts_backend::*;
