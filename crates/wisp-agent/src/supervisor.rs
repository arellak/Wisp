//! Starts containerd, then dockerd, and keeps both running. Process handling is behind
//! [`Launcher`] so the state machine runs against fake children in tests.

use std::{collections::VecDeque, fmt, future::Future, io, pin::Pin, time::Duration};

use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{Instant, sleep_until, timeout},
};
use wisp_agent_proto::{
    AgentError, AgentErrorCode, ComponentHealth, ComponentState, Health, Versions,
};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
/// Resolves once dockerd may start, or with the reason it must not.
pub type Gate = BoxFuture<Result<(), AgentError>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Component {
    Containerd,
    Dockerd,
}

impl Component {
    pub fn name(self) -> &'static str {
        match self {
            Self::Containerd => "containerd",
            Self::Dockerd => "dockerd",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitInfo {
    Code(i32),
    Signal(i32),
    Unknown,
}

impl fmt::Display for ExitInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code(code) => write!(f, "exit code {code}"),
            Self::Signal(signal) => write!(f, "killed by signal {signal}"),
            Self::Unknown => f.write_str("unknown exit status"),
        }
    }
}

pub trait ChildProcess: Send + 'static {
    fn pid(&self) -> Option<u32>;
    /// Must be cancel-safe: the supervisor drops and re-creates this future.
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitInfo>> + Send;
    /// SIGTERM.
    fn terminate(&mut self) -> io::Result<()>;
    /// SIGKILL.
    fn kill(&mut self) -> io::Result<()>;
}

pub trait Launcher: Send + 'static {
    type Child: ChildProcess;
    fn spawn(&mut self, component: Component) -> io::Result<Self::Child>;
    /// Resolves once the component answers on its socket. The supervisor applies the timeout.
    fn wait_ready(&self, component: Component) -> BoxFuture<io::Result<()>>;
    fn versions(&self) -> BoxFuture<Versions>;
}

#[derive(Debug, Clone)]
pub struct RestartPolicy {
    pub max_restarts: usize,
    pub window: Duration,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub ready_timeout: Duration,
    pub containerd_stop_grace: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            window: Duration::from_secs(60),
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(5),
            ready_timeout: Duration::from_secs(60),
            containerd_stop_grace: Duration::from_secs(10),
        }
    }
}

/// Exponential backoff over the crashes of the last `window`. Gives up after `max_restarts`
/// restarts within the window, or after `max_restarts` restarts that never got ready.
#[derive(Debug)]
pub struct RestartTracker {
    policy: RestartPolicy,
    crashes: VecDeque<Instant>,
    failed_starts: usize,
}

impl RestartTracker {
    pub fn new(policy: RestartPolicy) -> Self {
        Self {
            policy,
            crashes: VecDeque::new(),
            failed_starts: 0,
        }
    }

    pub fn on_running(&mut self) {
        self.failed_starts = 0;
    }

    /// The delay before the next start, or `None` when the component has failed for good.
    pub fn on_crash(&mut self, now: Instant) -> Option<Duration> {
        while self
            .crashes
            .front()
            .is_some_and(|t| now.duration_since(*t) >= self.policy.window)
        {
            self.crashes.pop_front();
        }
        self.crashes.push_back(now);
        self.failed_starts += 1;
        let recent = self.crashes.len().max(self.failed_starts);
        if recent > self.policy.max_restarts {
            return None;
        }
        let exponent = u32::try_from(recent - 1).unwrap_or(u32::MAX).min(16);
        Some(
            self.policy
                .initial_backoff
                .saturating_mul(1 << exponent)
                .min(self.policy.max_backoff),
        )
    }
}

/// When each component last got ready before the engine was reported ready.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadyTimes {
    pub containerd: Option<Instant>,
    pub dockerd: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    Ready(Health, ReadyTimes),
    StartFailed(AgentError),
}

#[derive(Debug)]
pub enum Command {
    /// Stop dockerd (SIGTERM, SIGKILL after `timeout`), then containerd.
    Shutdown {
        timeout: Duration,
        done: oneshot::Sender<()>,
    },
}

enum Phase {
    NotStarted,
    Starting {
        ready: Option<BoxFuture<io::Result<()>>>,
        deadline: Option<Instant>,
    },
    Running,
    Backoff {
        until: Instant,
    },
    Failed,
    Stopping,
    Stopped,
}

