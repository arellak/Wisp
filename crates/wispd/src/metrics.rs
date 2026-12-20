//! The resource monitor (GH-41): while at least one client subscribes to the `metrics` topic,
//! one sample every 2 s from Windows (wispd, `vmmemWSL`) and one `metrics` request to the agent,
//! which reads `/wisp` and every container cgroup at once. Without subscribers it does nothing.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    sync::watch::error::RecvError,
    time::{Instant, MissedTickBehavior, interval, timeout},
};
use tracing::{debug, info, trace, warn};
use wisp_agent_proto::{
    CgroupMemory, CgroupMetrics, METRICS_VERSION, Metrics, Reply as AgentReply, Request,
};
use wisp_core::{
    disk::DiskReport,
    metrics::{
        ContainerUsage, EngineUsage, HostUsage, IoTotals, MemoryUsage, MetricsSample, NetTotals,
        ProcessUsage, VmUsage,
    },
};
use wisp_ipc::{Event, EventBus, Topic};
use wisp_platform::{
    EngineHost,
    engine::AgentControl,
    vm_memory::{self, VmProcess},
};

pub const TICK: Duration = Duration::from_secs(2);
/// The disk changes slowly and its VHDX query costs more than the rest of a sample.
pub const DISK_EVERY: u32 = 15;
/// Five minutes at one sample per tick.
pub const HISTORY_LEN: usize = 150;
const AGENT_TIMEOUT: Duration = Duration::from_secs(5);
/// Disk data is optional. The full disk report's timeout is much longer than a tick.
const DISK_BUDGET: Duration = Duration::from_millis(500);

pub type SampleFuture<'a> = Pin<Box<dyn Future<Output = Option<DiskReport>> + Send + 'a>>;

pub trait DiskSampler: Send + Sync + 'static {
    fn sample(&self) -> SampleFuture<'_>;
}

/// Windows processes the monitor watches.
pub trait HostProbe: Send + 'static {
    fn wispd(&mut self) -> Option<vm_memory::ProcessUsage>;

    fn vmmem(&mut self) -> Option<vm_memory::ProcessUsage>;
}

#[derive(Debug, Default)]
pub struct WindowsHost {
    vm: VmProcess,
}

impl HostProbe for WindowsHost {
    fn wispd(&mut self) -> Option<vm_memory::ProcessUsage> {
        vm_memory::own_usage()
            .inspect_err(|e| debug!(error = %e, "cannot read wispd's own usage"))
            .ok()
            .flatten()
    }

    fn vmmem(&mut self) -> Option<vm_memory::ProcessUsage> {
        self.vm
            .usage()
            .inspect_err(|e| debug!(error = %e, "cannot read the vmmemWSL usage"))
            .ok()
            .flatten()
    }
}

/// The last samples, oldest first, for clients that start drawing a chart.
#[derive(Debug)]
pub struct History {
    samples: Mutex<VecDeque<MetricsSample>>,
    capacity: usize,
}

impl Default for History {
    fn default() -> Self {
        Self::new(HISTORY_LEN)
    }
}

