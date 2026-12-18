//! Glob matching shared with the core engine.
//!
//! The implementation lives in `core` because MCP allow/deny lists already
//! need it; the shell re-exports it for hook matchers instead of keeping a
//! second copy.

pub use trine_core::pattern::glob_match;
