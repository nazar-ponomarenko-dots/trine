//! Frozen pure-Rust backend for trine (the LTS line).
//!
//! Nothing in this crate may depend on `colo-core` or on any C code. It is
//! selected with the `lts` feature and receives security fixes only.

pub mod exec;
pub mod fs;
pub mod hashline;
pub mod mcp;
pub mod pattern;
pub mod snapshot;
pub mod transcript;
pub mod types;
