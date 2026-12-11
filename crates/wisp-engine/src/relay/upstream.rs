use std::{sync::Arc, time::Duration};

use tracing::info;
use wisp_platform::{
    EngineHost, HostError,
    engine::{EngineStream, TransportError},
};

use super::Upstream;

/// Whether a client may start the engine (`engine.lazy_start`) and how long it waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartPolicy {
    pub lazy_start: bool,
    pub deadline: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("Wisp engine is stopped. Run `wisp start`.")]
    Stopped,
    #[error("Wisp engine did not start: {0}")]
    StartFailed(#[source] HostError),
    #[error("Wisp engine did not start within {}s", .0.as_secs())]
    StartTimeout(Duration),
    #[error("cannot reach the Wisp engine: {0}")]
    Transport(#[from] TransportError),
}

impl UpstreamError {
    pub fn status(&self) -> u16 {
        match self {
            Self::Transport(_) => 502,
            Self::Stopped | Self::StartFailed(_) | Self::StartTimeout(_) => 503,
        }
    }
}

type PolicySource = Arc<dyn Fn() -> StartPolicy + Send + Sync>;

/// Connects through the engine's current transport, starting the engine on demand.
pub struct EngineUpstream<H> {
    engine: Arc<H>,
    policy: PolicySource,
}

impl<H: EngineHost> EngineUpstream<H> {
    pub fn new(engine: Arc<H>, policy: impl Fn() -> StartPolicy + Send + Sync + 'static) -> Self {
        Self {
            engine,
            policy: Arc::new(policy),
        }
    }

    /// The start runs in its own task, so a client that gives up does not cancel it for the
    /// others.
    async fn start(&self, deadline: Duration) -> Result<(), UpstreamError> {
        info!("a Docker API client is starting the engine");
        let engine = self.engine.clone();
        let start = tokio::spawn(async move { engine.start().await });
        match tokio::time::timeout(deadline, start).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(UpstreamError::StartFailed(e)),
            Ok(Err(_)) => Err(UpstreamError::Stopped),
            Err(_) => Err(UpstreamError::StartTimeout(deadline)),
        }
    }
}

impl<H: EngineHost> Upstream for EngineUpstream<H> {
    async fn connect(&self) -> Result<EngineStream, UpstreamError> {
        if let Some(transport) = self.engine.transport() {
            return Ok(transport.connect().await?);
        }
        let policy = (self.policy)();
        if !policy.lazy_start {
            return Err(UpstreamError::Stopped);
        }
        self.start(policy.deadline).await?;
        let transport = self
            .engine
            .transport()
            .ok_or(UpstreamError::Transport(TransportError::Closed))?;
        Ok(transport.connect().await?)
    }
}
