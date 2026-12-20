//! Engine limits and stats (#38): applies `[resources]` to a running engine without a
//! restart, watches the `oom_kill` counter and answers `get_stats`. Also runs the memory
//! reclaim that `reclaim::ReclaimScheduler` asks for (#39).

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    sync::watch,
    time::{Instant, MissedTickBehavior, interval_at, sleep, timeout},
};
use tracing::{debug, info, trace, warn};
use wisp_agent_proto::{Limits, ReclaimMode, Reply as AgentReply, Request, Stats};
use wisp_core::{
    Config, EngineState,
    resources::{EngineStats, OomEvent, OomScope, ReclaimRecord, ResourcesConfig, ResourcesError},
};
use wisp_engine::relay::Activity;
use wisp_ipc::{Event, EventBus};
use wisp_platform::{
    EngineHost,
    engine::{AgentControl, AgentError},
};

use crate::reclaim::{ReclaimScheduler, Snapshot, Trigger};

/// Runs while the engine runs, also without IPC subscribers: it drives the `oom` event, the
/// tray's memory and the reclaim (see "The engine poll" in docs/ipc.md, GH-96).
const STATS_POLL: Duration = Duration::from_secs(10);
const STATS_TIMEOUT: Duration = Duration::from_secs(5);
/// WSL hands freed pages back to Windows within 2–6 s (ADR-012).
const WORKING_SET_DELAY: Duration = Duration::from_secs(10);

pub type WorkingSetReader = fn() -> Option<u64>;

