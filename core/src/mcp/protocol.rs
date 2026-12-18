//! JSON-RPC 2.0 messages and result parsing for MCP.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const CLIENT_NAME: &str = "trine";
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn initialize_request(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"roots": {"listChanged": false}},
            "clientInfo": {"name": CLIENT_NAME, "version": CLIENT_VERSION}
        }
    })
}

pub fn initialized_notification() -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
}

fn list_request(id: u64, method: &str, cursor: Option<&str>) -> Value {
    let params = match cursor {
        Some(cursor) => json!({"cursor": cursor}),
        None => json!({}),
    };
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn tools_list_request(id: u64, cursor: Option<&str>) -> Value {
    list_request(id, "tools/list", cursor)
}

pub fn resources_list_request(id: u64, cursor: Option<&str>) -> Value {
    list_request(id, "resources/list", cursor)
}

pub fn prompts_list_request(id: u64, cursor: Option<&str>) -> Value {
    list_request(id, "prompts/list", cursor)
}

pub fn tools_call_request(id: u64, name: &str, arguments: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

pub fn parse_response(value: &Value) -> Result<Value, String> {
    if let Some(error) = value.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error");
        return Err(format!("MCP error {code}: {message}"));
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| "MCP response has neither result nor error".to_string())
}

pub fn parse_tools(result: &Value) -> (Vec<McpTool>, Option<String>) {
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?.to_string();
                    Some(McpTool {
                        name,
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        input_schema: item
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object"})),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);
    (tools, cursor)
}

pub fn parse_count(result: &Value, key: &str) -> usize {
    result
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0)
}

pub fn next_cursor(result: &Value) -> Option<String> {
    result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string)
}

/// Flatten a `tools/call` result: text blocks joined, structured content
/// serialized, `isError` mapped to an error string.
pub fn parse_tool_result(result: &Value) -> Result<String, String> {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parts: Vec<String> = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
                Some("resource") => {
                    if let Some(text) = item
                        .pointer("/resource/text")
                        .and_then(Value::as_str)
                        .or_else(|| item.pointer("/resource/uri").and_then(Value::as_str))
                    {
                        parts.push(text.to_string());
                    }
                }
                _ => parts.push(item.to_string()),
            }
        }
    }
    if let Some(structured) = result.get("structuredContent") {
        parts.push(structured.to_string());
    }
    let text = if parts.is_empty() {
        result.to_string()
    } else {
        parts.join("\n")
    };
    if is_error { Err(text) } else { Ok(text) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_well_formed() {
        let init = initialize_request(7);
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 7);
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(init["params"]["clientInfo"]["name"], "trine");
        assert_eq!(
            initialized_notification()["method"],
            "notifications/initialized"
        );
        assert_eq!(tools_list_request(1, Some("c1"))["params"]["cursor"], "c1");
        assert_eq!(
            tools_call_request(2, "read", &json!({"path": "a"}))["id"],
            2
        );
        assert_eq!(resources_list_request(3, None)["method"], "resources/list");
        assert_eq!(prompts_list_request(4, None)["method"], "prompts/list");
    }

    #[test]
    fn responses_and_tool_results_are_parsed() {
        let ok = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": [
            {"name": "read", "description": "read a file", "inputSchema": {"type": "object"}},
            {"name": "broken"}
        ], "nextCursor": "page2"}});
        let result = parse_response(&ok).unwrap();
        let (tools, cursor) = parse_tools(&result);
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].description, "read a file");
        assert_eq!(tools[1].input_schema, json!({"type": "object"}));
        assert_eq!(cursor.as_deref(), Some("page2"));

        let error =
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "nope"}});
        assert_eq!(parse_response(&error), Err("MCP error -32601: nope".into()));

        let call = json!({"content": [{"type": "text", "text": "hello"}], "isError": false});
        assert_eq!(parse_tool_result(&call).unwrap(), "hello");
        let failed = json!({"content": [{"type": "text", "text": "boom"}], "isError": true});
        assert_eq!(parse_tool_result(&failed), Err("boom".into()));
        let structured = json!({"structuredContent": {"answer": 42}});
        assert_eq!(parse_tool_result(&structured).unwrap(), "{\"answer\":42}");
    }

    #[test]
    fn pagination_cursor_is_extracted() {
        assert_eq!(
            next_cursor(&json!({"nextCursor": "abc"})).as_deref(),
            Some("abc")
        );
        assert_eq!(next_cursor(&json!({"nextCursor": ""})), None);
        assert_eq!(next_cursor(&json!({})), None);
        assert_eq!(parse_count(&json!({"prompts": [{}, {}]}), "prompts"), 2);
    }
}
