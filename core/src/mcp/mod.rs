//! Model Context Protocol client (pure Rust): stdio and Streamable HTTP
//! transports, JSON-RPC helpers and the server registry.

pub mod http;
pub mod manager;
pub mod protocol;
pub mod stdio;
pub mod transport;

pub use http::OAuthRefresh;
pub use manager::{
    MAX_CONNECT_ATTEMPTS, McpManager, McpServerConfig, McpServerStatus, McpStatus, prefixed_name,
};
pub use protocol::McpTool;
