mod agent;
pub mod carrier;
mod phases;
mod release;
mod supervisor;
mod transport;

use std::{future::Future, path::PathBuf, sync::Arc};

use tokio::sync::watch;
use wisp_core::{EngineState, ErrorCode, HasErrorCode};

pub use agent::{
    AgentConnector, AgentControl, AgentError, AgentInfo, AgentIo, AgentLink, AgentPhase,
    HostGateway, LinkTimings, RequestFuture,
};
pub use carrier::{AgentSettings, CarrierConnector, CarrierLink, StdioMuxTransport};
pub use release::Release;
pub use supervisor::{
    Anchor, AnchorExit, Backend, Installed, Launched, ParkedLaunch, Supervisor, Timeouts,
};
pub use transport::{
    ConnectFuture, EngineIo, EngineStream, Transport, TransportError, TransportKind,
};

use crate::wsl::WslError;

/// Whether a start launched the engine or found it running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    Launched,
    AlreadyRunning,
}

/// Owns the engine's lifecycle on one platform (ADR-007).
pub trait EngineHost: Send + Sync + 'static {
    fn state(&self) -> EngineState;

    fn subscribe(&self) -> watch::Receiver<EngineState>;

    /// Re-reads whether the engine image is installed, unless an operation is in progress.
    fn refresh(&self) -> impl Future<Output = EngineState> + Send;

    fn start(&self) -> impl Future<Output = Result<(), HostError>> + Send;

    /// Reserve a lazy start before dispatching it to a shared task. Hold the
    /// permit through start so an explicit stop cannot be overtaken by a
    /// delayed request. Maintenance operations may still queue starts.
    fn lazy_start_permit(&self) -> Option<impl Send + 'static> {
        (self.state() != EngineState::Stopping).then_some(())
    }

    fn stop(&self) -> impl Future<Output = Result<(), HostError>> + Send;

    /// Called only after explicit confirmation to discard the engine disk.
    fn erase(&self, _reinstall: bool) -> impl Future<Output = Result<(), HostError>> + Send {
        std::future::ready(Err(HostError::EraseUnsupported))
    }

    /// Like `start`, and tells whether this call launched the engine. The default reads the
    /// state first, which suits hosts whose operations cannot overlap.
    fn start_reporting(&self) -> impl Future<Output = Result<Started, HostError>> + Send {
        async {
            let started = if self.state() == EngineState::Running {
                Started::AlreadyRunning
            } else {
                Started::Launched
            };
            self.start().await?;
            Ok(started)
        }
    }

    /// Runs `operation` with the engine stopped and starts the engine again afterwards if it
    /// ran before. Starts and stops wait until it has finished. With `stop_running` false, an
    /// engine that runs once no other operation is in progress is left alone, and the result
    /// is `None` (GH-198). The default is not atomic and only suits hosts whose operations
    /// cannot overlap; `Supervisor` holds its operation lock throughout.
    fn with_stopped<T: Send>(
        &self,
        stop_running: bool,
        operation: impl Future<Output = T> + Send,
    ) -> impl Future<Output = Result<Option<T>, HostError>> + Send {
        async move {
            let was_running = self.state() == EngineState::Running;
            if was_running && !stop_running {
                return Ok(None);
            }
            self.stop().await?;
            let output = operation.await;
            if was_running {
                self.start().await?;
            }
            Ok(Some(output))
        }
    }

    /// Opens Docker API connections while the engine runs.
    fn transport(&self) -> Option<Arc<dyn Transport>>;

    /// Talks to the agent while the engine runs.
    fn control(&self) -> Option<Arc<dyn AgentControl>> {
        None
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("this engine does not support erasing its data")]
    EraseUnsupported,
    #[error("another engine operation is in progress")]
    EngineBusy,
    #[error("cannot verify a replacement engine image. The disk was kept")]
    NoReplacement,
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
            Self::EraseUnsupported => ErrorCode::NotImplemented,
            Self::EngineBusy => ErrorCode::EngineBusy,
            Self::NoReplacement => ErrorCode::DistroCorrupt,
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
