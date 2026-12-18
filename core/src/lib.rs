//! Pure-Rust core engine for trine.
//!
//! Nothing in this crate may depend on C code or on the shell (`src/`). The
//! shell depends on this crate, never the other way around.

pub mod exec;
pub mod fs;
pub mod hashline;
pub mod mcp;
pub mod pattern;
pub mod snapshot;
pub mod transcript;
pub mod types;
