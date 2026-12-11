use std::{fmt, future::Future, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::Instant,
};
use wisp_core::{ErrorCode, HasErrorCode};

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

    fn shutdown(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = Result<(), AgentError>> + Send;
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
    #[error("the control channel to wisp-agent failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("the control channel to wisp-agent is not implemented yet")]
    Unimplemented,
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
            Self::Unimplemented => ErrorCode::NotImplemented,
        }
    }
}

/// Stands in until the wisp-agent control protocol is wired in: every start fails cleanly.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnimplementedAgent;

impl AgentConnector for UnimplementedAgent {
    type Link = UnimplementedAgent;

    fn connect(&self, _io: AgentIo) -> Self::Link {
        Self
    }
}

impl AgentLink for UnimplementedAgent {
    async fn handshake(&mut self, _deadline: Instant) -> Result<AgentInfo, AgentError> {
        Err(AgentError::Unimplemented)
    }

    async fn wait_ready(&mut self, _deadline: Instant) -> Result<(), AgentError> {
        Err(AgentError::Unimplemented)
    }

    async fn shutdown(&mut self, _timeout: Duration) -> Result<(), AgentError> {
        Ok(())
    }
}
