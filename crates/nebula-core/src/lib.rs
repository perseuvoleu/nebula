#![allow(
    clippy::disallowed_methods,
    reason = "clippy.toml bans sleeps and wall clock in integration tests only; product code waits and times by design"
)]

pub mod board;
pub mod build_id;
pub mod codec;
pub mod crashlog;
pub mod entities;
pub mod envfiles;
pub mod git_env;
pub mod heartbeat;
pub mod host;
pub mod ids;
pub mod mem;
pub mod paths;
pub mod protocol;
pub mod relay_status;
pub mod remote;

#[cfg(test)]
scrub_git_env_before_main!();

pub use entities::*;
pub use ids::*;
pub use protocol::*;
