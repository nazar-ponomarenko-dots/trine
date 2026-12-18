#[cfg(all(feature = "lts", feature = "colo-core"))]
compile_error!("features `lts` and `colo-core` are mutually exclusive: choose one core");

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
