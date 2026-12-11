//! The engine's disk (GH-40): usage report, trim, compaction and the periodic upkeep.

mod df;
mod maintenance;

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use tokio::{sync::Mutex, time::timeout};
use tracing::{info, warn};
use wisp_agent_proto::{Reply as AgentReply, Request};
use wisp_core::{
    EngineState, ErrorCode, HasErrorCode,
    disk::{CompactMethod, CompactResult, DiskReport, FilesystemUsage, TrimResult, VhdxUsage},
};
use wisp_ipc::ErrorPayload;
use wisp_platform::{
    EngineHost, HostError,
    disk::{DiskControl, DiskError},
    engine::{AgentControl, AgentError},
};

use crate::containers::{ContainerError, get_json};
use df::{SYSTEM_DF_PATH, SystemDf};
pub use maintenance::{TRIM_INTERVAL, spawn_maintenance};

/// A fresh mount trims all free space once, which takes seconds on a large disk.
const TRIM_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// `docker system df` walks every volume.
const USAGE_TIMEOUT: Duration = Duration::from_secs(60);

pub type DiskFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ErrorPayload>> + Send + 'a>>;

/// What the `disk_*` IPC methods need from the daemon.
pub trait DiskApi: Send + Sync + 'static {
    fn usage(&self) -> DiskFuture<'_, DiskReport>;

    fn trim(&self) -> DiskFuture<'_, TrimResult>;

    fn compact(&self) -> DiskFuture<'_, CompactResult>;
}