impl History {
    pub fn new(capacity: usize) -> Self {
        Self {
            samples: Mutex::new(VecDeque::with_capacity(capacity)),
            capacity,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<MetricsSample>> {
        self.samples.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, sample: MetricsSample) {
        if self.capacity == 0 {
            return;
        }
        let mut samples = self.lock();
        while samples.len() >= self.capacity {
            samples.pop_front();
        }
        samples.push_back(sample);
    }

    pub fn snapshot(&self) -> Vec<MetricsSample> {
        self.lock().iter().cloned().collect()
    }
}

/// Percent of one core from a cumulative CPU-time counter.
#[derive(Debug, Default)]
pub struct CpuRate {
    last: Option<Reading>,
}

#[derive(Debug, Clone, Copy)]
struct Reading {
    origin: Option<u64>,
    busy_usec: u64,
    at_usec: u64,
}

impl CpuRate {
    /// `None` for the first reading, and when the counter or the clock went back: a restarted
    /// container or engine starts its counters at 0 again.
    pub fn update(&mut self, busy_usec: u64, at_usec: u64) -> Option<f64> {
        self.update_from(None, busy_usec, at_usec)
    }

    /// Also `None` when the counter's `origin` changed: a container that restarted between two
    /// readings has a new cgroup, whose counter can already be past the old one's (GH-96).
    pub fn update_from(
        &mut self,
        origin: Option<u64>,
        busy_usec: u64,
        at_usec: u64,
    ) -> Option<f64> {
        let previous = self.last.replace(Reading {
            origin,
            busy_usec,
            at_usec,
        })?;
        if previous.origin != origin {
            return None;
        }
        let elapsed = at_usec
            .checked_sub(previous.at_usec)
            .filter(|&elapsed| elapsed > 0)?;
        let busy = busy_usec.checked_sub(previous.busy_usec)?;
        Some(busy as f64 * 100.0 / elapsed as f64)
    }
}

/// CPU rates per container id; ids that are gone are forgotten.
#[derive(Debug, Default)]
pub struct ContainerRates {
    rates: HashMap<String, CpuRate>,
}

impl ContainerRates {
    pub fn update(&mut self, metrics: &Metrics) -> Vec<Option<f64>> {
        self.rates
            .retain(|id, _| metrics.containers.iter().any(|c| &c.id == id));
        metrics
            .containers
            .iter()
            .map(|c| {
                self.rates.entry(c.id.clone()).or_default().update_from(
                    c.usage.cgroup_id,
                    c.usage.cpu_usage_usec,
                    metrics.at_usec,
                )
            })
            .collect()
    }

    fn clear(&mut self) {
        self.rates.clear();
    }
}

#[derive(Debug, Default)]
struct Rates {
    wispd: CpuRate,
    vmmem: CpuRate,
    engine: CpuRate,
    containers: ContainerRates,
}

impl Rates {
    fn clear_engine(&mut self) {
        self.engine = CpuRate::default();
        self.containers.clear();
    }
}

pub struct MetricsMonitor<H, P> {
    engine: Arc<H>,
    events: EventBus,
    history: Arc<History>,
    disk: Option<Arc<dyn DiskSampler>>,
    host: P,
    rates: Rates,
    clock: Instant,
}

impl<H: EngineHost, P: HostProbe> MetricsMonitor<H, P> {
    pub fn new(engine: Arc<H>, events: EventBus, history: Arc<History>, host: P) -> Self {
        Self {
            engine,
            events,
            history,
            disk: None,
            host,
            rates: Rates::default(),
            clock: Instant::now(),
        }
    }

    pub fn with_disk(mut self, disk: Arc<dyn DiskSampler>) -> Self {
        self.disk = Some(disk);
        self
    }

    pub async fn run(mut self) {
        loop {
            self.events.wait_for_subscriber(Topic::Metrics).await;
            info!(
                subscribers = self.events.subscribers(Topic::Metrics),
                "metrics collection started",
            );
            if self.collect().await.is_err() {
                return;
            }
            self.rates = Rates::default();
            info!("metrics collection stopped: no subscriber left");
        }
    }

    async fn collect(&mut self) -> Result<(), RecvError> {
        let mut states = self.engine.subscribe();
        let mut ticker = interval(TICK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut tick = 0u32;
        loop {
            // Discard in-flight guest and disk data on a transition, even if a quick
            // restart is observed as Running again. Host counters remain continuous.
            let next = tokio::select! {
                biased;
                changed = states.changed() => {
                    changed?;
                    self.rates.clear_engine();
                    tick = 0;
                    continue;
                }
                next = async {
                    ticker.tick().await;
                    if self.events.subscribers(Topic::Metrics) == 0 {
                        return None;
                    }
                    let started = Instant::now();
                    let sample = self.sample(tick.is_multiple_of(DISK_EVERY)).await;
                    Some((started, sample))
                } => next,
            };
            let Some((started, sample)) = next else {
                return Ok(());
            };
            // A transition can also occur while polling the final ready future.
            if states.has_changed()? {
                continue;
            }
            tick = tick.wrapping_add(1);
            trace!(
                containers = sample.containers.len(),
                engine = sample.engine.is_some(),
                disk = sample.disk.is_some(),
                elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
                "metrics sample",
            );
            self.history.push(sample.clone());
            self.events.publish(Event::Metrics(Box::new(sample)));
        }
    }

    async fn sample(&mut self, with_disk: bool) -> MetricsSample {
        let mut sample = MetricsSample {
            at: unix_millis(),
            host: self.host_usage(),
            ..MetricsSample::default()
        };
        let (metrics, disk) = tokio::join!(self.agent_metrics(), self.disk_sample(with_disk));
        sample.disk = disk;
        match metrics {
            Some(metrics) => {
                let engine_cpu = self.rates.engine.update_from(
                    metrics.engine.cgroup_id,
                    metrics.engine.cpu_usage_usec,
                    metrics.at_usec,
                );
                let container_cpu = self.rates.containers.update(&metrics);
                sample.vm = Some(VmUsage {
                    mem_total: metrics.vm.mem_total,
                    mem_available: metrics.vm.mem_available,
                    cpus: metrics.vm.cpus,
                    load: metrics.vm.load,
                });
                sample.engine = Some(engine_usage(&metrics.engine, engine_cpu));
                sample.containers = metrics
                    .containers
                    .into_iter()
                    .zip(container_cpu)
                    .map(|(c, cpu_percent)| ContainerUsage {
                        id: c.id,
                        name: c.name,
                        memory: memory_usage(&c.usage.memory),
                        cpu_percent,
                        block_io: io_totals(&c.usage),
                        net: c.net.map(|net| NetTotals {
                            rx_bytes: net.rx,
                            tx_bytes: net.tx,
                        }),
                        pids: c.usage.pids,
                    })
                    .collect();
            }
            None => self.rates.clear_engine(),
        }
        sample
    }

    async fn disk_sample(&self, with_disk: bool) -> Option<DiskReport> {
        if !with_disk {
            return None;
        }
        let disk = self.disk.as_ref()?;
        match timeout(DISK_BUDGET, disk.sample()).await {
            Ok(report) => report,
            Err(_) => {
                debug!("skipping a slow disk sample");
                None
            }
        }
    }

    fn host_usage(&mut self) -> HostUsage {
        let now = u64::try_from(self.clock.elapsed().as_micros()).unwrap_or(u64::MAX);
        let wispd = self.host.wispd();
        let vmmem = self.host.vmmem();
        if vmmem.is_none() {
            self.rates.vmmem = CpuRate::default();
        }
        HostUsage {
            wispd: wispd.map(|usage| process_usage(&mut self.rates.wispd, usage, now)),
            vmmem: vmmem.map(|usage| process_usage(&mut self.rates.vmmem, usage, now)),
        }
    }

    async fn agent_metrics(&self) -> Option<Metrics> {
        let control = self.engine.control()?;
        if !supports_metrics(control.as_ref()) {
            return None;
        }
        match timeout(AGENT_TIMEOUT, control.request(Request::Metrics)).await {
            Ok(Ok(AgentReply::Metrics(metrics))) => Some(metrics),
            Ok(Ok(other)) => {
                warn!(reply = ?other, "unexpected reply to metrics");
                None
            }
            Ok(Err(e)) => {
                debug!(error = %e, "cannot read the engine's metrics");
                None
            }
            Err(_) => {
                warn!("wisp-agent did not answer metrics in time");
                None
            }
        }
    }
}

/// An agent older than protocol 1.2 never answers `metrics`, so one that did not report its
/// version is not asked either.
fn supports_metrics(control: &dyn AgentControl) -> bool {
    control
        .protocol_version()
        .is_some_and(|version| version.supports(METRICS_VERSION))
}

fn process_usage(rate: &mut CpuRate, usage: vm_memory::ProcessUsage, now: u64) -> ProcessUsage {
    let busy = u64::try_from(usage.cpu_time.as_micros()).unwrap_or(u64::MAX);
    ProcessUsage {
        working_set: usage.working_set,
        cpu_percent: rate.update(busy, now),
    }
}

fn memory_usage(memory: &CgroupMemory) -> MemoryUsage {
    MemoryUsage::new(
        memory.current,
        memory.inactive_file,
        memory.max,
        memory.anon,
        memory.file,
    )
}

fn io_totals(usage: &CgroupMetrics) -> IoTotals {
    IoTotals {
        read_bytes: usage.io.read,
        write_bytes: usage.io.write,
    }
}

fn engine_usage(usage: &CgroupMetrics, cpu_percent: Option<f64>) -> EngineUsage {
    EngineUsage {
        memory: memory_usage(&usage.memory),
        cpu_percent,
        block_io: io_totals(usage),
        pids: usage.pids,
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::{sync::watch, time::sleep};
    use wisp_agent_proto::{ContainerMetrics, NetBytes, ProtocolVersion, VmMetrics};
    use wisp_core::EngineState;
    use wisp_platform::{
        HostError,
        engine::{RequestFuture, Transport},
    };

    use super::*;

    const ID_A: &str = "aaaa";
    const ID_B: &str = "bbbb";

    fn container(id: &str, cpu_usage_usec: u64) -> ContainerMetrics {
        restarted(id, cpu_usage_usec, 1)
    }

    fn restarted(id: &str, cpu_usage_usec: u64, cgroup_id: u64) -> ContainerMetrics {
        ContainerMetrics {
            id: id.to_owned(),
            name: Some(format!("name-{id}")),
            usage: CgroupMetrics {
                memory: CgroupMemory {
                    current: 100 << 20,
                    max: Some(1 << 30),
                    anon: 60 << 20,
                    file: 40 << 20,
                    inactive_file: 30 << 20,
                },
                cpu_usage_usec,
                io: wisp_agent_proto::IoBytes { read: 1, write: 2 },
                pids: 4,
                cgroup_id: Some(cgroup_id),
            },
            net: Some(NetBytes { rx: 10, tx: 20 }),
        }
    }

    fn metrics(at_usec: u64, engine_usec: u64, containers: Vec<ContainerMetrics>) -> Metrics {
        Metrics {
            at_usec,
            vm: VmMetrics {
                mem_total: 8 << 30,
                mem_available: 6 << 30,
                cpus: 8,
                load: [0.5, 0.4, 0.3],
            },
            engine: CgroupMetrics {
                cpu_usage_usec: engine_usec,
                ..CgroupMetrics::default()
            },
            containers,
        }
    }

    #[test]
    fn cpu_rate_is_the_counter_delta_over_the_elapsed_time() {
        let mut rate = CpuRate::default();
        assert_eq!(rate.update(1_000_000, 10_000_000), None, "one reading");
        assert_eq!(rate.update(2_000_000, 12_000_000), Some(50.0));
        assert_eq!(
            rate.update(6_000_000, 14_000_000),
            Some(200.0),
            "two busy cores",
        );
        assert_eq!(rate.update(6_000_000, 14_000_000), None, "no time passed");
        assert_eq!(rate.update(6_000_000, 16_000_000), Some(0.0));
    }

    #[test]
    fn a_counter_that_goes_back_restarts_the_rate() {
        let mut rate = CpuRate::default();
        rate.update(u64::MAX - 5, 1_000_000);
        assert_eq!(
            rate.update(10, 3_000_000),
            None,
            "a wrapped or reset counter is no negative rate",
        );
        assert_eq!(rate.update(1_000_010, 5_000_000), Some(50.0));
        assert_eq!(
            rate.update(2_000_000, 1_000),
            None,
            "a new agent's clock starts at 0",
        );
        assert_eq!(rate.update(2_400_000, 2_001_000), Some(20.0));
    }

    #[test]
    fn container_rates_follow_ids_and_restarts() {
        let mut rates = ContainerRates::default();
        let first = metrics(0, 0, vec![container(ID_A, 1_000_000)]);
        assert_eq!(rates.update(&first), [None]);
        let second = metrics(
            2_000_000,
            0,
            vec![container(ID_A, 2_000_000), container(ID_B, 500)],
        );
        assert_eq!(rates.update(&second), [Some(50.0), None]);
        let restarted = metrics(
            4_000_000,
            0,
            vec![container(ID_A, 100_000), container(ID_B, 400_500)],
        );
        assert_eq!(
            rates.update(&restarted),
            [None, Some(20.0)],
            "a restarted container's cgroup counts from 0",
        );
        rates.update(&metrics(6_000_000, 0, vec![container(ID_B, 400_500)]));
        assert_eq!(rates.rates.len(), 1, "removed containers are forgotten");
    }

    /// TC-1 of GH-96: the new cgroup's counter passed the old one's within one tick.
    #[test]
    fn a_fast_restart_shows_no_rate_even_when_the_counter_grew() {
        let mut rates = ContainerRates::default();
        rates.update(&metrics(0, 0, vec![restarted(ID_A, 1_000_000, 7)]));
        assert_eq!(
            rates.update(&metrics(2_000_000, 0, vec![restarted(ID_A, 1_800_000, 8)])),
            [None],
            "a new cgroup is no continuation of the old counter",
        );
        assert_eq!(
            rates.update(&metrics(4_000_000, 0, vec![restarted(ID_A, 2_800_000, 8)])),
            [Some(50.0)],
        );
        let mut engine = CpuRate::default();
        engine.update_from(Some(1), 5_000_000, 1_000_000);
        assert_eq!(engine.update_from(Some(2), 6_000_000, 3_000_000), None);
        let mut old_agent = CpuRate::default();
        old_agent.update_from(None, 1_000_000, 0);
        assert_eq!(
            old_agent.update_from(None, 2_000_000, 2_000_000),
            Some(50.0),
            "without ids only a counter that went back resets",
        );
    }

    #[test]
    fn history_keeps_the_newest_samples() {
        let history = History::new(3);
        for at in 0..5 {
            history.push(MetricsSample {
                at,
                ..MetricsSample::default()
            });
        }
        let kept: Vec<u64> = history.snapshot().iter().map(|s| s.at).collect();
        assert_eq!(kept, [2, 3, 4]);
        let empty = History::new(0);
        empty.push(MetricsSample::default());
        assert!(empty.snapshot().is_empty());
    }

    struct FakeControl {
        requests: AtomicUsize,
        metrics: Mutex<Metrics>,
        version: Option<ProtocolVersion>,
    }

    impl AgentControl for FakeControl {
        fn request(&self, request: Request) -> RequestFuture<'_> {
            Box::pin(async move {
                self.requests.fetch_add(1, Ordering::SeqCst);
                assert_eq!(request, Request::Metrics);
                let mut metrics = self.metrics.lock().unwrap();
                metrics.at_usec += 2_000_000;
                metrics.engine.cpu_usage_usec += 1_000_000;
                for c in &mut metrics.containers {
                    c.usage.cpu_usage_usec += 400_000;
                }
                Ok(AgentReply::Metrics(metrics.clone()))
            })
        }

        fn protocol_version(&self) -> Option<ProtocolVersion> {
            self.version
        }
    }

    struct FakeEngine {
        state: watch::Sender<EngineState>,
        control: Arc<FakeControl>,
    }

    impl FakeEngine {
        fn new(version: Option<ProtocolVersion>) -> Arc<Self> {
            Arc::new(Self {
                state: watch::Sender::new(EngineState::Running),
                control: Arc::new(FakeControl {
                    requests: AtomicUsize::new(0),
                    metrics: Mutex::new(metrics(0, 0, vec![container(ID_A, 0)])),
                    version,
                }),
            })
        }

        fn requests(&self) -> usize {
            self.control.requests.load(Ordering::SeqCst)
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

    #[derive(Clone, Default)]
    struct FakeHost {
        reads: Arc<AtomicUsize>,
    }

    impl HostProbe for FakeHost {
        fn wispd(&mut self) -> Option<vm_memory::ProcessUsage> {
            let reads = self.reads.fetch_add(1, Ordering::SeqCst) as u64;
            Some(vm_memory::ProcessUsage {
                working_set: 20 << 20,
                cpu_time: Duration::from_millis(20 * reads),
            })
        }

        fn vmmem(&mut self) -> Option<vm_memory::ProcessUsage> {
            None
        }
    }

    struct FakeDisk(AtomicUsize);

    impl DiskSampler for FakeDisk {
        fn sample(&self) -> SampleFuture<'_> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Some(DiskReport::default()) })
        }
    }

    const V1_2: Option<ProtocolVersion> = Some(ProtocolVersion { major: 1, minor: 2 });

    #[derive(Default)]
    struct SlowDisk(AtomicUsize);

    impl DiskSampler for SlowDisk {
        fn sample(&self) -> SampleFuture<'_> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_disk_does_not_hold_up_cpu_and_memory() {
        let engine = FakeEngine::new(V1_2);
        let events = EventBus::new();
        let disk = Arc::new(SlowDisk::default());
        let mut subscriber = events.subscribe(Topic::Metrics);
        let monitor = tokio::spawn(
            MetricsMonitor::new(engine, events, Arc::default(), FakeHost::default())
                .with_disk(disk.clone())
                .run(),
        );
        let started = Instant::now();
        for expected_cpu in [None, Some(50.0)] {
            let event = timeout(TICK, subscriber.recv()).await.unwrap().unwrap();
            let Event::Metrics(sample) = event else {
                panic!("a metrics event");
            };
            assert!(sample.disk.is_none());
            assert_eq!(sample.engine.unwrap().cpu_percent, expected_cpu);
        }
        assert!(started.elapsed() < TICK + Duration::from_millis(100));
        assert_eq!(disk.0.load(Ordering::SeqCst), 1, "no retry on every tick");
        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_restart_between_ticks_resets_engine_and_container_rates() {
        let engine = FakeEngine::new(V1_2);
        let events = EventBus::new();
        let mut subscriber = events.subscribe(Topic::Metrics);
        let monitor = tokio::spawn(
            MetricsMonitor::new(engine.clone(), events, Arc::default(), FakeHost::default()).run(),
        );
        subscriber.recv().await.unwrap();
        engine.stop().await.unwrap();
        engine.start().await.unwrap();
        let Event::Metrics(restarted) = subscriber.recv().await.unwrap() else {
            panic!("a metrics event");
        };
        assert_eq!(restarted.engine.unwrap().cpu_percent, None);
        assert_eq!(restarted.containers[0].cpu_percent, None);
        assert_eq!(restarted.host.wispd.unwrap().cpu_percent, Some(1.0));
        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_during_a_disk_read_discards_the_in_flight_engine_reading() {
        let engine = FakeEngine::new(V1_2);
        let events = EventBus::new();
        let mut subscriber = events.subscribe(Topic::Metrics);
        let monitor = tokio::spawn(
            MetricsMonitor::new(engine.clone(), events, Arc::default(), FakeHost::default())
                .with_disk(Arc::new(SlowDisk::default()))
                .run(),
        );
        sleep(Duration::from_millis(10)).await;
        assert_eq!(engine.requests(), 1);
        engine.stop().await.unwrap();
        let event = timeout(TICK * 2, subscriber.recv()).await.unwrap().unwrap();
        let Event::Metrics(sample) = event else {
            panic!("a metrics event");
        };
        assert!(sample.engine.is_none() && sample.vm.is_none());
        assert!(sample.containers.is_empty());
        assert!(sample.host.wispd.is_some());
        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn samples_only_while_someone_subscribes() {
        let engine = FakeEngine::new(V1_2);
        let events = EventBus::new();
        let history = Arc::new(History::default());
        let host = FakeHost::default();
        let disk = Arc::new(FakeDisk(AtomicUsize::new(0)));
        let monitor = tokio::spawn(
            MetricsMonitor::new(
                engine.clone(),
                events.clone(),
                history.clone(),
                host.clone(),
            )
            .with_disk(disk.clone())
            .run(),
        );
        sleep(Duration::from_secs(60)).await;
        assert_eq!(engine.requests(), 0, "no subscriber, no requests");
        assert_eq!(host.reads.load(Ordering::SeqCst), 0);

        let mut subscriber = events.subscribe(Topic::Metrics);
        let Event::Metrics(first) = subscriber.recv().await.unwrap() else {
            panic!("a metrics event");
        };
        assert!(first.engine.unwrap().cpu_percent.is_none());
        assert!(first.disk.is_some(), "the first sample carries the disk");
        let Event::Metrics(second) = subscriber.recv().await.unwrap() else {
            panic!("a metrics event");
        };
        let engine_usage = second.engine.unwrap();
        assert_eq!(engine_usage.cpu_percent, Some(50.0));
        assert_eq!(second.containers.len(), 1);
        let container = &second.containers[0];
        assert_eq!(container.cpu_percent, Some(20.0));
        assert_eq!(container.memory.used, 70 << 20);
        assert_eq!(container.name.as_deref(), Some("name-aaaa"));
        assert_eq!(
            container.net,
            Some(NetTotals {
                rx_bytes: 10,
                tx_bytes: 20,
            }),
        );
        assert_eq!(second.host.wispd.unwrap().cpu_percent, Some(1.0));
        assert!(second.disk.is_none(), "the disk only every 30 s");
        assert_eq!(second.vm.unwrap().cpus, 8);

        sleep(TICK * DISK_EVERY).await;
        assert_eq!(disk.0.load(Ordering::SeqCst), 2);

        drop(subscriber);
        sleep(TICK * 2).await;
        let stopped_at = engine.requests();
        sleep(Duration::from_secs(120)).await;
        assert_eq!(
            engine.requests(),
            stopped_at,
            "stops with the last subscriber",
        );
        assert!(history.snapshot().len() >= 2);
        let mut again = events.subscribe(Topic::Metrics);
        let Event::Metrics(resumed) = again.recv().await.unwrap() else {
            panic!("a metrics event");
        };
        assert_eq!(
            resumed.engine.unwrap().cpu_percent,
            None,
            "rates start over after a pause",
        );
        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_engine_or_an_old_agent_leaves_the_engine_out() {
        for version in [Some(ProtocolVersion { major: 1, minor: 1 }), None] {
            let old = FakeEngine::new(version);
            let events = EventBus::new();
            let monitor = tokio::spawn(
                MetricsMonitor::new(
                    old.clone(),
                    events.clone(),
                    Arc::default(),
                    FakeHost::default(),
                )
                .run(),
            );
            let mut subscriber = events.subscribe(Topic::Metrics);
            let Event::Metrics(sample) = subscriber.recv().await.unwrap() else {
                panic!("a metrics event");
            };
            assert!(sample.engine.is_none(), "{version:?}");
            assert!(sample.host.wispd.is_some());
            assert_eq!(
                old.requests(),
                0,
                "an old or unknown agent would never answer ({version:?})",
            );
            monitor.abort();
        }

        let stopped = FakeEngine::new(V1_2);
        stopped.stop().await.unwrap();
        let events = EventBus::new();
        let mut subscriber = events.subscribe(Topic::Metrics);
        let monitor = tokio::spawn(
            MetricsMonitor::new(
                stopped.clone(),
                events.clone(),
                Arc::default(),
                FakeHost::default(),
            )
            .run(),
        );
        let Event::Metrics(sample) = subscriber.recv().await.unwrap() else {
            panic!("a metrics event");
        };
        assert!(sample.engine.is_none() && sample.containers.is_empty());
        monitor.abort();
    }
}
