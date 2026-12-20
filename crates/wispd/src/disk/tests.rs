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
use wisp_engine::relay::RequestKind;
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
const TRIM_TIME: Duration = Duration::from_secs(1);
const COMPACT_TIME: Duration = Duration::from_secs(60);

#[derive(Default)]
struct World {
    installed: bool,
    sparse: bool,
    allocated: u64,
    used: u64,
    /// A Docker API client that uses the engine while it trims.
    client_during_trim: Option<Arc<Activity>>,
    /// Runs while the disk is measured, after `compact` read the engine state.
    during_measure: Option<Box<dyn FnOnce() + Send>>,
    calls: Vec<&'static str>,
}

type Shared = Arc<Mutex<World>>;

fn call(world: &Shared, name: &'static str) {
    world.lock().unwrap().calls.push(name);
}

/// Serializes its operations like `Supervisor` does.
struct FakeEngine {
    state: watch::Sender<EngineState>,
    world: Shared,
    operations: tokio::sync::Mutex<()>,
}

impl FakeEngine {
    fn launch(&self) -> Started {
        if self.state() == EngineState::Running {
            return Started::AlreadyRunning;
        }
        call(&self.world, "start");
        self.state.send_replace(EngineState::Running);
        Started::Launched
    }

    fn halt(&self) {
        if self.state() == EngineState::Stopped {
            return;
        }
        call(&self.world, "stop");
        self.state.send_replace(EngineState::Stopped);
    }
}

struct FakeControl(Shared);

