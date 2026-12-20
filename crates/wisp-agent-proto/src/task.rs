//! Short tasks are offline unless a request explicitly selects one TCP peer.

use std::fmt;

use serde::{Deserialize, Serialize};

pub const VERSION: crate::ProtocolVersion = crate::ProtocolVersion { major: 1, minor: 5 };
pub const PEER_VERSION: crate::ProtocolVersion = crate::ProtocolVersion { major: 1, minor: 6 };
pub const STREAM_LIMIT: usize = 64 * 1024;
pub const MAX_PARALLEL: u8 = 4;

fn one() -> u8 {
    1
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskRequest {
    Prepare {
        image: String,
        #[serde(default = "one")]
        slots: u8,
    },
    Run {
        image: String,
        argv: Vec<String>,
    },
    RunPrepared {
        image: String,
        argv: Vec<String>,
    },
    RunPeer {
        image: String,
        argv: Vec<String>,
        prepared: bool,
        port: u16,
        bridge: bool,
        fresh: bool,
    },
    Prune {},
}

impl TaskRequest {
    pub fn required_version(&self) -> crate::ProtocolVersion {
        match self {
            Self::RunPeer { .. } => PEER_VERSION,
            _ => VERSION,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let image = match self {
            Self::Prepare { image, slots } => {
                if !(1..=MAX_PARALLEL).contains(slots) {
                    return Err("prepare requires one to four single-use slots");
                }
                image
            }
            Self::RunPeer { port: 0, .. } => {
                return Err("expected a peer TCP port from 1 to 65535");
            }
            Self::Run { image, argv }
            | Self::RunPrepared { image, argv }
            | Self::RunPeer { image, argv, .. } => {
                if argv.first().is_none_or(String::is_empty)
                    || argv.len() > 128
                    || argv.iter().any(|arg| arg.contains('\0'))
                    || argv.iter().map(|arg| arg.len() + 1).sum::<usize>() > 16 * 1024
                {
                    return Err("expected a command of at most 128 arguments and 16 KiB");
                }
                image
            }
            Self::Prune {} => return Ok(()),
        };
        if !image.strip_prefix("sha256:").is_some_and(|s| {
            s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            return Err("fast tasks require a full local image ID");
        }
        Ok(())
    }
}

impl fmt::Debug for TaskRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Prepare { .. } => "Prepare",
            Self::Run { .. } => "Run",
            Self::RunPrepared { .. } => "RunPrepared",
            Self::RunPeer { .. } => "RunPeer",
            Self::Prune {} => "Prune",
        })
    }
}

#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskResult {
    pub code: u8,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl fmt::Debug for TaskResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskResult")
            .field("code", &self.code)
            .field("stdout_bytes", &self.stdout.len())
            .field("stderr_bytes", &self.stderr.len())
            .finish()
    }
}

#[cfg(test)]
mod tests;
