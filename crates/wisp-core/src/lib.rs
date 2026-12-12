pub mod backups;
pub mod config;
pub mod disk;
pub mod duration;
pub mod error;
pub mod logging;
pub mod metrics;
pub mod paths;
pub mod policy;
pub mod resources;
pub mod secrets;
pub mod size;
pub mod state;

/// Per-user desktop extensions and approved local MCP servers.
pub mod catalog;

pub use config::Config;
pub use error::{ErrorCode, HasErrorCode};
pub use paths::Paths;
pub use size::ByteSize;
pub use state::EngineState;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
