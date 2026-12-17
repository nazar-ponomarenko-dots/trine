//! End-to-end MCP tests through the shared C core (`colo-core/src/mcp.c`).
//!
//! The C registry reads `$XDG_CONFIG_HOME/colosseum/mcp.json`, so every test
//! takes a lock and points XDG at its own temp dir; this file is its own
//! process, so no other test binary is affected.

use serde_json::{Value, json};
use trine::mcp::{McpManager, McpServerConfig};

static XDG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct IsolatedConfig {
    _lock: std::sync::MutexGuard<'static, ()>,
    dir: tempfile::TempDir,
}

impl IsolatedConfig {
    fn new() -> Self {
        let lock = XDG_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: serialized by XDG_LOCK and reset on drop.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
        Self { _lock: lock, dir }
    }
}

impl Drop for IsolatedConfig {
    fn drop(&mut self) {
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
        let _ = &self.dir;
    }
}

fn fake_server_script(dir: &std::path::Path) -> String {
    let path = dir.join("fake-mcp.sh");
    let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *tools/list*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo the input","inputSchema":{"type":"object","properties":{"text":{"type":"string"},"n":{"type":"integer"}},"required":["text"]}}]}}\n' "$id" ;;
    *tools/call*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echoed: ok"}],"isError":false}}\n' "$id" ;;
    *resources/list*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[]}}\n' "$id" ;;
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
async fn stdio_server_is_discovered_and_called_through_colo_core() {
    let _xdg = IsolatedConfig::new();
    let dir = tempfile::tempdir().unwrap();
    let command = fake_server_script(dir.path());
    let manager =
        McpManager::connect_all(dir.path(), vec![McpServerConfig::stdio("fake", command)]).await;

    let statuses = manager.statuses().await;
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert_eq!(statuses[0].status, "ready", "{statuses:?}");
    assert_eq!(statuses[0].tools, 1);

    let names = manager.tool_names().await;
    assert_eq!(names, vec!["mcp__fake__echo".to_string()]);
    let definitions = manager.tool_definitions().await;
    assert!(definitions[0].description.contains("Echo the input"));
    // The compact C schema is converted back to JSON Schema.
    assert_eq!(definitions[0].parameters["type"], "object");
    assert_eq!(
        definitions[0].parameters["properties"]["text"]["type"],
        "string"
    );
    assert_eq!(
        definitions[0].parameters["properties"]["n"]["type"],
        "integer"
    );
    assert_eq!(definitions[0].parameters["required"][0], "text");

    let answer = manager
        .call("mcp__fake__echo", &json!({"text": "hi"}))
        .await
        .unwrap();
    assert_eq!(answer.trim(), "echoed: ok");
    assert!(
        manager
            .call("mcp__fake__missing", &Value::Null)
            .await
            .is_err()
    );
    manager.close_all().await;
}

#[tokio::test]
async fn deny_list_hides_a_server_tool() {
    let _xdg = IsolatedConfig::new();
    let dir = tempfile::tempdir().unwrap();
    let command = fake_server_script(dir.path());
    let mut config = McpServerConfig::stdio("fake", command);
    config.deny = vec!["echo".to_string()];
    let manager = McpManager::connect_all(dir.path(), vec![config]).await;
    assert!(manager.tool_names().await.is_empty());
    assert!(manager.call("mcp__fake__echo", &Value::Null).await.is_err());
    manager.close_all().await;
}

#[tokio::test]
async fn a_broken_server_is_reported_as_failed() {
    let _xdg = IsolatedConfig::new();
    let dir = tempfile::tempdir().unwrap();
    let manager = McpManager::connect_all(
        dir.path(),
        vec![McpServerConfig::stdio("broken", "/nonexistent/mcp-binary")],
    )
    .await;
    let statuses = manager.statuses().await;
    assert_eq!(statuses[0].name, "broken");
    assert_eq!(statuses[0].status, "failed", "{statuses:?}");
    assert!(
        statuses[0].error.as_deref().unwrap_or("").len() > 3,
        "a failed server keeps a diagnostic: {statuses:?}"
    );
    manager.close_all().await;
}