impl Phase {
    fn state(&self) -> ComponentState {
        match self {
            Self::NotStarted => ComponentState::NotStarted,
            Self::Starting { .. } => ComponentState::Starting,
            Self::Running => ComponentState::Running,
            Self::Backoff { .. } => ComponentState::Restarting,
            Self::Failed => ComponentState::Failed,
            Self::Stopping => ComponentState::Stopping,
            Self::Stopped => ComponentState::Stopped,
        }
    }

    fn timer(&self) -> Option<Instant> {
        match self {
            Self::Starting { deadline, .. } => *deadline,
            Self::Backoff { until } => Some(*until),
            _ => None,
        }
    }
}

struct Unit<C> {
    component: Component,
    child: Option<C>,
    phase: Phase,
    tracker: RestartTracker,
    starts: u32,
    last_exit: Option<String>,
}

impl<C: ChildProcess> Unit<C> {
    fn health(&self) -> ComponentHealth {
        ComponentHealth {
            state: self.phase.state(),
            pid: self.child.as_ref().and_then(ChildProcess::pid),
            restarts: self.starts.saturating_sub(1),
            last_exit: self.last_exit.clone(),
        }
    }
}

const CONTAINERD: usize = 0;
const DOCKERD: usize = 1;
const VERSIONS_TIMEOUT: Duration = Duration::from_secs(5);
const READY_VERSION_BUDGET: Duration = Duration::from_millis(25);

pub struct Supervisor<L: Launcher> {
    launcher: L,
    policy: RestartPolicy,
    units: [Unit<L::Child>; 2],
    versions: Versions,
    version_lookup: Option<BoxFuture<Option<Versions>>>,
    report_ready_at: Option<Instant>,
    ready_sent: bool,
    ready_at: [Option<Instant>; 2],
    dockerd_gate: Option<Gate>,
    blocked: bool,
    health: watch::Sender<Health>,
    events: mpsc::Sender<SupervisorEvent>,
}

impl<L: Launcher> Supervisor<L> {
    pub fn new(
        launcher: L,
        policy: RestartPolicy,
        agent_version: &str,
        events: mpsc::Sender<SupervisorEvent>,
    ) -> (Self, watch::Receiver<Health>) {
        let unit = |component| Unit {
            component,
            child: None,
            phase: Phase::NotStarted,
            tracker: RestartTracker::new(policy.clone()),
            starts: 0,
            last_exit: None,
        };
        let versions = Versions {
            agent: agent_version.to_owned(),
            ..Versions::default()
        };
        let (health, rx) = watch::channel(Health {
            containerd: ComponentHealth::default(),
            dockerd: ComponentHealth::default(),
            versions: versions.clone(),
        });
        let supervisor = Self {
            launcher,
            units: [unit(Component::Containerd), unit(Component::Dockerd)],
            policy,
            versions,
            version_lookup: None,
            report_ready_at: None,
            ready_sent: false,
            ready_at: [None; 2],
            dockerd_gate: None,
            blocked: false,
            health,
            events,
        };
        (supervisor, rx)
    }

    /// containerd starts at once; dockerd waits until `gate` resolves, so work such as
    /// checking `daemon.json` runs beside containerd's start instead of before it.
    /// dockerd does not wait for containerd's socket: it retries the dial by itself.
    pub fn gate_dockerd(mut self, gate: Gate) -> Self {
        self.dockerd_gate = Some(gate);
        self
    }

