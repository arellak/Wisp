mod agent;
pub mod carrier;
mod release;
mod supervisor;
mod transport;

use std::{future::Future, path::PathBuf, sync::Arc};

use tokio::sync::watch;
use wisp_core::{EngineState, ErrorCode, HasErrorCode};

pub use agent::{
    AgentConnector, AgentControl, AgentError, AgentInfo, AgentIo, AgentLink, AgentPhase,
    RequestFuture,
};
pub use carrier::{AgentSettings, CarrierConnector, CarrierLink, StdioMuxTransport};
pub use release::Release;
pub use supervisor::{Anchor, AnchorExit, Backend, Installed, Launched, Supervisor, Timeouts};
pub use transport::{
    ConnectFuture, EngineIo, EngineStream, Transport, TransportError, TransportKind,
};

use crate::wsl::WslError;

/// Owns the engine's lifecycle on one platform (ADR-007).
pub trait EngineHost: Send + Sync + 'static {
    fn state(&self) -> EngineState;

    fn subscribe(&self) -> watch::Receiver<EngineState>;

    /// Re-reads whether the engine image is installed, unless an operation is in progress.
    fn refresh(&self) -> impl Future<Output = EngineState> + Send;

    fn start(&self) -> impl Future<Output = Result<(), HostError>> + Send;

    fn stop(&self) -> impl Future<Output = Result<(), HostError>> + Send;

    /// Opens Docker API connections while the engine runs.
    fn transport(&self) -> Option<Arc<dyn Transport>>;

    /// Talks to the agent while the engine runs.
    fn control(&self) -> Option<Arc<dyn AgentControl>> {
        None
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Wsl(#[from] WslError),
    #[error(transparent)]
    Agent(#[from] AgentError),
    #[error(
        "the engine image {} is missing; reinstall Wisp to restore it",
        path.display()
    )]
    BundleMissing { path: PathBuf },
    #[error("cannot read the engine image {}: {source}", path.display())]
    BundleUnreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot prepare {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the engine process exited unexpectedly ({0})")]
    AnchorExited(AnchorExit),
    #[error("the upgrade to {expected} did not apply: the distro reports {found}")]
    UpgradeMismatch { expected: Release, found: String },
}

impl HasErrorCode for HostError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Wsl(e) => e.code(),
            Self::Agent(e) => e.code(),
            Self::BundleMissing { .. } => ErrorCode::DistroMissing,
            Self::BundleUnreadable { .. } | Self::UpgradeMismatch { .. } => {
                ErrorCode::DistroCorrupt
            }
            Self::Io { .. } => ErrorCode::Io,
            Self::AnchorExited(_) => ErrorCode::EngineFailed,
        }
    }
}

impl HostError {
    pub fn to_state(&self) -> EngineState {
        EngineState::Failed {
            code: self.code(),
            message: self.to_string(),
        }
    }
}