#[derive(Debug, thiserror::Error)]
pub enum DiskServiceError {
    #[error(transparent)]
    Disk(#[from] DiskError),
    #[error("the engine is not installed yet")]
    NotInstalled,
    #[error("the engine is not running; start it to trim its disk")]
    NotRunning,
    #[error(transparent)]
    Agent(#[from] AgentError),
    #[error("wisp-agent did not finish the trim within {} min", .0.as_secs() / 60)]
    TrimTimeout(Duration),
    #[error("wisp-agent answered {0} with something else")]
    UnexpectedReply(&'static str),
    #[error(transparent)]
    Engine(#[from] HostError),
    #[error("a disk compaction is already running")]
    Busy,
    #[error("the disk check failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

impl HasErrorCode for DiskServiceError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Disk(e) => e.code(),
            Self::NotInstalled => ErrorCode::DistroMissing,
            Self::NotRunning => ErrorCode::EngineNotRunning,
            Self::Agent(e) => e.code(),
            Self::TrimTimeout(_) | Self::UnexpectedReply(_) => ErrorCode::EngineFailed,
            Self::Engine(e) => e.code(),
            Self::Busy => ErrorCode::EngineBusy,
            Self::Task(_) => ErrorCode::Internal,
        }
    }
}

fn payload(error: &DiskServiceError) -> ErrorPayload {
    ErrorPayload::from_error(error)
}

#[derive(Debug, thiserror::Error)]
enum DfError {
    #[error(transparent)]
    Docker(#[from] ContainerError),
    #[error("no answer within {}s", USAGE_TIMEOUT.as_secs())]
    Timeout,
}

pub struct DiskService<H, D> {
    engine: Arc<H>,
    disk: Arc<D>,
    compacting: Mutex<()>,
}

impl<H: EngineHost, D: DiskControl> DiskService<H, D> {
    pub fn new(engine: Arc<H>, disk: Arc<D>) -> Self {
        Self {
            engine,
            disk,
            compacting: Mutex::new(()),
        }
    }

    pub fn disk(&self) -> &Arc<D> {
        &self.disk
    }

    async fn vhdx(&self) -> Result<Option<VhdxUsage>, DiskServiceError> {
        let disk = self.disk.clone();
        Ok(tokio::task::spawn_blocking(move || disk.vhdx()).await??)
    }

    async fn installed_vhdx(&self) -> Result<VhdxUsage, DiskServiceError> {
        self.vhdx().await?.ok_or(DiskServiceError::NotInstalled)
    }

    pub async fn report(&self) -> Result<DiskReport, DiskServiceError> {
        let vhdx = self.vhdx().await?;
        let disk = self.disk.clone();
        let host = match tokio::task::spawn_blocking(move || disk.host_drive()).await? {
            Ok(host) => Some(host),
            Err(e) => {
                warn!(error = %e, "cannot read the free space of the Wisp drive");
                None
            }
        };
        let mut report = DiskReport {
            vhdx,
            host,
            filesystem: self.filesystem().await,
            docker: self.docker_usage().await,
            warnings: Vec::new(),
        };
        report.assess();
        Ok(report)
    }

    async fn filesystem(&self) -> Option<FilesystemUsage> {
        let control = self.engine.control()?;
        match timeout(USAGE_TIMEOUT, control.request(Request::FsUsage)).await {
            Ok(Ok(AgentReply::FsUsage(usage))) => Some(FilesystemUsage {
                total_bytes: usage.total_bytes,
                used_bytes: usage.used_bytes,
                available_bytes: usage.available_bytes,
            }),
            Ok(Ok(other)) => {
                warn!(reply = ?other, "unexpected reply to fs_usage");
                None
            }
            Ok(Err(e)) => {
                warn!(error = %e, "cannot read the engine's filesystem usage");
                None
            }
            Err(_) => {
                warn!("wisp-agent did not answer fs_usage in time");
                None
            }
        }
    }

    async fn docker_usage(&self) -> Option<wisp_core::disk::DockerUsage> {
        let transport = self.engine.transport()?;
        let read = async {
            let stream = transport.connect().await.map_err(ContainerError::from)?;
            get_json::<_, SystemDf>(stream, SYSTEM_DF_PATH)
                .await
                .map_err(DfError::from)
        };
        match timeout(USAGE_TIMEOUT, read)
            .await
            .unwrap_or(Err(DfError::Timeout))
        {
            Ok(df) => Some(df.summarize()),
            Err(e) => {
                warn!(error = %e, "cannot read docker system df");
                None
            }
        }
    }

    pub async fn trim_running(&self) -> Result<TrimResult, DiskServiceError> {
        let control = self.engine.control().ok_or(DiskServiceError::NotRunning)?;
        let before = self.installed_vhdx().await?.allocated_bytes;
        let report = request_trim(control.as_ref()).await?;
        let after = self.installed_vhdx().await?.allocated_bytes;
        let result = TrimResult {
            discarded_bytes: report.trimmed_bytes,
            elapsed_ms: u64::try_from(report.elapsed.as_millis()).unwrap_or(u64::MAX),
            allocated_before: before,
            allocated_after: after,
        };
        info!(
            released = result.released_bytes(),
            allocated = after,
            elapsed_ms = result.elapsed_ms,
            "trimmed the engine disk",
        );
        Ok(result)
    }

    /// A sparse disk gives freed blocks back when ext4 trims them, so compaction is a trim on a
    /// running engine. `wsl --manage --compact` only takes non-sparse disks and needs the distro
    /// stopped; afterwards the disk is detached, so sparse mode can be set the supported way.
    pub async fn compact(&self) -> Result<CompactResult, DiskServiceError> {
        let _compacting = self
            .compacting
            .try_lock()
            .map_err(|_| DiskServiceError::Busy)?;
        let before = self.installed_vhdx().await?;
        let was_running = self.engine.state() == EngineState::Running;
        let method = if before.sparse {
            self.trim_with_engine(was_running).await?;
            CompactMethod::Trim
        } else {
            self.compact_stopped(was_running).await?;
            CompactMethod::WslCompact
        };
        let after = self.installed_vhdx().await?;
        let result = CompactResult {
            method,
            allocated_before: before.allocated_bytes,
            allocated_after: after.allocated_bytes,
            sparse: after.sparse,
        };
        info!(
            ?method,
            released = result.released_bytes(),
            allocated = after.allocated_bytes,
            sparse = after.sparse,
            "compacted the engine disk",
        );
        Ok(result)
    }

    async fn trim_with_engine(&self, was_running: bool) -> Result<(), DiskServiceError> {
        if !was_running {
            info!("starting the engine to trim its disk");
            self.engine.start().await?;
        }
        let trimmed = self.trim_running().await;
        if !was_running && let Err(e) = self.engine.stop().await {
            warn!(error = %e, "the engine did not stop after the trim");
        }
        trimmed.map(drop)
    }

    /// Stopping the engine already compacts a disk that is not sparse (`WslBackend::halt`);
    /// a disk that was stopped all along is compacted here.
    async fn compact_stopped(&self, was_running: bool) -> Result<(), DiskServiceError> {
        if was_running {
            if let Err(e) = self.trim_running().await {
                warn!(error = %e, "cannot trim before the compaction");
            }
            info!("stopping the engine to compact its disk");
            self.engine.stop().await?;
        }
        let compacted = if self.installed_vhdx().await?.sparse {
            Ok(())
        } else {
            self.disk.compact().await.map(|outcome| {
                info!(?outcome, "sparse mode after the compaction");
            })
        };
        if was_running {
            self.engine.start().await?;
        }
        Ok(compacted?)
    }
}

async fn request_trim(
    control: &dyn AgentControl,
) -> Result<wisp_agent_proto::TrimReport, DiskServiceError> {
    match timeout(TRIM_TIMEOUT, control.request(Request::Trim)).await {
        Ok(Ok(AgentReply::Trim(report))) => Ok(report),
        Ok(Ok(_)) => Err(DiskServiceError::UnexpectedReply("trim")),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(DiskServiceError::TrimTimeout(TRIM_TIMEOUT)),
    }
}

impl<H: EngineHost, D: DiskControl> DiskApi for DiskService<H, D> {
    fn usage(&self) -> DiskFuture<'_, DiskReport> {
        Box::pin(async move { self.report().await.map_err(|e| payload(&e)) })
    }

    fn trim(&self) -> DiskFuture<'_, TrimResult> {
        Box::pin(async move { self.trim_running().await.map_err(|e| payload(&e)) })
    }

    fn compact(&self) -> DiskFuture<'_, CompactResult> {
        Box::pin(async move { DiskService::compact(self).await.map_err(|e| payload(&e)) })
    }
}

#[cfg(test)]
mod tests;