impl AgentControl for FakeControl {
    fn request(&self, request: Request) -> RequestFuture<'_> {
        Box::pin(async move {
            if matches!(request, Request::Trim) {
                sleep(TRIM_TIME).await;
            }
            let mut world = self.0.lock().unwrap();
            match request {
                Request::Trim => {
                    world.calls.push("trim");
                    if let Some(client) = &world.client_during_trim {
                        drop(client.try_enter(RequestKind::Usage));
                    }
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
        self.start_reporting().await.map(drop)
    }

    async fn stop(&self) -> Result<(), HostError> {
        let _operation = self.operations.lock().await;
        self.halt();
        Ok(())
    }

    async fn start_reporting(&self) -> Result<Started, HostError> {
        let _operation = self.operations.lock().await;
        Ok(self.launch())
    }

    async fn with_stopped<T: Send>(
        &self,
        stop_running: bool,
        operation: impl Future<Output = T> + Send,
    ) -> Result<Option<T>, HostError> {
        let _operation = self.operations.lock().await;
        let was_running = self.state() == EngineState::Running;
        if was_running && !stop_running {
            return Ok(None);
        }
        self.halt();
        let output = operation.await;
        if was_running {
            self.launch();
        }
        Ok(Some(output))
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
        let during = self.0.lock().unwrap().during_measure.take();
        if let Some(during) = during {
            during();
        }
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
        call(&self.0, "compact");
        sleep(COMPACT_TIME).await;
        let mut world = self.0.lock().unwrap();
        world.calls.push("compacted");
        world.allocated = world.used + GIB / 2;
        world.sparse = true;
        Ok(SparseOutcome::SetByWsl)
    }
}

type Service = DiskService<FakeEngine, FakeDisk>;

fn service(world: World, state: EngineState) -> (Service, Shared) {
    let world = Arc::new(Mutex::new(world));
    let engine = Arc::new(FakeEngine {
        state: watch::Sender::new(state),
        world: world.clone(),
        operations: tokio::sync::Mutex::new(()),
    });
    let activity = Arc::new(Activity::default());
    (
        DiskService::new(engine, Arc::new(FakeDisk(world.clone())), activity),
        world,
    )
}

fn installed(sparse: bool) -> World {
    World {
        installed: true,
        sparse,
        allocated: 12 * GIB,
        used: 3 * GIB,
        client_during_trim: None,
        during_measure: None,
        calls: Vec::new(),
    }
}

fn calls(world: &Shared) -> Vec<&'static str> {
    world.lock().unwrap().calls.clone()
}

#[tokio::test]
async fn cancelling_a_disk_sample_keeps_its_blocking_lookup_single_flight() {
    let (service, world) = service(installed(true), EngineState::Running);
    let (began, started) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    world.lock().unwrap().during_measure = Some(Box::new(move || {
        let _ = began.send(());
        let _ = wait.blocking_recv();
    }));
    let mut first = service.sample();
    tokio::select! {
        signal = started => signal.unwrap(),
        _ = &mut first => panic!("the host disk lookup should still be blocked"),
    }
    drop(first);
    timeout(Duration::from_secs(5), async {
        assert!(service.sample().await.is_none());
        assert!(service.report().await.unwrap().vhdx.is_some());
    })
    .await
    .expect("background and manual queries must not wait for the abandoned sample");
    release.send(()).unwrap();
    drop(service.sampling.lock().await);
    assert!(service.sample().await.unwrap().filesystem.is_some());
}

#[tokio::test(start_paused = true)]
async fn compacting_a_sparse_disk_trims_the_running_engine() {
    let (service, world) = service(installed(true), EngineState::Running);
    let result = service.compact(RunningEngine::Stop).await.unwrap();
    assert_eq!(result.method, CompactMethod::Trim);
    assert_eq!(result.allocated_before, 12 * GIB);
    assert_eq!(result.allocated_after, 3 * GIB + GIB / 4);
    assert!(result.sparse);
    assert_eq!(calls(&world), ["trim"]);
}

#[tokio::test(start_paused = true)]
async fn compacting_a_sparse_disk_starts_a_stopped_engine_for_the_trim_and_stops_it_again() {
    let (service, world) = service(installed(true), EngineState::Stopped);
    let result = service.compact(RunningEngine::Stop).await.unwrap();
    assert_eq!(result.method, CompactMethod::Trim);
    assert_eq!(calls(&world), ["start", "trim", "stop"]);
    assert_eq!(service.engine.state(), EngineState::Stopped);
}

/// GH-90 TC-3.
#[tokio::test(start_paused = true)]
async fn an_engine_a_client_used_during_the_trim_keeps_running() {
    let (service, world) = service(installed(true), EngineState::Stopped);
    world.lock().unwrap().client_during_trim = Some(service.activity.clone());
    service.compact(RunningEngine::Stop).await.unwrap();
    assert_eq!(calls(&world), ["start", "trim"]);
    assert_eq!(service.engine.state(), EngineState::Running);
}

#[tokio::test(start_paused = true)]
async fn a_non_sparse_disk_is_compacted_stopped_then_made_sparse() {
    let (service, world) = service(installed(false), EngineState::Running);
    let result = service.compact(RunningEngine::Stop).await.unwrap();
    assert_eq!(result.method, CompactMethod::WslCompact);
    assert_eq!(result.released_bytes(), 12 * GIB - (3 * GIB + GIB / 2));
    assert!(result.sparse);
    assert_eq!(
        calls(&world),
        ["trim", "stop", "compact", "compacted", "start"],
    );
    assert_eq!(service.engine.state(), EngineState::Running);
}

/// GH-93: the CLI asked nobody because the engine was stopped, and a lazy start came first.
#[tokio::test(start_paused = true)]
async fn a_compaction_that_may_not_stop_the_engine_refuses_once_it_runs() {
    let (running, world) = service(installed(false), EngineState::Running);
    let err = running.compact(RunningEngine::Keep).await.unwrap_err();
    assert!(matches!(err, DiskServiceError::WouldStopEngine), "{err}");
    assert_eq!(err.code(), ErrorCode::Conflict);
    assert!(calls(&world).is_empty(), "{:?}", calls(&world));
    assert_eq!(running.engine.state(), EngineState::Running);

    let (stopped, world) = service(installed(false), EngineState::Stopped);
    stopped.compact(RunningEngine::Keep).await.unwrap();
    assert_eq!(calls(&world), ["compact", "compacted"]);
    let (sparse, world) = service(installed(true), EngineState::Running);
    sparse.compact(RunningEngine::Keep).await.unwrap();
    assert_eq!(
        calls(&world),
        ["trim"],
        "a sparse disk never stops the engine",
    );
}

/// GH-198: the engine was stopped when `compact` looked, and a lazy start completed while
/// the disk was measured.
#[tokio::test(start_paused = true)]
async fn a_compaction_that_may_not_stop_the_engine_refuses_a_lazy_start_that_came_first() {
    let (service, world) = service(installed(false), EngineState::Stopped);
    let engine = service.engine.clone();
    world.lock().unwrap().during_measure = Some(Box::new(move || {
        engine.launch();
    }));
    let err = service.compact(RunningEngine::Keep).await.unwrap_err();
    assert!(matches!(err, DiskServiceError::WouldStopEngine), "{err}");
    assert_eq!(calls(&world), ["start"], "no stop and no compaction");
    assert_eq!(service.engine.state(), EngineState::Running);
}

#[tokio::test(start_paused = true)]
async fn a_stopped_non_sparse_disk_stays_stopped() {
    let (service, world) = service(installed(false), EngineState::Stopped);
    service.compact(RunningEngine::Stop).await.unwrap();
    assert_eq!(calls(&world), ["compact", "compacted"]);
    assert_eq!(service.engine.state(), EngineState::Stopped);
}

/// GH-90 TC-1.
#[tokio::test(start_paused = true)]
async fn a_lazy_start_during_the_compaction_waits_for_it() {
    let (service, world) = service(installed(false), EngineState::Stopped);
    let service = Arc::new(service);
    let compaction = tokio::spawn({
        let service = service.clone();
        async move { service.compact(RunningEngine::Stop).await }
    });
    while !calls(&world).contains(&"compact") {
        tokio::task::yield_now().await;
    }
    let start = tokio::spawn({
        let engine = service.engine.clone();
        async move { engine.start().await }
    });
    sleep(COMPACT_TIME / 2).await;
    assert!(!start.is_finished());
    assert_eq!(service.engine.state(), EngineState::Stopped);
    compaction.await.unwrap().unwrap();
    start.await.unwrap().unwrap();
    assert_eq!(calls(&world), ["compact", "compacted", "start"]);
    assert_eq!(service.engine.state(), EngineState::Running);
}

/// GH-90 TC-2.
#[tokio::test(start_paused = true)]
async fn compaction_is_refused_while_the_engine_starts_or_stops() {
    for state in [EngineState::Starting, EngineState::Stopping] {
        let (service, world) = service(installed(false), state.clone());
        let err = service.compact(RunningEngine::Stop).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::EngineBusy, "{state}");
        assert!(calls(&world).is_empty(), "{state}: {:?}", calls(&world));
        assert_eq!(service.engine.state(), state);
    }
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
            service.activity.clone(),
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

#[tokio::test(start_paused = true)]
async fn nothing_to_compact_before_the_install() {
    let (service, _) = service(World::default(), EngineState::NotInstalled);
    let err = service.compact(RunningEngine::Stop).await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::DistroMissing);
}

#[tokio::test(start_paused = true)]
async fn trimming_needs_a_running_engine() {
    let (service, world) = service(installed(true), EngineState::Stopped);
    let err = service.trim_running().await.unwrap_err();
    assert_eq!(err.code(), ErrorCode::EngineNotRunning);
    assert!(calls(&world).is_empty(), "a trim never starts the engine");
}

#[tokio::test(start_paused = true)]
async fn trim_reports_what_the_host_file_released() {
    let (service, _) = service(installed(true), EngineState::Running);
    let result = service.trim_running().await.unwrap();
    assert_eq!(result.discarded_bytes, 1 << 40);
    assert_eq!(result.elapsed_ms, 900);
    assert_eq!(result.released_bytes(), 12 * GIB - (3 * GIB + GIB / 4));
}

#[tokio::test(start_paused = true)]
async fn a_stopped_engine_reports_only_the_host_side() {
    let (service, _) = service(installed(false), EngineState::Stopped);
    let report = service.report().await.unwrap();
    assert_eq!(report.vhdx.unwrap().allocated_bytes, 12 * GIB);
    assert!(report.host.is_some());
    assert!(report.filesystem.is_none());
    assert!(report.docker.is_none());
    assert_eq!(report.warnings, [DiskWarning::NotSparse]);
}

#[tokio::test(start_paused = true)]
async fn a_running_engine_adds_ext4_usage_and_the_slack() {
    let (service, _) = service(installed(true), EngineState::Running);
    let report = service.report().await.unwrap();
    assert_eq!(report.filesystem.unwrap().used_bytes, 3 * GIB);
    assert_eq!(report.warnings, [DiskWarning::Slack { bytes: 9 * GIB }]);
}

#[tokio::test(start_paused = true)]
async fn the_upkeep_trims_only_while_running() {
    let (service, world) = service(installed(false), EngineState::Stopped);
    let service = Arc::new(service);
    let task = spawn_maintenance(service.clone(), Duration::from_secs(60));
    sleep(Duration::from_secs(300)).await;
    assert!(calls(&world).is_empty(), "no trim while stopped");

    service.engine.start().await.unwrap();
    sleep(Duration::from_secs(150)).await;
    assert_eq!(calls(&world), ["start", "trim", "trim"]);

    service.engine.stop().await.unwrap();
    sleep(Duration::from_secs(300)).await;
    assert_eq!(calls(&world).last(), Some(&"stop"));
    task.abort();
}
