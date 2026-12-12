//! What `wisp doctor` found on the machine, as plain data. [`crate::checks`] turns it into
//! findings; tests build it by hand instead of probing the host.

use std::path::PathBuf;

use wisp_core::{EngineState, ErrorCode, HasErrorCode};
use wisp_ipc::ClientError;
use wisp_platform::{
    probe::PipeState,
    wsl::{WslError, WslInfo},
};

use crate::{context::ContextReport, docker_api::Ping, hints::hint_for_code};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub code: ErrorCode,
    pub message: String,
    pub hint: Option<String>,
}

impl Problem {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
        }
    }
}

impl From<&WslError> for Problem {
    fn from(error: &WslError) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
            hint: error.hint().map(str::to_owned),
        }
    }
}

impl From<&ClientError> for Problem {
    fn from(error: &ClientError) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
            hint: hint_for_code(error.code()).map(str::to_owned),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registration {
    NotRegistered,
    Managed { base_path: PathBuf },
    Foreign { problem: Problem },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistroFacts {
    pub name: String,
    pub registration: Result<Registration, Problem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonFacts {
    NotRunning,
    Unreachable(Problem),
    Running {
        version: String,
        protocol_version: String,
        state: Result<EngineState, Problem>,
        lazy_start: Option<bool>,
    },
}

impl DaemonFacts {
    pub fn engine_state(&self) -> Option<&EngineState> {
        match self {
            Self::Running {
                state: Ok(state), ..
            } => Some(state),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeFacts {
    pub name: String,
    pub state: Result<PipeState, String>,
    /// The executable name of the serving process, when known.
    pub server: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingFacts {
    Skipped(String),
    Answered(Ping),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerConfigFacts {
    pub path: PathBuf,
    pub creds_store: Option<String>,
    /// Includes per-registry overrides without keeping registry names or login data.
    pub uses_desktop_helper: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerCliFacts {
    /// Every `docker.exe` on PATH, in PATH order.
    pub on_path: Vec<PathBuf>,
    pub desktop_helper_on_path: bool,
    pub wisp_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerDesktopFacts {
    pub installed: Option<PathBuf>,
    /// Docker Desktop processes that run now.
    pub running: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishedPorts {
    pub reachable: usize,
    pub failed: Vec<std::net::SocketAddr>,
    pub udp: usize,
    pub other_protocol: usize,
    pub unsupported_address: usize,
    pub incomplete: usize,
}

impl PublishedPorts {
    pub fn skipped(&self) -> usize {
        self.udp + self.other_protocol + self.unsupported_address + self.incomplete
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindMounts {
    pub threshold_mib: u32,
    pub large: usize,
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub wsl: Result<WslInfo, Problem>,
    pub wsl_settings: Result<wisp_platform::wsl::settings::Settings, String>,
    pub inject_host_names: Option<bool>,
    pub gateway_override: bool,
    pub default_distro: Result<Option<String>, String>,
    pub distro: DistroFacts,
    pub config: Result<Vec<String>, Problem>,
    pub config_path: PathBuf,
    pub daemon: DaemonFacts,
    pub engine_pipe: PipeFacts,
    pub ping: PingFacts,
    pub bind_mounts: Option<BindMounts>,
    pub published_ports: Option<PublishedPorts>,
    pub firewall: Option<Vec<wisp_platform::firewall::FirewallProfile>>,
    pub disk: Result<wisp_core::disk::DiskReport, String>,
    pub context: Result<ContextReport, Problem>,
    pub docker_config: Result<DockerConfigFacts, Problem>,
    pub default_pipe: PipeFacts,
    pub docker_cli: DockerCliFacts,
    pub docker_desktop: DockerDesktopFacts,
}
