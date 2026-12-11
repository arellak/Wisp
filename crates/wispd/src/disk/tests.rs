use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{sync::watch, time::sleep};
use wisp_agent_proto::{FsUsage, TrimReport};
use wisp_core::{
    Config,
    disk::{DiskWarning, HostDrive},
};
use wisp_engine::relay::Activity;
use wisp_platform::{
    disk::SparseOutcome,
    engine::{RequestFuture, Transport},
};

use super::*;
use crate::{
    containers::{ActiveContainers, ContainerError},
    idle::{ContainerSource, IdleMonitor},
};

const GIB: u64 = 1 << 30;

#[derive(Debug, Default)]
struct World {
    installed: bool,
    sparse: bool,
    allocated: u64,
    used: u64,
    calls: Vec<&'static str>,
}

type Shared = Arc<Mutex<World>>;

fn call(world: &Shared, name: &'static str) {
    world.lock().unwrap().calls.push(name);
}

struct FakeEngine {
    state: watch::Sender<EngineState>,
    world: Shared,
}

struct FakeControl(Shared);

impl AgentControl for FakeControl {
    fn request(&self, request: Request) -> RequestFuture<'_> {
        Box::pin(async move {
            let mut world = self.0.lock().unwrap();
            match request {
                Request::Trim => {
                    world.calls.push("trim");
                    if world.sparse {
                        world.allocated = world.used + GIB / 4;
                    }
                    Ok(AgentReply::Trim(TrimReport {
                        path: "/".to_owned(),
                        trimmed_bytes: 1 << 40,
                        elapsed: Duration::from_millis(900),
                    }))
                }
                Request::FsUsage => Ok(AgentReply::FsUsage(FsUsage {
                    total_bytes: 1 << 40,
                    used_bytes: world.used,
                    available_bytes: (1 << 40) - world.used,
                })),
                other => panic!("unexpected request {other:?}"),
            }
        })
    }
}

impl EngineHost for FakeEngine {
    fn state(&self) -> EngineState {
        self.state.borrow().clone()
    }

    fn subscribe(&self) -> watch::Receiver<EngineState> {
        self.state.subscribe()
    }

    async fn refresh(&self) -> EngineState {
        self.state()
    }

    async fn start(&self) -> Result<(), HostError> {
        call(&self.world, "start");
        self.state.send_replace(EngineState::Running);
        Ok(())
    }

    async fn stop(&self) -> Result<(), HostError> {
        call(&self.world, "stop");
        self.state.send_replace(EngineState::Stopped);
        Ok(())
    }

    fn transport(&self) -> Option<Arc<dyn Transport>> {
        None
    }

    fn control(&self) -> Option<Arc<dyn AgentControl>> {
        (self.state() == EngineState::Running)
            .then(|| Arc::new(FakeControl(self.world.clone())) as Arc<dyn AgentControl>)
    }
}

struct FakeDisk(Shared);

impl DiskControl for FakeDisk {
    fn vhdx(&self) -> Result<Option<VhdxUsage>, DiskError> {
        let world = self.0.lock().unwrap();
        Ok(world.installed.then(|| VhdxUsage {
            path: PathBuf::from(r"C:\wisp\distro\ext4.vhdx"),
            logical_bytes: world.allocated.max(GIB),
            allocated_bytes: world.allocated,
            sparse: world.sparse,
        }))
    }

    fn host_drive(&self) -> Result<HostDrive, DiskError> {
        Ok(HostDrive {
            path: PathBuf::from(r"C:\"),
            free_bytes: 200 * GIB,
            total_bytes: 1 << 40,
        })
    }

    async fn ensure_sparse(&self) -> Result<SparseOutcome, DiskError> {
        let mut world = self.0.lock().unwrap();
        world.calls.push("ensure_sparse");
        if world.sparse {
            return Ok(SparseOutcome::AlreadySparse);
        }
        world.sparse = true;
        Ok(SparseOutcome::SetByWsl)
    }

    async fn compact(&self) -> Result<SparseOutcome, DiskError> {
        let mut world = self.0.lock().unwrap();
        world.calls.push("compact");
        world.allocated = world.used + GIB / 2;
        world.sparse = true;
        Ok(SparseOutcome::SetByWsl)
    }
}

fn service(world: World, state: EngineState) -> (DiskService<FakeEngine, FakeDisk>, Shared) {
    let world = Arc::new(Mutex::new(world));
    let engine = Arc::new(FakeEngine {
        state: watch::Sender::new(state),
        world: world.clone(),
    });
    (
        DiskService::new(engine, Arc::new(FakeDisk(world.clone()))),
        world,
    )
}

fn installed(sparse: bool) -> World {
    World {
        installed: true,
        sparse,
        allocated: 12 * GIB,
        used: 3 * GIB,
        calls: Vec::new(),
    }
}

fn calls(world: &Shared) -> Vec<&'static str> {
    world.lock().unwrap().calls.clone()
}

#[tokio::test]
async fn compacting_a_sparse_disk_trims_the_running_engine() {
    let (service, world) = service(installed(true), EngineState::Running);
    let result = service.compact().await.unwrap();
    assert_eq!(result.method, CompactMethod::Trim);
    assert_eq!(result.allocated_before, 12 * GIB);
    assert_eq!(result.allocated_after, 3 * GIB + GIB / 4);
    assert!(result.sparse);
    assert_eq!(calls(&world), ["trim"]);
}

