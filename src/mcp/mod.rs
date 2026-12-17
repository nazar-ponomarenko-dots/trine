//! MCP registry backed by the shared C core (`colo-core`): server config,
//! transports (stdio and Streamable HTTP), initialization and tool calls all
//! live in `mcp.c`; this module keeps trine's prefixed tool surface.

pub mod manager;

pub use manager::{
    MAX_CONNECT_ATTEMPTS, McpManager, McpServerConfig, McpServerStatus, McpStatus, OAuthRefresh,
    prefixed_name,
};