    pub async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        self.start(CONTAINERD);
        loop {
            let timers = [self.units[0].phase.timer(), self.units[1].phase.timer()];
            let [containerd, dockerd] = &mut self.units;
            let step = tokio::select! {
                // A simultaneous exit or shutdown invalidates a pending Ready.
                biased;
                command = commands.recv() => Step::Command(command),
                exit = wait_child(&mut containerd.child) => Step::Exited(CONTAINERD, exit),
                exit = wait_child(&mut dockerd.child) => Step::Exited(DOCKERD, exit),
                opened = wait_optional(&mut self.dockerd_gate) => Step::Gate(opened),
                versions = wait_optional(&mut self.version_lookup) => Step::Versions(versions),
                () = sleep_until_opt(self.report_ready_at) => Step::ReportReady,
                ready = wait_ready(&mut containerd.phase) => Step::Ready(CONTAINERD, ready),
                ready = wait_ready(&mut dockerd.phase) => Step::Ready(DOCKERD, ready),
                () = sleep_until_opt(timers[0]) => Step::Timer(CONTAINERD),
                () = sleep_until_opt(timers[1]) => Step::Timer(DOCKERD),
            };
            match step {
                Step::Exited(index, exit) => self.on_exit(index, exit),
                Step::Ready(index, ready) => self.on_ready(index, ready),
                Step::ReportReady => self.report_ready().await,
                Step::Versions(versions) => {
                    self.version_lookup = None;
                    if let Some(versions) = versions {
                        self.versions = versions;
                        self.publish();
                    }
                    if self.report_ready_at.is_some() {
                        self.report_ready().await;
                    }
                }
                Step::Timer(index) => self.on_timer(index),
                Step::Gate(opened) => self.on_gate(opened),
                Step::Command(Some(Command::Shutdown { timeout, done })) => {
                    self.shutdown(timeout).await;
                    let _ = done.send(());
                    return;
                }
                Step::Command(None) => {
                    self.shutdown(self.policy.containerd_stop_grace).await;
                    return;
                }
            }
        }
    }

    fn start(&mut self, index: usize) {
        let unit = &mut self.units[index];
        unit.starts += 1;
        match self.launcher.spawn(unit.component) {
            Ok(child) => {
                unit.child = Some(child);
                unit.phase = Phase::Starting {
                    ready: Some(self.launcher.wait_ready(unit.component)),
                    deadline: Some(Instant::now() + self.policy.ready_timeout),
                };
                self.publish();
                if index == CONTAINERD {
                    self.start_dockerd_when_due();
                }
            }
            Err(e) => self.crashed(index, format!("cannot start: {e}")),
        }
    }

    fn on_gate(&mut self, opened: Result<(), AgentError>) {
        self.dockerd_gate = None;
        match opened {
            Ok(()) => self.start_dockerd_when_due(),
            Err(error) => {
                self.blocked = true;
                let _ = self.events.try_send(SupervisorEvent::StartFailed(error));
            }
        }
    }

    fn start_dockerd_when_due(&mut self) {
        if self.dockerd_gate.is_none()
            && !self.blocked
            && matches!(
                self.units[CONTAINERD].phase,
                Phase::Starting { .. } | Phase::Running,
            )
            && matches!(self.units[DOCKERD].phase, Phase::NotStarted)
        {
            self.start(DOCKERD);
        }
    }

    fn on_exit(&mut self, index: usize, exit: io::Result<ExitInfo>) {
        // A pending Ready or version reply belongs to the old pair of processes.
        self.report_ready_at = None;
        self.version_lookup = None;
        let unit = &mut self.units[index];
        unit.child = None;
        let description = match exit {
            Ok(info) => info.to_string(),
            Err(e) => format!("wait failed: {e}"),
        };
        self.crashed(index, description);
    }

    fn crashed(&mut self, index: usize, description: String) {
        let now = Instant::now();
        let unit = &mut self.units[index];
        unit.last_exit = Some(description.clone());
        unit.phase = match unit.tracker.on_crash(now) {
            Some(backoff) => Phase::Backoff {
                until: now + backoff,
            },
            None => Phase::Failed,
        };
        if matches!(unit.phase, Phase::Failed) && !self.ready_sent {
            let message = format!(
                "{} failed {} times within {:?}; last: {description}",
                unit.component.name(),
                self.policy.max_restarts + 1,
                self.policy.window,
            );
            let _ = self
                .events
                .try_send(SupervisorEvent::StartFailed(AgentError::new(
                    AgentErrorCode::Internal,
                    message,
                )));
        }
        self.publish();
    }

    fn on_ready(&mut self, index: usize, ready: io::Result<()>) {
        let unit = &mut self.units[index];
        if let Err(e) = ready {
            unit.last_exit = Some(format!("readiness check failed: {e}"));
            unit.phase = Phase::Starting {
                ready: None,
                deadline: None,
            };
            if let Some(child) = unit.child.as_mut() {
                let _ = child.kill();
            }
            return;
        }
        unit.phase = Phase::Running;
        unit.tracker.on_running();
        self.ready_at[index] = Some(Instant::now());
        self.publish();
        if index == CONTAINERD {
            self.start_dockerd_when_due();
        }
        if !self.ready_sent
            && matches!(self.units[CONTAINERD].phase, Phase::Running)
            && matches!(self.units[DOCKERD].phase, Phase::Running)
        {
            // GH-312: include a quick /version in Ready. Continue slower lookups
            // in the supervisor loop so exits and shutdown remain observable.
            self.report_ready_at = Some(Instant::now() + READY_VERSION_BUDGET);
            let lookup = timeout(VERSIONS_TIMEOUT, self.launcher.versions());
            self.version_lookup = Some(Box::pin(async move { lookup.await.ok() }));
        }
    }

    async fn report_ready(&mut self) {
        self.report_ready_at = None;
        self.ready_sent = true;
        let health = self.health.borrow().clone();
        let times = ReadyTimes {
            containerd: self.ready_at[CONTAINERD],
            dockerd: self.ready_at[DOCKERD],
        };
        let _ = self
            .events
            .send(SupervisorEvent::Ready(health, times))
            .await;
    }

    fn on_timer(&mut self, index: usize) {
        let unit = &mut self.units[index];
        match unit.phase {
            Phase::Backoff { .. } => self.start(index),
            Phase::Starting { .. } => {
                unit.last_exit = Some(format!("not ready within {:?}", self.policy.ready_timeout,));
                unit.phase = Phase::Starting {
                    ready: None,
                    deadline: None,
                };
                if let Some(child) = unit.child.as_mut() {
                    let _ = child.kill();
                }
            }
            _ => {}
        }
    }

    async fn shutdown(&mut self, dockerd_timeout: Duration) {
        self.version_lookup = None;
        for unit in &mut self.units {
            if unit.child.is_none() {
                unit.phase = Phase::Stopped;
            }
        }
        self.publish();
        self.stop(DOCKERD, dockerd_timeout).await;
        self.stop(CONTAINERD, self.policy.containerd_stop_grace)
            .await;
    }

    async fn stop(&mut self, index: usize, grace: Duration) {
        let Some(mut child) = self.units[index].child.take() else {
            return;
        };
        let pid = child.pid();
        self.units[index].phase = Phase::Stopping;
        self.units[index].child = None;
        self.publish_with_pid(index, pid);
        let exit = if child.terminate().is_ok() {
            timeout(grace, child.wait()).await.ok()
        } else {
            None
        };
        let exit = match exit {
            Some(exit) => exit,
            None => {
                let _ = child.kill();
                child.wait().await
            }
        };
        let unit = &mut self.units[index];
        unit.last_exit = Some(match exit {
            Ok(info) => info.to_string(),
            Err(e) => format!("wait failed: {e}"),
        });
        unit.phase = Phase::Stopped;
        self.publish();
    }

    fn snapshot(&self) -> Health {
        Health {
            containerd: self.units[CONTAINERD].health(),
            dockerd: self.units[DOCKERD].health(),
            versions: self.versions.clone(),
        }
    }

    fn publish(&self) {
        self.health.send_replace(self.snapshot());
    }

    fn publish_with_pid(&self, index: usize, pid: Option<u32>) {
        let mut health = self.snapshot();
        let component = if index == CONTAINERD {
            &mut health.containerd
        } else {
            &mut health.dockerd
        };
        component.pid = pid;
        self.health.send_replace(health);
    }
}

