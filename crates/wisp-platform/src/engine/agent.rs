use std::{fmt, future::Future, pin::Pin, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::Instant,
};
use wisp_agent_proto::{AgentErrorCode, ProtocolVersion, Reply, Request, StartTimings};
use wisp_core::{ErrorCode, HasErrorCode, resources::ResourcesError};

use super::{Transport, TransportError};

/// The anchor process's stdio, which carries the control channel to wisp-agent (ADR-011).
pub struct AgentIo {
    pub to_agent: Box<dyn AsyncWrite + Send + Unpin>,
    pub from_agent: Box<dyn AsyncRead + Send + Unpin>,
}

impl fmt::Debug for AgentIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentIo").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInfo {
    pub version: String,
}

/// How the agent's part of a start went, for the start's log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkTimings {
    /// The agent's `ready` arrived.
    pub ready_at: Instant,
    /// Counted from the agent's receipt of `config`.
    pub agent: Option<StartTimings>,
}

/// One conversation with a freshly started wisp-agent.
pub trait AgentLink: Send + 'static {
    fn handshake(
        &mut self,
        deadline: Instant,
    ) -> impl Future<Output = Result<AgentInfo, AgentError>> + Send;

    fn wait_ready(
        &mut self,
        deadline: Instant,
    ) -> impl Future<Output = Result<(), AgentError>> + Send;

    /// A terminal failure after readiness, even if the anchor is alive.
    /// A transient component restart must leave this pending.
    fn failure(&mut self) -> impl Future<Output = AgentError> + Send {
        std::future::pending()
    }

    fn shutdown(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = Result<(), AgentError>> + Send;

    /// The Docker API data path, once the agent is ready.
    fn transport(&self) -> Option<Arc<dyn Transport>> {
        None
    }

    /// Requests to the running agent, once it is ready.
    fn control(&self) -> Option<Arc<dyn AgentControl>> {
        None
    }

    /// Once the agent is ready.
    fn timings(&self) -> Option<LinkTimings> {
        None
    }
}

pub type RequestFuture<'a> = Pin<Box<dyn Future<Output = Result<Reply, AgentError>> + Send + 'a>>;

/// The address for automatic Docker aliases on new requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostGateway {
    /// Let dockerd expand its configured host-gateway address.
    Configured,
    /// Use a verified Windows address that dockerd did not receive at startup.
    Updated(std::net::Ipv4Addr),
    /// No Windows address has been verified for the current network.
    Unavailable,
}

/// Sends control requests (docs/agent-protocol.md) to a running agent.
pub trait AgentControl: Send + Sync + 'static {
    fn request(&self, request: Request) -> RequestFuture<'_>;

    fn host_gateway(&self) -> HostGateway {
        HostGateway::Configured
    }

    /// The VM's `MemTotal` from the agent's `hello`.
    fn vm_memory(&self) -> Option<u64> {
        None
    }

    /// The protocol version from the agent's `hello`, which decides the requests it knows.
    fn protocol_version(&self) -> Option<ProtocolVersion> {
        None
    }
}

pub trait AgentConnector: Send + Sync + 'static {
    type Link: AgentLink;

    fn connect(&self, io: AgentIo) -> Self::Link;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPhase {
    Handshake,
    Ready,
    Shutdown,
}

impl fmt::Display for AgentPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Handshake => "say hello",
            Self::Ready => "become ready",
            Self::Shutdown => "shut down",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("wisp-agent did not {phase} within {}s", after.as_secs_f32())]
    Timeout { phase: AgentPhase, after: Duration },
    #[error("wisp-agent closed the control channel")]
    Closed,
    #[error("wisp-agent sent something unexpected: {0}")]
    Protocol(String),
    #[error("wisp-agent reported a failure: {0}")]
    Failed(String),
    #[error("wisp-agent reported a failure: {0}")]
    Agent(#[source] wisp_agent_proto::AgentError),
    #[error("the control channel to wisp-agent failed: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Resources(#[from] ResourcesError),
}

impl HasErrorCode for AgentError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Timeout {
                phase: AgentPhase::Handshake | AgentPhase::Ready,
                ..
            } => ErrorCode::EngineStartTimeout,
            Self::Timeout { .. } | Self::Failed(_) | Self::Closed | Self::Io(_) => {
                ErrorCode::EngineFailed
            }
            Self::Protocol(_) => ErrorCode::AgentProtocol,
            Self::Agent(e) => match e.code {
                AgentErrorCode::InvalidArgument => ErrorCode::ConfigInvalid,
                AgentErrorCode::NotImplemented => ErrorCode::NotImplemented,
                AgentErrorCode::Protocol => ErrorCode::AgentProtocol,
                AgentErrorCode::NotReady
                | AgentErrorCode::Unsupported
                | AgentErrorCode::Io
                | AgentErrorCode::Internal => ErrorCode::EngineFailed,
            },
            Self::Transport(e) => e.code(),
            Self::Resources(_) => ErrorCode::ConfigInvalid,
        }
    }
}