#[tokio::test]
async fn compacting_a_sparse_disk_starts_a_stopped_engine_for_the_trim_and_stops_it_again() {
    let (service, world) = service(installed(true), EngineState::Stopped);
    let result = service.compact().await.unwrap();
    assert_eq!(result.method, CompactMethod::Trim);
    assert_eq!(calls(&world), ["start", "trim", "stop"]);
    assert_eq!(service.engine.state(), EngineState::Stopped);
}

#[tokio::test]
async fn a_non_sparse_disk_is_compacted_stopped_then_made_sparse() {
    let (service, world) = service(installed(false), EngineState::Running);
    let result = service.compact().await.unwrap();
    assert_eq!(result.method, CompactMethod::WslCompact);
    assert_eq!(result.released_bytes(), 12 * GIB - (3 * GIB + GIB / 2));
    assert!(result.sparse);
    assert_eq!(calls(&world), ["trim", "stop", "compact", "start"]);
    assert_eq!(service.engine.state(), EngineState::Running);
}

#[tokio::test]
async fn a_stopped_non_sparse_disk_stays_stopped() {
    let (service, world) = service(installed(false), EngineState::Stopped);
    service.compact().await.unwrap();
    assert_eq!(calls(&world), ["compact"]);
    assert_eq!(service.engine.state(), EngineState::Stopped);
}

struct NoContainers;

impl ContainerSource for NoContainers {
    async fn active(&self) -> Result<ActiveContainers, ContainerError> {
        Ok(ActiveContainers::default())
    }
}

/// GH-91 TC-2: the one-time compaction of an old disk is left to `wisp disk compact`.
#[tokio::test(start_paused = true)]
async fn an_idle_stop_trims_but_never_compacts() {
    let (service, world) = service(installed(false), EngineState::Running);
    let service = Arc::new(service);
    let idle_timeout = Duration::from_secs(15);
    let mut config = Config::default();
    config.engine.idle_timeout = idle_timeout;
    let config = watch::Sender::new(config);
    let idle = tokio::spawn(
        IdleMonitor::new(
            service.engine.clone(),
            Arc::new(Activity::default()),
            NoContainers,
            config.subscribe(),
            None,
        )
        .trim_before_stop(service.clone() as Arc<dyn DiskApi>)
        .run(),
    );
    sleep(idle_timeout * 3).await;
    assert_eq!(service.engine.state(), EngineState::Stopped);
    assert_eq!(calls(&world), ["trim", "stop"]);
    assert!(!world.lock().unwrap().sparse);
    idle.abort();
}

#[tokio::test]
async fn nothing_to_compact_before_the_install() {
    let (service, _) = service(World::default(), EngineState::NotInstalled);
    let err = service.compact().await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::DistroMissing);
}

#[tokio::test]
async fn trimming_needs_a_running_engine() {
    let (service, world) = service(installed(true), EngineState::Stopped);
    let err = service.trim_running().await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::EngineNotRunning);
    assert!(calls(&world).is_empty(), "a trim never starts the engine");
}

#[tokio::test]
async fn trim_reports_what_the_host_file_released() {
    let (service, _) = service(installed(true), EngineState::Running);
    let result = service.trim_running().await.unwrap();
    assert_eq!(result.discarded_bytes, 1 << 40);
    assert_eq!(result.elapsed_ms, 900);
    assert_eq!(result.released_bytes(), 12 * GIB - (3 * GIB + GIB / 4));
}

#[tokio::test]
async fn a_stopped_engine_reports_only_the_host_side() {
    let (service, _) = service(installed(false), EngineState::Stopped);
    let report = service.report().await.unwrap();
    assert_eq!(report.vhdx.unwrap().allocated_bytes, 12 * GIB);
    assert!(report.host.is_some());
    assert!(report.filesystem.is_none());
    assert!(report.docker.is_none());
    assert_eq!(report.warnings, [DiskWarning::NotSparse]);
}

#[tokio::test]
async fn a_running_engine_adds_ext4_usage_and_the_slack() {
    let (service, _) = service(installed(true), EngineState::Running);
    let report = service.report().await.unwrap();
    assert_eq!(report.filesystem.unwrap().used_bytes, 3 * GIB);
    assert_eq!(report.warnings, [DiskWarning::Slack { bytes: 9 * GIB }]);
}

#[tokio::test]
async fn the_upkeep_trims_only_while_running() {
    tokio::time::pause();
    let (service, world) = service(installed(false), EngineState::Stopped);
    let service = Arc::new(service);
    let task = spawn_maintenance(service.clone(), Duration::from_secs(60));
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert!(calls(&world).is_empty(), "no trim while stopped");

    service.engine.start().await.unwrap();
    tokio::time::sleep(Duration::from_secs(150)).await;
    assert_eq!(calls(&world), ["start", "trim", "trim"]);

    service.engine.stop().await.unwrap();
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(calls(&world).last(), Some(&"stop"));
    task.abort();
}
