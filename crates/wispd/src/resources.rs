//! Engine limits and stats (#38): applies `[resources]` to a running engine without a
//! restart, watches the `oom_kill` counter and answers `get_stats`.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::{sync::watch, time::sleep};
use tracing::{info, warn};
use wisp_agent_proto::{Limits, Reply as AgentReply, Request, Stats};
use wisp_core::{
    Config, EngineState,
    resources::{EngineStats, OomEvent, ReclaimRecord, ResourcesConfig, ResourcesError},
};
use wisp_ipc::{Event, EventBus};
use wisp_platform::{
    EngineHost,
    engine::{AgentControl, AgentError},
};

const STATS_POLL: Duration = Duration::from_secs(10);

/// What wispd knows about the engine's resources between requests.
#[derive(Debug, Default)]
pub struct ResourceState {
    inner: Mutex<Known>,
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

    pub fn set_vm_memory(&self, vm_memory: Option<u64>) {
        if vm_memory.is_some() {
            self.lock().vm_memory = vm_memory;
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
}

impl OomWatch {
    pub fn observe(&mut self, stats: &Stats) -> Option<OomEvent> {
        let total = stats.memory.oom_kill;
        if total <= self.seen {
            self.seen = self.seen.min(total);
            return None;
        }
        let event = OomEvent {
            kills: total - self.seen,
            total,
            memory_max: stats.memory.max,
        };
        self.seen = total;
        Some(event)
    }
}

pub struct ResourceMonitor<H> {
    engine: Arc<H>,
    config: watch::Receiver<Config>,
    state: Arc<ResourceState>,
    events: EventBus,
}

impl<H: EngineHost> ResourceMonitor<H> {
    pub fn new(
        engine: Arc<H>,
        config: watch::Receiver<Config>,
        state: Arc<ResourceState>,
        events: EventBus,
    ) -> Self {
        Self {
            engine,
            config,
            state,
            events,
        }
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
            if let Some(control) = self.engine.control() {
                self.watch_running(control.as_ref(), &mut states).await;
            }
            if states.changed().await.is_err() {
                return;
            }
        }
    }

    async fn watch_running(
        &mut self,
        control: &dyn AgentControl,
        states: &mut watch::Receiver<EngineState>,
    ) {
        self.state.set_vm_memory(control.vm_memory());
        let mut resources = self.config.borrow_and_update().resources.clone();
        let mut applied = None;
        self.apply(control, &resources, &mut applied).await;
        let mut oom = OomWatch::default();
        loop {
            tokio::select! {
                () = sleep(STATS_POLL) => {}
                changed = states.changed() => {
                    if changed.is_err() || *states.borrow() != EngineState::Running {
                        return;
                    }
                    continue;
                }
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
            match request_stats(control).await {
                Ok(stats) => {
                    if let Some(event) = oom.observe(&stats) {
                        warn!(
                            kills = event.kills,
                            total = event.total,
                            memory_max = event.memory_max,
                            "the kernel killed processes in the engine for going over \
                             resources.memory_max",
                        );
                        self.events.publish(Event::Oom(event));
                    }
                }
                Err(e) => warn!(error = %e, "cannot read the engine's stats"),
            }
        }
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
    use wisp_agent_proto::{CpuStats, MemoryStats};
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
    }

    impl Default for FakeControl {
        fn default() -> Self {
            Self {
                requests: Mutex::default(),
                stats: Mutex::new(stats(0)),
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
                Ok(match request {
                    Request::Stats => AgentReply::Stats(self.stats.lock().unwrap().clone()),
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
    }

    impl FakeEngine {
        pub fn running() -> Arc<Self> {
            Arc::new(Self {
                state: watch::Sender::new(EngineState::Running),
                control: Arc::default(),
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
            (*self.state.borrow() == EngineState::Running)
                .then(|| self.control.clone() as Arc<dyn AgentControl>)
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
    async fn oom_kills_become_events() {
        let engine = FakeEngine::running();
        let events = EventBus::new();
        let mut received = events.subscribe(Topic::Oom);
        let config = watch::Sender::new(Config::default());
        let task = tokio::spawn(
            ResourceMonitor::new(engine.clone(), config.subscribe(), Arc::default(), events).run(),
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
            }),
        );
        sleep(STATS_POLL * 3).await;
        assert!(
            received.try_recv().is_err(),
            "the same kills are reported once"
        );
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
            "the VM size is not known yet"
        );
        state.set_vm_memory(Some(8 * GIB));
        assert!(matches!(
            state.check(&resources),
            Err(ResourcesError::MemoryHighAboveMax { .. }),
        ));
    }
}