fn vmmem_working_set() -> Option<u64> {
    match wisp_platform::vm_memory::vm_working_set() {
        Ok(bytes) => bytes,
        Err(e) => {
            debug!(error = %e, "cannot read the vmmemWSL working set");
            None
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

const MIB: u64 = 1 << 20;

/// The engine's memory from the last stats poll, rounded to MiB so the tray only redraws when
/// the shown value changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineMemory {
    pub current: u64,
    pub max: Option<u64>,
}

impl EngineMemory {
    fn of(stats: &Stats) -> Self {
        Self {
            current: (stats.memory.current + MIB / 2) / MIB * MIB,
            max: stats.memory.max,
        }
    }
}

/// What wispd knows about the engine's resources between requests.
#[derive(Debug, Default)]
pub struct ResourceState {
    inner: Mutex<Known>,
    memory: watch::Sender<Option<EngineMemory>>,
    pub usage: watch::Sender<Option<UsageSample>>,
}

#[derive(Debug, Clone, Copy)]
pub struct UsageSample {
    pub at: Instant,
    pub cpu_usec: u64,
    pub memory: u64,
}

#[derive(Debug, Default, Clone, Copy)]
struct Known {
    vm_memory: Option<u64>,
    last_reclaim: Option<ReclaimRecord>,
}

impl ResourceState {
    fn lock(&self) -> std::sync::MutexGuard<'_, Known> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The VM's memory from the last engine start, also while the engine is stopped.
    pub fn vm_memory(&self) -> Option<u64> {
        self.lock().vm_memory
    }

    /// No reading before the first successful poll, after a failed poll or between runs.
    pub fn engine_memory(&self) -> watch::Receiver<Option<EngineMemory>> {
        self.memory.subscribe()
    }

    fn set_engine_memory(&self, memory: Option<EngineMemory>) {
        self.memory
            .send_if_modified(|known| std::mem::replace(known, memory) != memory);
    }

    pub fn set_vm_memory(&self, vm_memory: Option<u64>) {
        if vm_memory.is_some() {
            self.lock().vm_memory = vm_memory;
        }
    }

    #[cfg(test)]
    pub fn last_reclaim(&self) -> Option<ReclaimRecord> {
        self.lock().last_reclaim
    }

    fn record_reclaim(&self, record: ReclaimRecord) {
        self.lock().last_reclaim = Some(record);
    }

    fn record_working_set_after(&self, at: u64, working_set: Option<u64>) {
        let mut known = self.lock();
        if let Some(record) = known.last_reclaim.as_mut().filter(|r| r.at == at) {
            record.vm_working_set_after = working_set;
        }
    }

    /// Checks `resources` against the VM's size, when it is known.
    pub fn check(&self, resources: &ResourcesConfig) -> Result<Limits, ResourcesError> {
        resources.limits(self.vm_memory())
    }

    pub fn engine_stats(&self, stats: &Stats) -> EngineStats {
        let known = *self.lock();
        EngineStats {
            memory_current: stats.memory.current,
            memory_max: stats.memory.max,
            memory_file: stats.memory.file,
            vm_memory: known.vm_memory,
            oom_kills: stats.memory.oom_kill,
            cpu_usage_usec: stats.cpu.usage_usec,
            cpu_throttled_usec: stats.cpu.throttled_usec,
            last_reclaim: known.last_reclaim,
            lazy_start: None,
        }
    }
}

pub async fn request_stats(control: &dyn AgentControl) -> Result<Stats, AgentError> {
    match control.request(Request::Stats).await? {
        AgentReply::Stats(stats) => Ok(stats),
        other => Err(AgentError::Protocol(format!(
            "unexpected reply to stats: {other:?}",
        ))),
    }
}

/// Counts OOM kills of one engine run: `memory.events` starts at 0 with each new `/wisp`.
#[derive(Debug, Default)]
pub struct OomWatch {
    seen: u64,
    seen_local: u64,
}

impl OomWatch {
    pub fn observe(&mut self, stats: &Stats) -> Option<OomEvent> {
        let total = stats.memory.oom_kill;
        let scope = match stats.memory.local_oom {
            None => OomScope::Unknown,
            Some(local) if local > self.seen_local => OomScope::Engine,
            Some(_) => OomScope::Container,
        };
        if let Some(local) = stats.memory.local_oom {
            self.seen_local = local;
        }
        if total <= self.seen {
            self.seen = self.seen.min(total);
            return None;
        }
        let event = OomEvent {
            kills: total - self.seen,
            total,
            memory_max: stats.memory.max,
            scope,
        };
        self.seen = total;
        Some(event)
    }
}

// The snapshot carries the engine cap even when a descendant hit a lower
// limit. Including that value on every warning misidentifies the cause.
fn oom_warning(event: OomEvent) -> (&'static str, Option<u64>) {
    match event.scope {
        OomScope::Engine => (
            "the kernel killed processes at the engine limit (resources.memory_max)",
            event.memory_max,
        ),
        OomScope::Container => (
            "the kernel killed processes at a container's own memory limit",
            None,
        ),
        OomScope::Unknown => ("the kernel killed processes due to memory pressure", None),
    }
}

pub struct ResourceMonitor<H> {
    engine: Arc<H>,
    config: watch::Receiver<Config>,
    state: Arc<ResourceState>,
    events: EventBus,
    activity: Arc<Activity>,
    working_set: WorkingSetReader,
}

impl<H: EngineHost> ResourceMonitor<H> {
    pub fn new(
        engine: Arc<H>,
        config: watch::Receiver<Config>,
        state: Arc<ResourceState>,
        events: EventBus,
        activity: Arc<Activity>,
    ) -> Self {
        Self {
            engine,
            config,
            state,
            events,
            activity,
            working_set: vmmem_working_set,
        }
    }

    #[cfg(test)]
    fn with_working_set(mut self, reader: WorkingSetReader) -> Self {
        self.working_set = reader;
        self
    }

    pub async fn run(mut self) {
        let mut states = self.engine.subscribe();
        loop {
            if states
                .wait_for(|state| *state == EngineState::Running)
                .await
                .is_err()
            {
                return;
            }
            let Some(control) = self.engine.control() else {
                if states.changed().await.is_err() {
                    return;
                }
                continue;
            };
            // A whole restart can collapse into a single Running notification (GH-313).
            // Drop even a pending request and reacquire the control on every transition.
            let changed = tokio::select! {
                biased;
                changed = states.changed() => changed.is_ok(),
                () = self.watch_running(control.as_ref()) => false,
            };
            self.state.set_engine_memory(None);
            if !changed {
                return;
            }
        }
    }

    async fn watch_running(&mut self, control: &dyn AgentControl) {
        self.state.set_vm_memory(control.vm_memory());
        let mut resources = self.config.borrow_and_update().resources.clone();
        let mut applied = None;
        self.apply(control, &resources, &mut applied).await;
        let mut oom = OomWatch::default();
        let mut scheduler = ReclaimScheduler::new(Instant::now());
        let mut ticker = interval_at(Instant::now() + STATS_POLL, STATS_POLL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                changed = self.config.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let current = self.config.borrow_and_update().resources.clone();
                    if current != resources {
                        resources = current;
                        self.apply(control, &resources, &mut applied).await;
                    }
                    continue;
                }
            }
            let started = Instant::now();
            let Ok(polled) = timeout(STATS_TIMEOUT, request_stats(control)).await else {
                self.state.set_engine_memory(None);
                warn!("wisp-agent did not answer the engine stats poll in time");
                continue;
            };
            trace!(
                elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
                "engine poll",
            );
            match polled {
                Ok(stats) => {
                    self.state.set_engine_memory(Some(EngineMemory::of(&stats)));
                    if self.state.usage.receiver_count() > 0 {
                        let _ = self.state.usage.send(Some(UsageSample {
                            at: Instant::now(),
                            cpu_usec: stats.cpu.usage_usec,
                            memory: stats.memory.current,
                        }));
                    }
                    if let Some(event) = oom.observe(&stats) {
                        let (message, memory_max) = oom_warning(event);
                        warn!(
                            kills = event.kills,
                            total = event.total,
                            scope = ?event.scope,
                            memory_max,
                            "{message}",
                        );
                        self.events.publish(Event::Oom(event));
                    }
                    let snapshot = Snapshot {
                        now: Instant::now(),
                        usage: self.activity.usage(),
                        reclaimable: stats.memory.file.saturating_sub(stats.memory.file_mapped),
                    };
                    let mode = self.config.borrow().resources.reclaim;
                    if let Some(trigger) = scheduler.decide(mode, &snapshot) {
                        self.reclaim(control, trigger).await;
                    }
                }
                Err(e) => {
                    self.state.set_engine_memory(None);
                    warn!(error = %e, "cannot read the engine's stats");
                }
            }
        }
    }

    async fn reclaim(&self, control: &dyn AgentControl, trigger: Trigger) {
        let read = self.working_set;
        let before = tokio::task::spawn_blocking(read).await.ok().flatten();
        let report = match control.request(Request::Reclaim(ReclaimMode::Light)).await {
            Ok(AgentReply::Reclaim(report)) => report,
            Ok(other) => {
                warn!(reply = ?other, "unexpected reply to reclaim");
                return;
            }
            Err(e) => {
                warn!(error = %e, "memory reclaim failed");
                return;
            }
        };
        let record = ReclaimRecord {
            at: unix_now(),
            memory_before: report.memory_before,
            memory_after: report.memory_after,
            vm_working_set_before: before,
            vm_working_set_after: None,
        };
        info!(
            ?trigger,
            requested = report.requested_bytes,
            memory_before = report.memory_before,
            memory_after = report.memory_after,
            reclaimed = record.reclaimed(),
            "reclaimed the engine's page cache",
        );
        self.state.record_reclaim(record);
        let state = self.state.clone();
        tokio::spawn(async move {
            sleep(WORKING_SET_DELAY).await;
            let after = tokio::task::spawn_blocking(read).await.ok().flatten();
            info!(
                vm_working_set_before = before,
                vm_working_set_after = after,
                "vmmemWSL after the reclaim; it includes the user's other WSL distros",
            );
            state.record_working_set_after(record.at, after);
        });
    }

    /// Sends the limits for `resources` unless the agent already has them. A config that does
    /// not fit this VM keeps the limits in place.
    async fn apply(
        &self,
        control: &dyn AgentControl,
        resources: &ResourcesConfig,
        applied: &mut Option<Limits>,
    ) {
        let limits = match self.state.check(resources) {
            Ok(limits) => limits,
            Err(e) => {
                warn!(error = %e, "the [resources] settings do not fit this VM; limits unchanged");
                return;
            }
        };
        if applied.as_ref() == Some(&limits) {
            return;
        }
        match control.request(Request::ApplyLimits(limits)).await {
            Ok(AgentReply::Ok) => {
                info!(?limits, "engine limits applied");
                *applied = Some(limits);
            }
            Ok(other) => warn!(reply = ?other, "unexpected reply to apply_limits"),
            Err(e) => warn!(error = %e, "cannot apply the engine limits"),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use wisp_agent_proto::{CpuStats, MemoryStats, ReclaimReport};
    use wisp_engine::relay::RequestKind;
    use wisp_ipc::Topic;
    use wisp_platform::{
        HostError,
        engine::{RequestFuture, Transport},
    };

    use super::*;

    const GIB: u64 = 1 << 30;

    pub struct FakeControl {
        pub requests: Mutex<Vec<Request>>,
        pub stats: Mutex<Stats>,
        hold_stats: AtomicBool,
    }

    impl Default for FakeControl {
        fn default() -> Self {
            Self {
                requests: Mutex::default(),
                stats: Mutex::new(stats(0)),
                hold_stats: AtomicBool::new(false),
            }
        }
    }

    impl FakeControl {
        pub fn sent(&self) -> Vec<Request> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl AgentControl for FakeControl {
        fn request(&self, request: Request) -> RequestFuture<'_> {
            Box::pin(async move {
                self.requests.lock().unwrap().push(request.clone());
                if request == Request::Stats && self.hold_stats.load(Ordering::SeqCst) {
                    return std::future::pending().await;
                }
                let mut stats = self.stats.lock().unwrap();
                Ok(match request {
                    Request::Stats => AgentReply::Stats(stats.clone()),
                    Request::Reclaim(mode) => {
                        let before = stats.memory.current;
                        stats.memory.current -= stats.memory.file;
                        stats.memory.file = 0;
                        AgentReply::Reclaim(ReclaimReport {
                            mode,
                            requested_bytes: before - stats.memory.current,
                            memory_before: before,
                            memory_after: stats.memory.current,
                            compacted: false,
                        })
                    }
                    _ => AgentReply::Ok,
                })
            })
        }

        fn vm_memory(&self) -> Option<u64> {
            Some(8 * GIB)
        }
    }

    pub struct FakeEngine {
        pub state: watch::Sender<EngineState>,
        pub control: Arc<FakeControl>,
        replacement: Mutex<Option<Arc<FakeControl>>>,
    }

    impl FakeEngine {
        pub fn running() -> Arc<Self> {
            Arc::new(Self {
                state: watch::Sender::new(EngineState::Running),
                control: Arc::default(),
                replacement: Mutex::default(),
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
            self.state.send_replace(EngineState::Running);
            Ok(())
        }

        async fn stop(&self) -> Result<(), HostError> {
            self.state.send_replace(EngineState::Stopped);
            Ok(())
        }

        fn transport(&self) -> Option<Arc<dyn Transport>> {
            None
        }

        fn control(&self) -> Option<Arc<dyn AgentControl>> {
            let replacement = self.replacement.lock().unwrap();
            (*self.state.borrow() == EngineState::Running).then(|| {
                replacement.as_ref().unwrap_or(&self.control).clone() as Arc<dyn AgentControl>
            })
        }
    }

    fn limits_sent(control: &FakeControl) -> Vec<Limits> {
        control
            .sent()
            .into_iter()
            .filter_map(|request| match request {
                Request::ApplyLimits(limits) => Some(limits),
                _ => None,
            })
            .collect()
    }

    pub fn stats(oom_kill: u64) -> Stats {
        Stats {
            memory: MemoryStats {
                current: GIB,
                max: Some(4 * GIB),
                oom_kill,
                ..MemoryStats::default()
            },
            cpu: CpuStats::default(),
            disk: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn limits_follow_the_config_live() {
        let engine = FakeEngine::running();
        let config = watch::Sender::new(Config::default());
        let state = Arc::new(ResourceState::default());
        let task = tokio::spawn(
            ResourceMonitor::new(
                engine.clone(),
                config.subscribe(),
                state.clone(),
                EventBus::new(),
                Arc::default(),
            )
            .run(),
        );
        sleep(Duration::from_secs(1)).await;
        assert_eq!(state.vm_memory(), Some(8 * GIB));
        assert_eq!(
            limits_sent(&engine.control),
            [Limits {
                memory_max: Some(4 * GIB),
                swap_max: Some(0),
                memory_high: None,
                cpus: None,
            }],
        );

        config.send_modify(|c| {
            c.resources.memory_max = Some(wisp_core::ByteSize::mib(512).into());
            c.resources.cpus = Some(1.0);
        });
        sleep(Duration::from_secs(1)).await;
        config.send_modify(|c| c.general.notifications = false);
        sleep(Duration::from_secs(1)).await;
        let sent = limits_sent(&engine.control);
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[1].memory_max, Some(512 << 20));
        assert_eq!(sent[1].cpus, Some(1.0));
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_restarted_engine_gets_its_limits_again() {
        let engine = FakeEngine::running();
        let config = watch::Sender::new(Config::default());
        let task = tokio::spawn(
            ResourceMonitor::new(
                engine.clone(),
                config.subscribe(),
                Arc::default(),
                EventBus::new(),
                Arc::default(),
            )
            .run(),
        );
        sleep(Duration::from_secs(1)).await;
        engine.stop().await.unwrap();
        sleep(Duration::from_secs(60)).await;
        engine.start().await.unwrap();
        sleep(Duration::from_secs(1)).await;
        assert_eq!(limits_sent(&engine.control).len(), 2);
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_coalesced_restart_drops_a_pending_poll_and_reapplies_the_limits() {
        let engine = FakeEngine::running();
        let state = Arc::new(ResourceState::default());
        let memory = state.engine_memory();
        let config = watch::Sender::new(Config::default());
        let task = tokio::spawn(
            ResourceMonitor::new(
                engine.clone(),
                config.subscribe(),
                state,
                EventBus::new(),
                Arc::default(),
            )
            .run(),
        );
        sleep(STATS_POLL + Duration::from_secs(1)).await;
        assert_eq!(memory.borrow().unwrap().current, GIB);
        engine.control.hold_stats.store(true, Ordering::SeqCst);
        sleep(STATS_POLL).await;
        assert_eq!(engine.control.sent().last(), Some(&Request::Stats));
        let replacement = Arc::new(FakeControl::default());
        replacement.stats.lock().unwrap().memory.current = 2 * GIB;
        engine.state.send_replace(EngineState::Stopping);
        engine.state.send_replace(EngineState::Stopped);
        engine.state.send_replace(EngineState::Starting);
        *engine.replacement.lock().unwrap() = Some(replacement.clone());
        engine.state.send_replace(EngineState::Running);

        sleep(Duration::from_secs(1)).await;
        assert_eq!(*memory.borrow(), None, "no memory from the old agent");
        assert_eq!(limits_sent(&replacement).len(), 1);
        sleep(STATS_POLL).await;
        assert_eq!(memory.borrow().unwrap().current, 2 * GIB);
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_poll_clears_the_tray_until_stats_resume() {
        let engine = FakeEngine::running();
        let state = Arc::new(ResourceState::default());
        let memory = state.engine_memory();
        let config = watch::Sender::new(Config::default());
        let task = tokio::spawn(
            ResourceMonitor::new(
                engine.clone(),
                config.subscribe(),
                state,
                EventBus::new(),
                Arc::default(),
            )
            .run(),
        );
        sleep(STATS_POLL + Duration::from_secs(1)).await;
        assert!(memory.borrow().is_some());
        engine.control.hold_stats.store(true, Ordering::SeqCst);
        sleep(STATS_POLL * 2).await;
        assert!(memory.borrow().is_none());
        engine.control.hold_stats.store(false, Ordering::SeqCst);
        sleep(STATS_POLL * 2).await;
        assert!(memory.borrow().is_some());
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_engine_memory_follows_the_polls_while_it_runs() {
        let engine = FakeEngine::running();
        let state = Arc::new(ResourceState::default());
        let memory = state.engine_memory();
        let config = watch::Sender::new(Config::default());
        let task = tokio::spawn(
            ResourceMonitor::new(
                engine.clone(),
                config.subscribe(),
                state.clone(),
                EventBus::new(),
                Arc::default(),
            )
            .run(),
        );
        assert_eq!(*memory.borrow(), None);
        engine.control.stats.lock().unwrap().memory.current = GIB + 300 * 1024;
        sleep(STATS_POLL + Duration::from_secs(1)).await;
        assert_eq!(
            *memory.borrow(),
            Some(EngineMemory {
                current: GIB,
                max: Some(4 * GIB),
            }),
        );
        engine.state.send_replace(EngineState::Stopped);
        sleep(Duration::from_secs(1)).await;
        assert_eq!(*memory.borrow(), None, "a stopped engine uses no memory");
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn oom_kills_become_events() {
        let engine = FakeEngine::running();
        let events = EventBus::new();
        let mut received = events.subscribe(Topic::Oom);
        let config = watch::Sender::new(Config::default());
        let task = tokio::spawn(
            ResourceMonitor::new(
                engine.clone(),
                config.subscribe(),
                Arc::default(),
                events,
                Arc::default(),
            )
            .run(),
        );
        sleep(STATS_POLL * 3).await;
        assert!(received.try_recv().is_err());
        *engine.control.stats.lock().unwrap() = stats(2);
        sleep(STATS_POLL).await;
        assert_eq!(
            received.try_recv().unwrap(),
            Event::Oom(OomEvent {
                kills: 2,
                total: 2,
                memory_max: Some(4 * GIB),
                scope: OomScope::Unknown,
            }),
        );
        sleep(STATS_POLL * 3).await;
        assert!(
            received.try_recv().is_err(),
            "the same kills are reported once",
        );
        task.abort();
    }

    fn reclaims(control: &FakeControl) -> usize {
        control
            .sent()
            .iter()
            .filter(|r| matches!(r, Request::Reclaim(ReclaimMode::Light)))
            .count()
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiet_engine_gives_the_cache_of_its_start_and_of_a_pull_back() {
        let engine = FakeEngine::running();
        engine.control.stats.lock().unwrap().memory.file = GIB / 2;
        let activity = Arc::new(Activity::default());
        let state = Arc::new(ResourceState::default());
        let config = watch::Sender::new(Config::default());
        let task = tokio::spawn(
            ResourceMonitor::new(
                engine.clone(),
                config.subscribe(),
                state.clone(),
                EventBus::new(),
                activity.clone(),
            )
            .with_working_set(|| Some(3 * GIB))
            .run(),
        );
        sleep(Duration::from_secs(55)).await;
        assert_eq!(reclaims(&engine.control), 0, "60 s after the start");
        sleep(Duration::from_secs(20)).await;
        assert_eq!(reclaims(&engine.control), 1, "the start-up cache");
        sleep(Duration::from_secs(300)).await;
        assert_eq!(reclaims(&engine.control), 1, "no pull or build yet");

        *engine.control.stats.lock().unwrap() = stats(0);
        engine.control.stats.lock().unwrap().memory.file = GIB / 2;
        let pull = activity.enter(RequestKind::Heavy).await;
        sleep(Duration::from_secs(300)).await;
        assert_eq!(reclaims(&engine.control), 1, "never during a pull");
        drop(pull);
        sleep(Duration::from_secs(55)).await;
        assert_eq!(reclaims(&engine.control), 1, "60 s of quiet first");
        sleep(Duration::from_secs(20)).await;
        assert_eq!(reclaims(&engine.control), 2);
        let record = state.last_reclaim().unwrap();
        assert_eq!(record.memory_before, GIB);
        assert_eq!(record.reclaimed(), GIB / 2);
        assert_eq!(record.vm_working_set_before, Some(3 * GIB));
        sleep(WORKING_SET_DELAY).await;
        assert_eq!(
            state.last_reclaim().unwrap().vm_working_set_after,
            Some(3 * GIB),
        );

        engine.control.stats.lock().unwrap().memory.file = GIB / 2;
        config.send_modify(|c| c.resources.reclaim = wisp_core::config::ReclaimMode::Off);
        drop(activity.enter(RequestKind::Heavy).await);
        sleep(Duration::from_secs(600)).await;
        assert_eq!(reclaims(&engine.control), 2, "reclaim = off");
        task.abort();
    }

    #[test]
    fn a_new_engine_run_counts_from_zero() {
        let mut watch = OomWatch::default();
        assert_eq!(watch.observe(&stats(3)).map(|e| e.kills), Some(3));
        assert_eq!(watch.observe(&stats(3)), None);
        assert_eq!(watch.observe(&stats(0)), None);
        assert_eq!(watch.observe(&stats(1)).map(|e| e.kills), Some(1));
    }

    fn sample(oom_kill: u64, local_oom: Option<u64>) -> Stats {
        let mut stats = stats(oom_kill);
        stats.memory.local_oom = local_oom;
        stats
    }

    #[test]
    fn a_kill_is_blamed_on_the_engine_limit_only_when_it_ran_out() {
        let mut watch = OomWatch::default();
        assert_eq!(
            watch.observe(&sample(1, Some(0))).map(|e| e.scope),
            Some(OomScope::Container),
            "GH-308: a container at its own --memory leaves the engine's local count alone",
        );
        assert_eq!(
            watch.observe(&sample(2, Some(1))).map(|e| e.scope),
            Some(OomScope::Engine),
        );
        assert_eq!(
            watch.observe(&sample(2, Some(2))),
            None,
            "no kill, no event",
        );
        assert_eq!(
            watch.observe(&sample(3, Some(2))).map(|e| e.scope),
            Some(OomScope::Container),
        );
        assert_eq!(
            watch.observe(&sample(4, None)).map(|e| e.scope),
            Some(OomScope::Unknown),
            "an agent without local events",
        );
    }

    #[test]
    fn only_engine_oom_warnings_log_the_engine_cap() {
        let warning = |scope| {
            oom_warning(OomEvent {
                kills: 1,
                total: 1,
                memory_max: Some(2 * GIB),
                scope,
            })
        };
        let (engine, cap) = warning(OomScope::Engine);
        assert!(engine.contains("resources.memory_max"));
        assert_eq!(cap, Some(2 * GIB));
        let (container, cap) = warning(OomScope::Container);
        assert!(container.contains("container"));
        assert!(!container.contains("resources.memory_max"));
        assert_eq!(cap, None);
        let (unknown, cap) = warning(OomScope::Unknown);
        assert!(!unknown.contains("engine") && !unknown.contains("container"));
        assert!(!unknown.contains("resources.memory_max"));
        assert_eq!(cap, None);
    }

    #[test]
    fn a_config_that_does_not_fit_the_vm_is_refused() {
        let state = ResourceState::default();
        let resources = ResourcesConfig {
            memory_high: Some(wisp_core::ByteSize::gib(6)),
            swap_max: Some(wisp_core::ByteSize::gib(1).into()),
            ..ResourcesConfig::default()
        };
        assert!(
            state.check(&resources).is_ok(),
            "the VM size is not known yet",
        );
        state.set_vm_memory(Some(8 * GIB));
        assert!(matches!(
            state.check(&resources),
            Err(ResourcesError::MemoryHighAboveMax { .. }),
        ));
    }
}
