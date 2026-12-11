use std::{fmt, future::Future, io, pin::Pin};

use tokio::io::{AsyncRead, AsyncWrite};
use wisp_core::{ErrorCode, HasErrorCode};

/// A byte stream to dockerd inside the guest. `poll_shutdown` half-closes the write side.
pub trait EngineIo: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> EngineIo for T {}

pub type EngineStream = Box<dyn EngineIo>;

pub type ConnectFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EngineStream, TransportError>> + Send + 'a>>;

/// Opens connections to dockerd in the running engine (ADR-007, ADR-011).
pub trait Transport: Send + Sync + 'static {
    fn kind(&self) -> TransportKind;

    fn connect(&self) -> ConnectFuture<'_>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    HvSocket,
    StdioMux,
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::HvSocket => "hvsocket",
            Self::StdioMux => "stdio",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("the engine's control channel is closed")]
    Closed,
    #[error("cannot connect to the engine: {0}")]
    Connect(#[source] io::Error),
    #[error("cannot find the engine VM for Hyper-V sockets: {0}")]
    Discovery(String),
    #[error("Hyper-V sockets are not available on this platform")]
    Unsupported,
}

impl HasErrorCode for TransportError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Closed => ErrorCode::EngineNotRunning,
            Self::Connect(_) | Self::Discovery(_) => ErrorCode::EngineFailed,
            Self::Unsupported => ErrorCode::NotImplemented,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_use_the_config_names() {
        assert_eq!(TransportKind::HvSocket.to_string(), "hvsocket");
        assert_eq!(TransportKind::StdioMux.to_string(), "stdio");
    }
}
