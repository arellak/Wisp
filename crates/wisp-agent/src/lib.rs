//! `wisp-agent`: the engine supervisor inside the Wisp VM (ADR-010, ADR-011, ADR-012).
//! The state machine, protocol handling and cgroup logic build everywhere; process, mount
//! and vsock handling are Linux-only.

pub mod carrier;
pub mod cgroup;
pub mod control_auth;
pub mod daemon_apply;
pub mod daemon_file;
pub mod data_preamble;
pub mod forwarding;
pub mod gpu;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod log;
pub mod logfmt;
pub mod meminfo;
pub mod metrics;
pub mod mountinfo;
pub mod mounts;
pub mod netinfo;
#[cfg(any(test, target_os = "linux"))]
pub mod runtime;
pub mod streams;
pub mod supervisor;
pub mod udp_relay;

use std::{fmt, str::FromStr, time::Duration};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Used when the host closes the control channel or a signal arrives.
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlChannel {
    /// stdin/stdout, as started by `wsl.exe` (ADR-011).
    Stdio,
    /// The first host connection on this AF_VSOCK port that presents the control secret
    /// (own VM, ADR-013).
    Vsock(u32),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected `stdio` or `vsock:<port>`, got {0:?}")]
pub struct ParseControlError(String);

impl FromStr for ControlChannel {
    type Err = ParseControlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once(':') {
            None if s == "stdio" => Ok(Self::Stdio),
            Some(("vsock", port)) => port
                .parse()
                .map(Self::Vsock)
                .map_err(|_| ParseControlError(s.to_owned())),
            _ => Err(ParseControlError(s.to_owned())),
        }
    }
}

impl fmt::Display for ControlChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio => f.write_str("stdio"),
            Self::Vsock(port) => write!(f, "vsock:{port}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_control_channels() {
        assert_eq!("stdio".parse(), Ok(ControlChannel::Stdio));
        assert_eq!("vsock:5000".parse(), Ok(ControlChannel::Vsock(5000)));
        assert!("vsock:x".parse::<ControlChannel>().is_err());
        assert!("tcp:1".parse::<ControlChannel>().is_err());
        assert_eq!(ControlChannel::Vsock(7).to_string(), "vsock:7");
    }
}
