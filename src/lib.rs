pub mod bench;
pub mod cli;
pub mod core;
pub mod drive;
pub mod hooks;
pub mod mcp;
pub mod memory;
pub mod modes;
pub mod oracle;
pub mod providers;
pub mod skills;
pub mod tools;
pub mod update;

/// User-facing version: the short git commit this binary was built from.
pub const VERSION: &str = env!("TRINE_GIT_COMMIT");
