//! MCP registry backed by the frozen pure-Rust backend (`lts-core`): server
//! config, transports (stdio and Streamable HTTP), initialization and tool
//! calls live there; this module keeps trine's prefixed tool surface.

pub mod manager;

pub use manager::{
    MAX_CONNECT_ATTEMPTS, McpManager, McpServerConfig, McpServerStatus, McpStatus, OAuthRefresh,
    prefixed_name,
};