enum Step {
    Gate(Result<(), AgentError>),
    Exited(usize, io::Result<ExitInfo>),
    Ready(usize, io::Result<()>),
    Versions(Option<Versions>),
    ReportReady,
    Timer(usize),
    Command(Option<Command>),
}

async fn wait_child<C: ChildProcess>(child: &mut Option<C>) -> io::Result<ExitInfo> {
    match child {
        Some(child) => child.wait().await,
        None => std::future::pending().await,
    }
}

async fn wait_optional<T>(lookup: &mut Option<BoxFuture<T>>) -> T {
    match lookup {
        Some(lookup) => lookup.as_mut().await,
        None => std::future::pending().await,
    }
}

async fn wait_ready(phase: &mut Phase) -> io::Result<()> {
    match phase {
        Phase::Starting {
            ready: Some(ready), ..
        } => ready.as_mut().await,
        _ => std::future::pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use tokio::{sync::mpsc::UnboundedSender, task::JoinHandle, time::sleep};

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Action {
        Spawn(Component, u32),
        Terminate(Component),
        Kill(Component),
    }

    #[derive(Default)]
    struct World {
        next_pid: u32,
        actions: Vec<(Instant, Action)>,
        exits: HashMap<u32, UnboundedSender<ExitInfo>>,
        ignore_sigterm: Vec<Component>,
        never_ready: Vec<Component>,
        version_delay: Duration,
        version_queries: usize,
    }

    type Shared = Arc<Mutex<World>>;

    struct FakeChild {
        component: Component,
        pid: u32,
        exits: mpsc::UnboundedReceiver<ExitInfo>,
        world: Shared,
    }

    impl FakeChild {
        fn signal(&self, signal: i32, action: Action) {
            let world = &mut *self.world.lock().unwrap();
            world.actions.push((Instant::now(), action));
            let ignored = signal == 15 && world.ignore_sigterm.contains(&self.component);
            if !ignored && let Some(tx) = world.exits.get(&self.pid) {
                let _ = tx.send(ExitInfo::Signal(signal));
            }
        }
    }

    impl ChildProcess for FakeChild {
        fn pid(&self) -> Option<u32> {
            Some(self.pid)
        }

        async fn wait(&mut self) -> io::Result<ExitInfo> {
            self.exits
                .recv()
                .await
                .ok_or_else(|| io::Error::other("fake child lost"))
        }

        fn terminate(&mut self) -> io::Result<()> {
            self.signal(15, Action::Terminate(self.component));
            Ok(())
        }

        fn kill(&mut self) -> io::Result<()> {
            self.signal(9, Action::Kill(self.component));
            Ok(())
        }
    }

    struct FakeLauncher(Shared);

    impl Launcher for FakeLauncher {
        type Child = FakeChild;

        fn spawn(&mut self, component: Component) -> io::Result<FakeChild> {
            let world = &mut *self.0.lock().unwrap();
            world.next_pid += 1;
            let pid = world.next_pid;
            let (tx, rx) = mpsc::unbounded_channel();
            world.exits.insert(pid, tx);
            world
                .actions
                .push((Instant::now(), Action::Spawn(component, pid)));
            Ok(FakeChild {
                component,
                pid,
                exits: rx,
                world: self.0.clone(),
            })
        }

        fn wait_ready(&self, component: Component) -> BoxFuture<io::Result<()>> {
            let never = self.0.lock().unwrap().never_ready.contains(&component);
            Box::pin(async move {
                if never {
                    std::future::pending::<()>().await;
                }
                sleep(Duration::from_millis(300)).await;
                Ok(())
            })
        }

        fn versions(&self) -> BoxFuture<Versions> {
            let delay = {
                let mut world = self.0.lock().unwrap();
                world.version_queries += 1;
                world.version_delay
            };
            Box::pin(async move {
                if !delay.is_zero() {
                    sleep(delay).await;
                }
                Versions {
                    agent: "test".to_owned(),
                    dockerd: Some("29.10.2".to_owned()),
                    containerd: Some("v2.2.1".to_owned()),
                }
            })
        }
    }

    struct Harness {
        world: Shared,
        health: watch::Receiver<Health>,
        events: mpsc::Receiver<SupervisorEvent>,
        commands: mpsc::Sender<Command>,
        task: JoinHandle<()>,
    }

    impl Harness {
        fn start(configure: impl FnOnce(&mut World)) -> Self {
            Self::start_gated(configure, None)
        }

        fn start_gated(configure: impl FnOnce(&mut World), gate: Option<Gate>) -> Self {
            let world = Shared::default();
            configure(&mut world.lock().unwrap());
            let (events_tx, events) = mpsc::channel(8);
            let (mut supervisor, health) = Supervisor::new(
                FakeLauncher(world.clone()),
                RestartPolicy::default(),
                "test",
                events_tx,
            );
            if let Some(gate) = gate {
                supervisor = supervisor.gate_dockerd(gate);
            }
            let (commands, commands_rx) = mpsc::channel(1);
            let task = tokio::spawn(supervisor.run(commands_rx));
            Self {
                world,
                health,
                events,
                commands,
                task,
            }
        }

        fn actions(&self) -> Vec<Action> {
            let world = self.world.lock().unwrap();
            world.actions.iter().map(|(_, a)| *a).collect()
        }

        fn spawn_times(&self, component: Component) -> Vec<Instant> {
            let world = self.world.lock().unwrap();
            world
                .actions
                .iter()
                .filter(|(_, a)| matches!(a, Action::Spawn(c, _) if *c == component))
                .map(|(t, _)| *t)
                .collect()
        }

        fn crash(&self, component: Component, exit: ExitInfo) {
            let pid = match component {
                Component::Containerd => self.health.borrow().containerd.pid,
                Component::Dockerd => self.health.borrow().dockerd.pid,
            }
            .expect("component has a pid");
            let world = self.world.lock().unwrap();
            world.exits[&pid].send(exit).unwrap();
        }

        async fn wait_for(&mut self, f: impl FnMut(&Health) -> bool) -> Health {
            self.health.wait_for(f).await.unwrap().clone()
        }

        async fn ready(&mut self) -> Health {
            match self.events.recv().await.unwrap() {
                SupervisorEvent::Ready(health, _) => health,
                other => panic!("expected Ready, got {other:?}"),
            }
        }

        async fn shutdown(self, timeout: Duration) -> Vec<Action> {
            let (done, done_rx) = oneshot::channel();
            self.commands
                .send(Command::Shutdown { timeout, done })
                .await
                .unwrap();
            done_rx.await.unwrap();
            self.task.await.unwrap();
            let world = self.world.lock().unwrap();
            world.actions.iter().map(|(_, a)| *a).collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn starts_dockerd_beside_containerd_and_reports_ready() {
        let mut h = Harness::start(|_| {});
        let health = h.ready().await;
        assert!(health.is_ready());
        assert_eq!(health.versions.dockerd.as_deref(), Some("29.10.2"));
        assert_eq!(
            h.actions(),
            [
                Action::Spawn(Component::Containerd, 1),
                Action::Spawn(Component::Dockerd, 2),
            ],
        );
        let containerd = h.spawn_times(Component::Containerd)[0];
        let dockerd = h.spawn_times(Component::Dockerd)[0];
        assert_eq!(dockerd, containerd);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_version_query_updates_health_after_one_prompt_ready() {
        let mut h = Harness::start(|w| w.version_delay = Duration::from_secs(2));
        let ready = timeout(Duration::from_millis(400), h.ready())
            .await
            .unwrap();
        assert!(ready.is_ready());
        assert_eq!(ready.versions.agent, "test");
        assert_eq!(ready.versions.dockerd, None);
        let updated = timeout(
            Duration::from_secs(3),
            h.wait_for(|h| h.versions.dockerd.is_some()),
        )
        .await
        .unwrap();
        assert!(updated.is_ready());
        assert_eq!(updated.versions.dockerd.as_deref(), Some("29.10.2"));
        assert_eq!(updated.versions.containerd.as_deref(), Some("v2.2.1"));
        assert_eq!(h.world.lock().unwrap().version_queries, 1);
        assert!(h.events.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_interrupts_the_initial_version_wait() {
        let mut h = Harness::start(|w| w.version_delay = Duration::from_secs(60));
        h.wait_for(Health::is_ready).await;
        let actions = timeout(
            Duration::from_millis(10),
            h.shutdown(Duration::from_secs(1)),
        )
        .await
        .unwrap();
        assert_eq!(
            &actions[2..],
            [
                Action::Terminate(Component::Dockerd),
                Action::Terminate(Component::Containerd),
            ],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_exit_cancels_the_pending_ready_and_version_query() {
        let mut h = Harness::start(|w| w.version_delay = Duration::from_secs(2));
        h.wait_for(Health::is_ready).await;
        h.crash(Component::Dockerd, ExitInfo::Code(1));
        timeout(
            Duration::from_millis(10),
            h.wait_for(|h| h.dockerd.state == ComponentState::Restarting),
        )
        .await
        .unwrap();
        assert!(h.events.try_recv().is_err());
        let ready = h.ready().await;
        assert_eq!(ready.dockerd.restarts, 1);
        assert_eq!(ready.versions.dockerd, None);
        assert_eq!(h.world.lock().unwrap().version_queries, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_deferred_version_lookup_keeps_its_original_deadline() {
        let mut h = Harness::start(|w| {
            w.version_delay = VERSIONS_TIMEOUT + Duration::from_millis(10);
        });
        h.ready().await;
        sleep(VERSIONS_TIMEOUT + Duration::from_secs(1)).await;
        assert_eq!(h.health.borrow().versions.dockerd, None);
        assert_eq!(h.world.lock().unwrap().version_queries, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn ready_reports_when_each_component_answered() {
        let started = Instant::now();
        let mut h = Harness::start(|_| {});
        match h.events.recv().await.unwrap() {
            SupervisorEvent::Ready(_, times) => {
                assert_eq!(
                    times.containerd.map(|at| at - started),
                    Some(Duration::from_millis(300)),
                );
                assert_eq!(
                    times.dockerd.map(|at| at - started),
                    Some(Duration::from_millis(300)),
                );
            }
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dockerd_waits_for_the_gate_while_containerd_starts() {
        let gate: Gate = Box::pin(async {
            sleep(Duration::from_secs(2)).await;
            Ok(())
        });
        let started = Instant::now();
        let mut h = Harness::start_gated(|_| {}, Some(gate));
        h.ready().await;
        assert_eq!(
            h.spawn_times(Component::Containerd)[0] - started,
            Duration::ZERO,
        );
        assert_eq!(
            h.spawn_times(Component::Dockerd)[0] - started,
            Duration::from_secs(2),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_gate_does_not_delay_dockerd() {
        let gate: Gate = Box::pin(async { Ok(()) });
        let started = Instant::now();
        let mut h = Harness::start_gated(|_| {}, Some(gate));
        h.ready().await;
        assert_eq!(
            h.spawn_times(Component::Dockerd)[0] - started,
            Duration::ZERO,
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_gate_fails_the_start_without_dockerd() {
        let gate: Gate = Box::pin(async {
            Err(AgentError::new(
                AgentErrorCode::InvalidArgument,
                "dockerd rejects the settings",
            ))
        });
        let mut h = Harness::start_gated(|_| {}, Some(gate));
        match h.events.recv().await.unwrap() {
            SupervisorEvent::StartFailed(error) => {
                assert_eq!(error.code, AgentErrorCode::InvalidArgument);
            }
            other => panic!("expected StartFailed, got {other:?}"),
        }
        sleep(Duration::from_secs(5)).await;
        assert_eq!(h.spawn_times(Component::Dockerd).len(), 0);
        let actions = h.shutdown(Duration::from_secs(1)).await;
        assert_eq!(&actions[1..], [Action::Terminate(Component::Containerd)]);
    }

    #[tokio::test(start_paused = true)]
    async fn restarts_a_crashed_dockerd_quickly_and_leaves_containerd_alone() {
        let mut h = Harness::start(|_| {});
        h.ready().await;
        h.crash(Component::Dockerd, ExitInfo::Signal(9));
        let restarting = h
            .wait_for(|h| h.dockerd.state == ComponentState::Restarting)
            .await;
        assert_eq!(
            restarting.dockerd.last_exit.as_deref(),
            Some("killed by signal 9"),
        );
        let running = h
            .wait_for(|h| h.dockerd.state == ComponentState::Running)
            .await;
        assert_eq!(running.dockerd.restarts, 1);
        assert_eq!(running.containerd.pid, Some(1));
        let spawns = h.spawn_times(Component::Dockerd);
        assert_eq!(spawns.len(), 2);
        assert_eq!(h.spawn_times(Component::Containerd).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_five_restarts_within_a_minute() {
        let mut h = Harness::start(|_| {});
        h.ready().await;
        let mut crashes = Vec::new();
        for _ in 0..6 {
            h.wait_for(|h| h.dockerd.state == ComponentState::Running)
                .await;
            crashes.push(Instant::now());
            h.crash(Component::Dockerd, ExitInfo::Code(1));
            h.wait_for(|h| h.dockerd.state != ComponentState::Running)
                .await;
        }
        let failed = h
            .wait_for(|h| h.dockerd.state == ComponentState::Failed)
            .await;
        assert_eq!(failed.dockerd.restarts, 5);
        assert_eq!(failed.containerd.state, ComponentState::Running);
        let spawns = h.spawn_times(Component::Dockerd);
        let backoffs: Vec<Duration> = crashes
            .iter()
            .zip(&spawns[1..])
            .map(|(crash, spawn)| *spawn - *crash)
            .collect();
        assert_eq!(
            backoffs,
            [100, 200, 400, 800, 1600].map(Duration::from_millis),
        );
        sleep(Duration::from_secs(120)).await;
        assert_eq!(h.spawn_times(Component::Dockerd).len(), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn crashes_spread_over_time_never_fail() {
        let mut h = Harness::start(|_| {});
        h.ready().await;
        for _ in 0..8 {
            h.wait_for(|h| h.dockerd.state == ComponentState::Running)
                .await;
            h.crash(Component::Containerd, ExitInfo::Code(2));
            h.wait_for(|h| h.containerd.state == ComponentState::Running)
                .await;
            sleep(Duration::from_secs(61)).await;
        }
        let health = h.health.borrow().clone();
        assert_eq!(health.containerd.restarts, 8);
        assert_eq!(health.containerd.state, ComponentState::Running);
        assert_eq!(h.spawn_times(Component::Dockerd).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn start_failure_is_reported_when_containerd_never_gets_ready() {
        let mut h = Harness::start(|w| w.never_ready.push(Component::Containerd));
        match h.events.recv().await.unwrap() {
            SupervisorEvent::StartFailed(error) => {
                assert_eq!(error.code, AgentErrorCode::Internal);
                assert!(
                    error.message.contains("containerd failed 6 times"),
                    "{error}",
                );
            }
            other => panic!("expected StartFailed, got {other:?}"),
        }
        assert!(h.actions().contains(&Action::Kill(Component::Containerd)));
        assert_eq!(h.spawn_times(Component::Dockerd).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_dockerd_before_containerd() {
        let mut h = Harness::start(|_| {});
        h.ready().await;
        let mut health = h.health.clone();
        let actions = h.shutdown(Duration::from_secs(10)).await;
        assert_eq!(
            &actions[2..],
            [
                Action::Terminate(Component::Dockerd),
                Action::Terminate(Component::Containerd),
            ],
        );
        let health = health.borrow_and_update().clone();
        assert_eq!(health.dockerd.state, ComponentState::Stopped);
        assert_eq!(health.containerd.state, ComponentState::Stopped);
        assert_eq!(health.dockerd.pid, None);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_kills_what_ignores_sigterm() {
        let mut h = Harness::start(|w| w.ignore_sigterm.push(Component::Dockerd));
        h.ready().await;
        let started = Instant::now();
        let actions = h.shutdown(Duration::from_secs(3)).await;
        assert_eq!(
            &actions[2..],
            [
                Action::Terminate(Component::Dockerd),
                Action::Kill(Component::Dockerd),
                Action::Terminate(Component::Containerd),
            ],
        );
        assert!(Instant::now() - started >= Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_backoff_does_not_restart() {
        let mut h = Harness::start(|_| {});
        h.ready().await;
        h.crash(Component::Dockerd, ExitInfo::Code(1));
        h.wait_for(|h| h.dockerd.state == ComponentState::Restarting)
            .await;
        let actions = h.shutdown(Duration::from_secs(1)).await;
        assert_eq!(&actions[2..], [Action::Terminate(Component::Containerd)]);
    }

    #[test]
    fn tracker_forgets_old_crashes() {
        let mut tracker = RestartTracker::new(RestartPolicy::default());
        let start = Instant::now();
        assert_eq!(tracker.on_crash(start), Some(Duration::from_millis(100)));
        tracker.on_running();
        assert_eq!(
            tracker.on_crash(start + Duration::from_secs(1)),
            Some(Duration::from_millis(200)),
        );
        tracker.on_running();
        assert_eq!(
            tracker.on_crash(start + Duration::from_secs(62)),
            Some(Duration::from_millis(100)),
        );
    }

    #[test]
    fn tracker_gives_up_on_starts_that_never_get_ready() {
        let mut tracker = RestartTracker::new(RestartPolicy::default());
        let start = Instant::now();
        for minute in 1..=5 {
            assert!(
                tracker
                    .on_crash(start + Duration::from_secs(61 * minute))
                    .is_some(),
            );
        }
        assert_eq!(tracker.on_crash(start + Duration::from_secs(61 * 6)), None);
    }
}
