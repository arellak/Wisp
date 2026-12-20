//! The engine's disk (GH-40): usage report, trim, compaction and the periodic upkeep.

mod df;
mod maintenance;

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use tokio::{
    sync::{Mutex, OwnedMutexGuard},
    time::{Instant, timeout},
};
use tracing::{info, warn};
use wisp_agent_proto::{Reply as AgentReply, Request};
use wisp_core::{
    EngineState, ErrorCode, HasErrorCode,
    disk::{
        CompactMethod, CompactResult, DiskReport, FilesystemUsage, RunningEngine, TrimResult,
        VhdxUsage,
    },
};
use wisp_engine::relay::Activity;
use wisp_ipc::ErrorPayload;
use wisp_platform::{
    EngineHost, HostError, Started,
    disk::{DiskControl, DiskError},
    engine::{AgentControl, AgentError},
};

use crate::{
    containers::{ContainerError, get_json},
    metrics::{DiskSampler, SampleFuture},
};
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

    fn compact(&self, running_engine: RunningEngine) -> DiskFuture<'_, CompactResult>;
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
    #[error("the engine is {0}; compact its disk once that has finished")]
    EngineChanging(EngineState),
    #[error("the engine is running now; compacting its disk would stop it and its containers")]
    WouldStopEngine,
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
            Self::Busy | Self::EngineChanging(_) => ErrorCode::EngineBusy,
            Self::WouldStopEngine => ErrorCode::Conflict,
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
    activity: Arc<Activity>,
    compacting: Mutex<()>,
    sampling: Arc<Mutex<()>>,
}

impl<H: EngineHost, D: DiskControl> DiskService<H, D> {
    pub fn new(engine: Arc<H>, disk: Arc<D>, activity: Arc<Activity>) -> Self {
        Self {
            engine,
            disk,
            activity,
            compacting: Mutex::new(()),
            sampling: Arc::default(),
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
        self.report_with(ReportMode::Full).await
    }

    async fn report_with(&self, mode: ReportMode) -> Result<DiskReport, DiskServiceError> {
        let disk = self.disk.clone();
        // Cancelling the async sample cannot interrupt a Windows filesystem call.
        // Keep the sampling permit with that work until both host lookups finish.
        let (vhdx, host, mode) = tokio::task::spawn_blocking(move || {
            disk.vhdx().map(|vhdx| (vhdx, disk.host_drive(), mode))
        })
        .await??;
        let host = match host {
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
            docker: match mode {
                ReportMode::Full => self.docker_usage().await,
                ReportMode::Sample(_permit) => None,
            },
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
    /// `RunningEngine::Keep` refuses to stop an engine that runs: it started after the client
    /// asked the user (GH-93).
    pub async fn compact(
        &self,
        running_engine: RunningEngine,
    ) -> Result<CompactResult, DiskServiceError> {
        let _compacting = self
            .compacting
            .try_lock()
            .map_err(|_| DiskServiceError::Busy)?;
        let state = self.engine.state();
        if matches!(state, EngineState::Starting | EngineState::Stopping) {
            return Err(DiskServiceError::EngineChanging(state));
        }
        let before = self.installed_vhdx().await?;
        let method = if before.sparse {
            self.trim_with_engine().await?;
            CompactMethod::Trim
        } else if state == EngineState::Running && running_engine == RunningEngine::Keep {
            return Err(DiskServiceError::WouldStopEngine);
        } else {
            self.compact_stopped(state == EngineState::Running, running_engine)
                .await?;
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

    async fn trim_with_engine(&self) -> Result<(), DiskServiceError> {
        let since = Instant::now();
        let started = self.engine.start_reporting().await?;
        if started == Started::Launched {
            info!("started the engine to trim its disk");
        }
        let trimmed = self.trim_running().await;
        if started == Started::Launched {
            self.stop_unless_used(since).await;
        }
        trimmed.map(drop)
    }

    /// A client that used the engine since `since` keeps it running; one that arrives during
    /// the stop waits for it and then starts the engine again.
    async fn stop_unless_used(&self, since: Instant) {
        let Some(quiesced) = self.activity.quiesce(since.elapsed()) else {
            info!("the engine was used during the trim, so it keeps running");
            return;
        };
        if let Err(e) = self.engine.stop().await {
            warn!(error = %e, "the engine did not stop after the trim");
        }
        drop(quiesced);
    }

    /// The whole stop, compaction and start runs under the engine's operation lock, so a client
    /// that starts the engine meanwhile waits for the compaction (GH-90). `RunningEngine::Keep`
    /// is checked again under that lock: a lazy start may have come first (GH-198).
    async fn compact_stopped(
        &self,
        running: bool,
        running_engine: RunningEngine,
    ) -> Result<(), DiskServiceError> {
        if running {
            if let Err(e) = self.trim_running().await {
                warn!(error = %e, "cannot trim before the compaction");
            }
            info!("stopping the engine to compact its disk");
        }
        let disk = self.disk.clone();
        let outcome = self
            .engine
            .with_stopped(running_engine == RunningEngine::Stop, async move {
                disk.compact().await
            })
            .await?
            .ok_or(DiskServiceError::WouldStopEngine)??;
        info!(?outcome, "sparse mode after the compaction");
        Ok(())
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

/// `docker system df` walks every volume and goes through the relay, where it counts as engine
/// use; the resource monitor's samples leave it out.
enum ReportMode {
    Full,
    Sample(OwnedMutexGuard<()>),
}

impl<H: EngineHost, D: DiskControl> DiskSampler for DiskService<H, D> {
    fn sample(&self) -> SampleFuture<'_> {
        Box::pin(async move {
            let permit = self.sampling.clone().try_lock_owned().ok()?;
            self.report_with(ReportMode::Sample(permit))
                .await
                .inspect_err(|e| warn!(error = %e, "cannot sample the engine disk"))
                .ok()
        })
    }
}

impl<H: EngineHost, D: DiskControl> DiskApi for DiskService<H, D> {
    fn usage(&self) -> DiskFuture<'_, DiskReport> {
        Box::pin(async move { self.report().await.map_err(|e| payload(&e)) })
    }

    fn trim(&self) -> DiskFuture<'_, TrimResult> {
        Box::pin(async move { self.trim_running().await.map_err(|e| payload(&e)) })
    }

    fn compact(&self, running_engine: RunningEngine) -> DiskFuture<'_, CompactResult> {
        Box::pin(async move {
            DiskService::compact(self, running_engine)
                .await
                .map_err(|e| payload(&e))
        })
    }
}

#[cfg(test)]
mod tests;
