use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Mutex, RwLock, oneshot, watch},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tracing::{info, warn};
use wisp_core::{EngineState, ErrorCode};

use super::{
    AgentControl, AgentError, AgentLink, AgentPhase, EngineHost, HostError, Release, Started,
    Transport, phases::StartPhases,
};

const ANCHOR_EXIT_GRACE: Duration = Duration::from_secs(5);

type ParkResult<'a, L, A> = Result<Option<ParkedLaunch<'a, L, A>>, HostError>;

/// The platform primitives the [`Supervisor`] drives.
pub trait Backend: Send + Sync + 'static {
    type Link: AgentLink;
    type Anchor: Anchor;

    fn preflight(&self) -> impl Future<Output = Result<(), HostError>> + Send;

    fn is_installed(&self) -> impl Future<Output = Result<bool, HostError>> + Send;

    /// `None` when no image is bundled, e.g. in a development build.
    fn bundled_release(&self) -> impl Future<Output = Result<Option<Release>, HostError>> + Send;

    fn installed_release(&self) -> impl Future<Output = Result<Option<Release>, HostError>> + Send;

    /// An installed guest may report its release over the eventual agent carrier. The
    /// carrier must wait for resume, and close without running the agent if discarded.
    fn park(&self) -> impl Future<Output = ParkResult<'_, Self::Link, Self::Anchor>> + Send {
        std::future::ready(Ok(None))
    }

    fn install(&self) -> impl Future<Output = Result<(), HostError>> + Send;

    /// Check the replacement before stopping the engine or deleting its disk.
    fn verify_replacement(&self) -> impl Future<Output = Result<(), HostError>> + Send;
    fn remove_installation(&self) -> impl Future<Output = Result<(), HostError>> + Send;

    /// Replaces the system files with the bundled image and keeps the engine data.
    /// Leave the guest up for the supervisor's release readback and final halt.
    fn upgrade(&self) -> impl Future<Output = Result<(), HostError>> + Send;

    fn launch(
        &self,
    ) -> impl Future<Output = Result<Launched<Self::Link, Self::Anchor>, HostError>> + Send;

    /// Stops the guest after the agent has gone.
    fn halt(&self) -> impl Future<Output = Result<(), HostError>> + Send;
}

/// The host process whose lifetime is the agent's lifetime.
pub trait Anchor: Send + 'static {
    /// Resolves once the process has exited. Must be cancel-safe.
    fn exited(&mut self) -> impl Future<Output = AnchorExit> + Send;

    fn kill(&mut self) -> impl Future<Output = ()> + Send;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorExit {
    pub code: Option<i32>,
}

impl fmt::Display for AnchorExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            Some(code) => write!(f, "exit code {code}"),
            None => f.write_str("killed"),
        }
    }
}

pub struct Launched<L, A> {
    pub link: L,
    pub anchor: A,
}

pub struct ParkedLaunch<'a, L, A> {
    pub release: Option<Release>,
    pub anchor: A,
    pub resume: Pin<Box<dyn Future<Output = Result<L, HostError>> + Send + 'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Installed {
    Fresh,
    Current(Release),
    Upgraded { from: Option<Release>, to: Release },
    Unverified,
}

enum StartPlan {
    Ready,
    CheckInstallation,
    Upgrade {
        current: Option<Release>,
        bundled: Release,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub handshake: Duration,
    pub ready: Duration,
    pub shutdown: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            ready: Duration::from_secs(60),
            shutdown: Duration::from_secs(30),
        }
    }
}

type StopReply = oneshot::Sender<Result<(), AgentError>>;
/// What a running engine offers: the Docker API data path and the agent's control requests.
#[derive(Clone, Default)]
struct Connected {
    transport: Option<Arc<dyn Transport>>,
    control: Option<Arc<dyn AgentControl>>,
}

type SharedTransport = Arc<watch::Sender<Connected>>;

struct RunningEngine {
    stop: Option<oneshot::Sender<StopReply>>,
    task: JoinHandle<()>,
}

impl RunningEngine {
    fn is_alive(&self) -> bool {
        self.stop.as_ref().is_some_and(|stop| !stop.is_closed()) && !self.task.is_finished()
    }

    async fn join(&mut self) {
        if let Err(e) = (&mut self.task).await {
            warn!(error = %e, "the engine monitor task failed");
        }
    }

    async fn stop(&mut self) -> Result<(), AgentError> {
        let (reply, result) = oneshot::channel();
        let sent = self
            .stop
            .take()
            .is_some_and(|stop| stop.send(reply).is_ok());
        let outcome = if sent {
            result.await.unwrap_or(Ok(()))
        } else {
            Ok(())
        };
        self.join().await;
        outcome
    }
}

/// Marks the engine failed when a start or stop future is dropped before it finished, so the
/// state never sticks at Starting or Stopping.
struct Unfinished<'a> {
    state: &'a watch::Sender<EngineState>,
    transport: &'a SharedTransport,
    operation: &'static str,
}

impl Unfinished<'_> {
    fn finish(self) {
        std::mem::forget(self);
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        warn!(
            operation = self.operation,
            "an engine operation was cancelled",
        );
        self.transport.send_replace(Connected::default());
        self.state.send_replace(EngineState::Failed {
            code: ErrorCode::EngineFailed,
            message: format!("the engine {} was cancelled", self.operation),
        });
    }
}

/// The engine state machine: NotInstalled → Stopped → Starting → Running → Stopping → Stopped,
/// with Failed when a step goes wrong. Operations are serialized.
pub struct Supervisor<B: Backend> {
    backend: B,
    timeouts: Timeouts,
    state: Arc<watch::Sender<EngineState>>,
    transport: SharedTransport,
    engine: Mutex<Option<RunningEngine>>,
    // Take this before the operation lock. Only lazy launches take a read permit.
    lazy_starts: Arc<RwLock<()>>,
    preflight_passed: AtomicBool,
    /// The installed image matched the bundle at the last start. Only wispd installs or
    /// upgrades it, so later starts skip the check and its `wsl.exe` round trips (#36).
    verified: AtomicBool,
    /// The guest may still run: set before anything starts it, cleared by a successful halt.
    guest_dirty: AtomicBool,
}

impl<B: Backend> Supervisor<B> {
    pub fn new(backend: B, timeouts: Timeouts) -> Self {
        Self {
            backend,
            timeouts,
            state: Arc::new(watch::Sender::new(EngineState::Stopped)),
            transport: Arc::new(watch::Sender::new(Connected::default())),
            engine: Mutex::new(None),
            lazy_starts: Arc::new(RwLock::new(())),
            preflight_passed: AtomicBool::new(false),
            verified: AtomicBool::new(false),
            guest_dirty: AtomicBool::new(false),
        }
    }

    fn unfinished(&self, operation: &'static str) -> Unfinished<'_> {
        Unfinished {
            state: &self.state,
            transport: &self.transport,
            operation,
        }
    }

    async fn halt(&self) -> Result<(), HostError> {
        self.backend.halt().await?;
        self.guest_dirty.store(false, Ordering::Relaxed);
        Ok(())
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    fn set(&self, state: EngineState) {
        info!(state = %state, "engine state");
        self.state.send_replace(state);
    }

    /// Installs the bundled image, or upgrades the installed one when its release differs.
    pub async fn ensure_installed(&self) -> Result<Installed, HostError> {
        if !self.backend.is_installed().await? {
            self.backend.install().await?;
            info!("engine image installed");
            return Ok(Installed::Fresh);
        }
        let (bundled, current) = tokio::join!(
            self.backend.bundled_release(),
            self.backend.installed_release(),
        );
        let Some(bundled) = bundled? else {
            warn!("no engine image is bundled, keeping the installed one");
            return Ok(Installed::Unverified);
        };
        let current = current?;
        if current.as_ref() == Some(&bundled) {
            return Ok(Installed::Current(bundled));
        }
        self.upgrade(current, bundled).await
    }

    async fn upgrade(
        &self,
        current: Option<Release>,
        bundled: Release,
    ) -> Result<Installed, HostError> {
        info!(
            from = current.as_ref().map(ToString::to_string),
            to = %bundled,
            "upgrading the engine image",
        );
        self.guest_dirty.store(true, Ordering::Relaxed);
        self.backend.upgrade().await?;
        // Verify while the upgrade guest is warm. Even a failed readback
        // must leave it stopped before any subsequent launch.
        let after = self.backend.installed_release().await;
        self.halt().await?;
        match after? {
            Some(after) if after == bundled => Ok(Installed::Upgraded {
                from: current,
                to: bundled,
            }),
            after => Err(HostError::UpgradeMismatch {
                expected: bundled,
                found: after.map_or_else(|| "no release".to_owned(), |r| r.to_string()),
            }),
        }
    }

    /// Checks WSL while the installed release is read, which boots the VM (GH-291). A failed
    /// preflight wins over the install check's result, and nothing is installed or upgraded
    /// before the preflight passed.
    async fn prepare(&self) -> ParkResult<'_, B::Link, B::Anchor> {
        let mut parked = None;
        let preflight = async {
            if !self.preflight_passed.load(Ordering::Relaxed) {
                self.backend.preflight().await?;
            }
            Ok::<_, HostError>(())
        };
        let probe = async {
            if self.verified.load(Ordering::Relaxed) {
                return Ok(StartPlan::Ready);
            }
            if !self.backend.is_installed().await? {
                return Ok(StartPlan::CheckInstallation);
            }
            let installed = async {
                // A failed previous launch needs a halt before any new anchor can be reused.
                if !self.guest_dirty.load(Ordering::Relaxed)
                    && let Some(carrier) = self.backend.park().await?
                {
                    let release = carrier.release.clone();
                    parked = Some(carrier);
                    return Ok(release);
                }
                self.backend.installed_release().await
            };
            let (bundled, current) = tokio::join!(self.backend.bundled_release(), installed);
            let (bundled, current) = (bundled?, current?);
            Ok::<_, HostError>(match bundled {
                Some(bundled) if current.as_ref() == Some(&bundled) => StartPlan::Ready,
                Some(bundled) => StartPlan::Upgrade { current, bundled },
                None => StartPlan::CheckInstallation,
            })
        };
        let (preflight, probe) = tokio::join!(preflight, probe);
        if (preflight.is_err() || !matches!(&probe, Ok(StartPlan::Ready)))
            && let Some(mut pending) = parked.take()
        {
            pending.anchor.kill().await;
        }
        preflight?;
        self.preflight_passed.store(true, Ordering::Relaxed);
        match probe? {
            StartPlan::Ready => {}
            // Recheck the registered distro's ownership before writing, without
            // booting a second guest shell to read the same old release (GH-312).
            StartPlan::Upgrade { current, bundled } if self.backend.is_installed().await? => {
                self.upgrade(current, bundled).await?;
            }
            StartPlan::CheckInstallation | StartPlan::Upgrade { .. } => {
                self.ensure_installed().await?;
            }
        }
        self.verified.store(true, Ordering::Relaxed);
        Ok(parked)
    }

    async fn launch(&self) -> Result<RunningEngine, HostError> {
        let mut phases = StartPhases::begin();
        let parked = self.prepare().await?;
        if self.guest_dirty.load(Ordering::Relaxed) {
            self.halt().await?;
        }
        self.guest_dirty.store(true, Ordering::Relaxed);
        let mut launched = match parked {
            Some(ParkedLaunch {
                mut anchor, resume, ..
            }) => match resume.await {
                Ok(link) => Launched { link, anchor },
                Err(error) => {
                    anchor.kill().await;
                    if let Err(halt) = self.halt().await {
                        warn!(error = %halt, "cannot stop the guest after a failed resume");
                    }
                    return Err(error);
                }
            },
            None => self.backend.launch().await?,
        };
        phases.launched();
        if let Err(e) = self.bring_up(&mut launched, &mut phases).await {
            launched.anchor.kill().await;
            if let Err(halt) = self.halt().await {
                warn!(error = %halt, "cannot stop the guest after a failed start");
            }
            return Err(e);
        }
        self.transport.send_replace(Connected {
            transport: launched.link.transport(),
            control: launched.link.control(),
        });
        phases.running(launched.link.timings());
        info!("{phases}");
        self.set(EngineState::Running);
        let (stop, stop_requests) = oneshot::channel();
        let task = tokio::spawn(supervise(
            launched,
            self.state.clone(),
            self.transport.clone(),
            stop_requests,
            self.timeouts.shutdown,
        ));
        Ok(RunningEngine {
            stop: Some(stop),
            task,
        })
    }

    async fn start_locked(&self, engine: &mut Option<RunningEngine>) -> Result<Started, HostError> {
        if let Some(running) = engine.as_mut() {
            if running.is_alive() {
                return Ok(Started::AlreadyRunning);
            }
            // A terminal component failure is visible before teardown completes.
            // Keep the handle in place in case this start is cancelled while waiting.
            running.join().await;
        }
        *engine = None;
        self.set(EngineState::Starting);
        let unfinished = self.unfinished("start");
        let result = self.launch().await;
        unfinished.finish();
        match result {
            Ok(running) => {
                *engine = Some(running);
                Ok(Started::Launched)
            }
            Err(e) => {
                warn!(error = %e, "engine start failed");
                self.verified.store(false, Ordering::Relaxed);
                self.set(e.to_state());
                Err(e)
            }
        }
    }

    async fn stop_locked(&self, engine: &mut Option<RunningEngine>) -> Result<(), HostError> {
        self.transport.send_replace(Connected::default());
        if engine.is_none() && !self.guest_dirty.load(Ordering::Relaxed) {
            if matches!(self.state(), EngineState::Failed { .. }) {
                self.set(EngineState::Stopped);
            }
            return Ok(());
        }
        self.set(EngineState::Stopping);
        let unfinished = self.unfinished("stop");
        // A cancelled caller must leave the shutdown task for the next operation to join.
        let shutdown = match engine.as_mut() {
            Some(running) => running.stop().await,
            None => Ok(()),
        };
        *engine = None;
        let halted = self.halt().await;
        unfinished.finish();
        if let Err(e) = halted {
            self.set(e.to_state());
            return Err(e);
        }
        self.set(EngineState::Stopped);
        shutdown.map_err(HostError::from)
    }

    async fn bring_up(
        &self,
        launched: &mut Launched<B::Link, B::Anchor>,
        phases: &mut StartPhases,
    ) -> Result<(), HostError> {
        let Launched { link, anchor } = launched;
        let after = self.timeouts.handshake;
        let deadline = Instant::now() + after;
        let agent = tokio::select! {
            result = timeout_at(deadline, link.handshake(deadline)) => result
                .map_err(|_| AgentError::Timeout { phase: AgentPhase::Handshake, after })??,
            exit = anchor.exited() => return Err(HostError::AnchorExited(exit)),
        };
        phases.connected();
        info!(version = agent.version, "wisp-agent connected");
        let after = self.timeouts.ready;
        let deadline = Instant::now() + after;
        tokio::select! {
            result = timeout_at(deadline, link.wait_ready(deadline)) => result
                .map_err(|_| AgentError::Timeout { phase: AgentPhase::Ready, after })??,
            exit = anchor.exited() => return Err(HostError::AnchorExited(exit)),
        }
        Ok(())
    }
}

async fn supervise<L: AgentLink, A: Anchor>(
    mut launched: Launched<L, A>,
    state: Arc<watch::Sender<EngineState>>,
    transport: SharedTransport,
    mut stop_requests: oneshot::Receiver<StopReply>,
    shutdown_timeout: Duration,
) {
    let failed = |error: HostError| {
        transport.send_replace(Connected::default());
        // Stop may already have published Stopping before its request arrives.
        state.send_if_modified(|current| {
            if *current != EngineState::Running {
                return false;
            }
            *current = error.to_state();
            true
        });
    };
    tokio::select! {
        biased;
        Ok(reply) = &mut stop_requests => {
            transport.send_replace(Connected::default());
            let result = shut_down(&mut launched, shutdown_timeout).await;
            let _ = reply.send(result);
        }
        exit = launched.anchor.exited() => {
            stop_requests.close();
            let error = HostError::AnchorExited(exit);
            warn!(error = %error, "engine stopped unexpectedly");
            failed(error);
        }
        failure = launched.link.failure() => {
            // GH-312: the agent stays up when a daemon exhausts its restart budget.
            // A concurrent Start must join this cleanup before reusing the guest.
            stop_requests.close();
            warn!(error = %failure, "the running engine failed");
            failed(HostError::Agent(failure));
            if let Err(error) = shut_down(&mut launched, shutdown_timeout).await {
                warn!(%error, "could not shut down the failed engine cleanly");
            }
        }
    }
}

async fn shut_down<L: AgentLink, A: Anchor>(
    launched: &mut Launched<L, A>,
    after: Duration,
) -> Result<(), AgentError> {
    let graceful = match timeout(after, launched.link.shutdown(after)).await {
        Ok(Err(AgentError::Closed)) => Ok(()),
        Ok(result) => result,
        Err(_) => Err(AgentError::Timeout {
            phase: AgentPhase::Shutdown,
            after,
        }),
    };
    if timeout(ANCHOR_EXIT_GRACE, launched.anchor.exited())
        .await
        .is_err()
    {
        launched.anchor.kill().await;
    }
    graceful
}

impl<B: Backend> EngineHost for Supervisor<B> {
    fn state(&self) -> EngineState {
        self.state.borrow().clone()
    }

    fn subscribe(&self) -> watch::Receiver<EngineState> {
        self.state.subscribe()
    }

    fn transport(&self) -> Option<Arc<dyn Transport>> {
        self.transport.borrow().transport.clone()
    }

    fn control(&self) -> Option<Arc<dyn AgentControl>> {
        self.transport.borrow().control.clone()
    }

    async fn refresh(&self) -> EngineState {
        let Ok(engine) = self.engine.try_lock() else {
            return self.state();
        };
        if engine
            .as_ref()
            .is_some_and(|running| !running.task.is_finished())
        {
            return self.state();
        }
        let next = match self.backend.is_installed().await {
            Ok(true) => EngineState::Stopped,
            Ok(false) => EngineState::NotInstalled,
            Err(e) => e.to_state(),
        };
        let keep_failure =
            next == EngineState::Stopped && matches!(self.state(), EngineState::Failed { .. });
        if !keep_failure {
            self.set(next);
        }
        drop(engine);
        self.state()
    }

    async fn start(&self) -> Result<(), HostError> {
        self.start_reporting().await.map(drop)
    }

    fn lazy_start_permit(&self) -> Option<impl Send + 'static> {
        self.lazy_starts.clone().try_read_owned().ok()
    }

    async fn stop(&self) -> Result<(), HostError> {
        let _exclusive = self.lazy_starts.write().await;
        let mut engine = self.engine.lock().await;
        self.stop_locked(&mut engine).await
    }

    async fn erase(&self, reinstall: bool) -> Result<(), HostError> {
        let _exclusive = self
            .lazy_starts
            .try_write()
            .map_err(|_| HostError::EngineBusy)?;
        let mut engine = self.engine.try_lock().map_err(|_| HostError::EngineBusy)?;
        self.backend.preflight().await?;
        if !self.backend.is_installed().await? {
            return Err(HostError::EraseUnsupported);
        }
        self.backend.verify_replacement().await?;
        self.stop_locked(&mut engine).await?;
        self.verified.store(false, Ordering::Relaxed);
        if let Err(error) = self.backend.remove_installation().await {
            self.set(error.to_state());
            return Err(error);
        }
        self.set(EngineState::NotInstalled);
        if reinstall {
            self.start_locked(&mut engine).await?;
        }
        Ok(())
    }

    async fn start_reporting(&self) -> Result<Started, HostError> {
        let mut engine = self.engine.lock().await;
        self.start_locked(&mut engine).await
    }

    async fn with_stopped<T: Send>(
        &self,
        stop_running: bool,
        operation: impl Future<Output = T> + Send,
    ) -> Result<Option<T>, HostError> {
        let mut engine = self.engine.lock().await;
        let was_running = engine.as_ref().is_some_and(RunningEngine::is_alive);
        if was_running && !stop_running {
            return Ok(None);
        }
        self.stop_locked(&mut engine).await?;
        let output = operation.await;
        if was_running {
            self.start_locked(&mut engine).await?;
        }
        Ok(Some(output))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use wisp_core::{ErrorCode, HasErrorCode};

    use super::*;
    use crate::{engine::AgentInfo, wsl::WslError};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Step {
        Ok,
        Fail,
        Hang,
    }

    impl Step {
        async fn run(self) -> Result<(), AgentError> {
            tokio::task::yield_now().await;
            match self {
                Self::Ok => Ok(()),
                Self::Fail => Err(AgentError::Failed("dockerd crashed".to_owned())),
                Self::Hang => std::future::pending().await,
            }
        }
    }

    struct Script {
        wsl_missing: bool,
        park: bool,
        reject_after_probe: bool,
        foreign: bool,
        installed: bool,
        bundled: Option<Release>,
        in_guest: Option<Release>,
        release_reads: usize,
        upgrade_applies: bool,
        checks: Duration,
        boot: Duration,
        launch: Step,
        handshake: Step,
        ready: Step,
        fail_after_ready: bool,
        shutdown: Step,
        exit_on_shutdown: bool,
        calls: Vec<&'static str>,
        anchor: Option<watch::Sender<Option<AnchorExit>>>,
    }

    impl Default for Script {
        fn default() -> Self {
            Self {
                wsl_missing: false,
                park: false,
                reject_after_probe: false,
                foreign: false,
                installed: true,
                bundled: Some(release("0.1.0")),
                in_guest: Some(release("0.1.0")),
                release_reads: 0,
                upgrade_applies: true,
                checks: Duration::ZERO,
                boot: Duration::ZERO,
                launch: Step::Ok,
                handshake: Step::Ok,
                ready: Step::Ok,
                fail_after_ready: false,
                shutdown: Step::Ok,
                exit_on_shutdown: true,
                calls: Vec::new(),
                anchor: None,
            }
        }
    }

    fn release(version: &str) -> Release {
        Release::parse(&format!("WISP_DISTRO_VERSION={version}\n")).unwrap()
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<StdMutex<Script>>);

    impl Fake {
        fn with(edit: impl FnOnce(&mut Script)) -> Self {
            let fake = Self::default();
            edit(&mut fake.script());
            fake
        }

        fn script(&self) -> std::sync::MutexGuard<'_, Script> {
            self.0.lock().unwrap()
        }

        fn call(&self, name: &'static str) {
            self.script().calls.push(name);
        }

        fn calls(&self) -> Vec<&'static str> {
            self.script().calls.clone()
        }

        fn crash(&self, code: i32) {
            let anchor = self.script().anchor.clone().unwrap();
            anchor.send_replace(Some(AnchorExit { code: Some(code) }));
        }
    }

    struct FakeLink(Fake);

    impl AgentLink for FakeLink {
        async fn handshake(&mut self, _deadline: Instant) -> Result<AgentInfo, AgentError> {
            self.0.call("handshake");
            let step = self.0.script().handshake;
            step.run().await.map(|()| AgentInfo {
                version: "0.1.0".to_owned(),
            })
        }

        async fn wait_ready(&mut self, _deadline: Instant) -> Result<(), AgentError> {
            self.0.call("ready");
            let step = self.0.script().ready;
            step.run().await
        }

        async fn failure(&mut self) -> AgentError {
            let failed = std::mem::take(&mut self.0.script().fail_after_ready);
            if failed {
                AgentError::Failed("dockerd exhausted its restarts".into())
            } else {
                std::future::pending().await
            }
        }

        fn transport(&self) -> Option<Arc<dyn Transport>> {
            Some(Arc::new(self.0.clone()))
        }

        fn control(&self) -> Option<Arc<dyn AgentControl>> {
            Some(Arc::new(self.0.clone()))
        }

        async fn shutdown(&mut self, _timeout: Duration) -> Result<(), AgentError> {
            self.0.call("shutdown");
            let (step, exit) = {
                let script = self.0.script();
                (script.shutdown, script.exit_on_shutdown)
            };
            let result = step.run().await;
            if exit {
                self.0.crash(0);
            }
            result
        }
    }

    impl Transport for Fake {
        fn kind(&self) -> crate::engine::TransportKind {
            crate::engine::TransportKind::StdioMux
        }

        fn connect(&self) -> crate::engine::ConnectFuture<'_> {
            unreachable!()
        }
    }

    impl AgentControl for Fake {
        fn request(&self, _: wisp_agent_proto::Request) -> crate::engine::RequestFuture<'_> {
            unreachable!()
        }
    }

    struct FakeAnchor {
        fake: Fake,
        exit: watch::Sender<Option<AnchorExit>>,
    }

    impl Anchor for FakeAnchor {
        async fn exited(&mut self) -> AnchorExit {
            let mut exit = self.exit.subscribe();
            let result = exit.wait_for(Option::is_some).await.map(|e| *e);
            match result {
                Ok(Some(exit)) => exit,
                _ => std::future::pending().await,
            }
        }

        async fn kill(&mut self) {
            self.fake.call("kill");
            self.exit.send_replace(Some(AnchorExit { code: None }));
        }
    }

    impl Backend for Fake {
        type Link = FakeLink;
        type Anchor = FakeAnchor;

        async fn preflight(&self) -> Result<(), HostError> {
            self.call("preflight");
            let checks = self.script().checks;
            tokio::time::sleep(checks).await;
            let script = self.script();
            if script.wsl_missing || script.reject_after_probe {
                return Err(WslError::NotInstalled.into());
            }
            Ok(())
        }

        async fn is_installed(&self) -> Result<bool, HostError> {
            tokio::task::yield_now().await;
            if self.script().wsl_missing {
                return Err(WslError::NotInstalled.into());
            }
            if self.script().foreign {
                return Err(WslError::NotManaged {
                    distro: crate::wsl::DistroName::default(),
                    found: Some("C:\\elsewhere".into()),
                    expected: "C:\\wisp\\distro".into(),
                }
                .into());
            }
            Ok(self.script().installed)
        }

        async fn bundled_release(&self) -> Result<Option<Release>, HostError> {
            let checks = self.script().checks;
            tokio::time::sleep(checks).await;
            Ok(self.script().bundled.clone())
        }

        async fn installed_release(&self) -> Result<Option<Release>, HostError> {
            self.script().release_reads += 1;
            let boot = self.script().boot;
            tokio::time::sleep(boot).await;
            if self.calls().last() == Some(&"upgrade") {
                self.call("readback");
            }
            Ok(self.script().in_guest.clone())
        }

        async fn park(&self) -> ParkResult<'_, FakeLink, FakeAnchor> {
            if !self.script().park {
                return Ok(None);
            }
            self.call("park");
            let release = self.installed_release().await?;
            let exit = watch::Sender::new(None);
            self.script().anchor = Some(exit.clone());
            Ok(Some(ParkedLaunch {
                release,
                anchor: FakeAnchor {
                    fake: self.clone(),
                    exit,
                },
                resume: Box::pin(async move {
                    self.call("resume");
                    let step = self.script().launch;
                    step.run().await?;
                    Ok(FakeLink(self.clone()))
                }),
            }))
        }

        async fn install(&self) -> Result<(), HostError> {
            self.call("install");
            tokio::task::yield_now().await;
            let mut script = self.script();
            script.installed = true;
            script.in_guest = script.bundled.clone();
            Ok(())
        }

        async fn verify_replacement(&self) -> Result<(), HostError> {
            self.script()
                .bundled
                .as_ref()
                .map(|_| ())
                .ok_or(HostError::NoReplacement)
        }

        async fn remove_installation(&self) -> Result<(), HostError> {
            self.call("remove");
            self.script().installed = false;
            Ok(())
        }

        async fn upgrade(&self) -> Result<(), HostError> {
            self.call("upgrade");
            let mut script = self.script();
            if script.upgrade_applies {
                script.in_guest = script.bundled.clone();
            }
            Ok(())
        }

        async fn launch(&self) -> Result<Launched<FakeLink, FakeAnchor>, HostError> {
            self.call("launch");
            let step = self.script().launch;
            step.run().await?;
            let exit = watch::Sender::new(None);
            self.script().anchor = Some(exit.clone());
            Ok(Launched {
                link: FakeLink(self.clone()),
                anchor: FakeAnchor {
                    fake: self.clone(),
                    exit,
                },
            })
        }

        async fn halt(&self) -> Result<(), HostError> {
            self.call("halt");
            tokio::task::yield_now().await;
            Ok(())
        }
    }

    fn supervisor(fake: &Fake) -> Supervisor<Fake> {
        Supervisor::new(fake.clone(), Timeouts::default())
    }

    fn record(supervisor: &Supervisor<Fake>) -> Arc<StdMutex<Vec<&'static str>>> {
        let seen = Arc::new(StdMutex::new(vec![supervisor.state().as_str()]));
        let mut states = supervisor.subscribe();
        let log = seen.clone();
        tokio::spawn(async move {
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().as_str();
                log.lock().unwrap().push(state);
            }
        });
        seen
    }

    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    fn failure_code(state: &EngineState) -> ErrorCode {
        match state {
            EngineState::Failed { code, .. } => *code,
            other => panic!("expected a failed state, got {other}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reset_reimports_and_starts_while_purge_defers_reinstall() {
        for reinstall in [true, false] {
            let fake = Fake::default();
            let host = supervisor(&fake);
            host.start().await.unwrap();
            host.erase(reinstall).await.unwrap();
            if !reinstall {
                assert_eq!(host.state(), EngineState::NotInstalled);
                assert!(!fake.script().installed);
                host.start().await.unwrap();
            }
            assert_eq!(host.state(), EngineState::Running);
            let operations: Vec<_> = fake
                .calls()
                .into_iter()
                .filter(|op| matches!(*op, "halt" | "remove" | "install"))
                .collect();
            assert_eq!(operations, ["halt", "remove", "install"]);
            host.stop().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn foreign_installations_and_missing_bundles_are_never_erased() {
        for foreign in [true, false] {
            let fake = Fake::with(|script| {
                script.foreign = foreign;
                if !foreign {
                    script.bundled = None;
                }
            });
            assert!(supervisor(&fake).erase(true).await.is_err());
            assert!(!fake.calls().contains(&"remove"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_matching_carrier_becomes_the_agent_after_both_checks() {
        let fake = Fake::with(|s| {
            s.park = true;
            s.checks = Duration::from_millis(300);
            s.boot = Duration::from_secs(4);
        });
        let host = supervisor(&fake);
        let began = Instant::now();
        host.start().await.unwrap();
        assert!(began.elapsed() < Duration::from_millis(4100));
        assert_eq!(
            fake.calls(),
            ["preflight", "park", "resume", "handshake", "ready"],
        );
        host.stop().await.unwrap();
        host.start().await.unwrap();
        assert!(fake.calls().ends_with(&["launch", "handshake", "ready"]));
        host.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn upgrades_use_one_probe_and_one_independent_readback() {
        for park in [false, true] {
            for in_guest in [None, Some(release("0.0.9"))] {
                for applies in [false, true] {
                    let fake = Fake::with(|s| {
                        s.park = park;
                        s.in_guest = in_guest.clone();
                        s.boot = Duration::from_secs(1);
                        s.upgrade_applies = applies;
                    });
                    let host = supervisor(&fake);
                    let result = host.start().await;
                    assert_eq!(fake.script().release_reads, 2);
                    assert!(!fake.calls().contains(&"resume"));
                    assert!(fake.calls().ends_with(if applies {
                        &["readback", "halt", "launch", "handshake", "ready"]
                    } else {
                        &["readback", "halt"]
                    }));
                    if applies {
                        result.unwrap();
                        host.stop().await.unwrap();
                    } else {
                        assert!(matches!(result, Err(HostError::UpgradeMismatch { .. })));
                    }
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_different_build_at_the_same_version_is_dropped_before_upgrading() {
        let fake = Fake::with(|s| {
            s.park = true;
            s.in_guest = Release::parse("WISP_DISTRO_VERSION=0.1.0\nBUILD_COMMIT=obsolete\n");
        });
        let host = supervisor(&fake);
        host.start().await.unwrap();
        assert_eq!(
            fake.calls(),
            [
                "preflight",
                "park",
                "kill",
                "upgrade",
                "readback",
                "halt",
                "launch",
                "handshake",
                "ready"
            ],
        );
        host.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_preflight_cannot_resume_a_parked_carrier() {
        let fake = Fake::with(|s| {
            s.park = true;
            s.reject_after_probe = true;
            s.checks = Duration::from_millis(300);
        });
        let host = supervisor(&fake);
        assert!(host.start().await.is_err());
        assert_eq!(fake.calls(), ["preflight", "park", "kill"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_upgrade_after_a_missing_release_never_launches_an_agent() {
        let fake = Fake::with(|s| {
            s.park = true;
            s.in_guest = None;
            s.upgrade_applies = false;
        });
        let host = supervisor(&fake);
        assert!(matches!(
            host.start().await,
            Err(HostError::UpgradeMismatch { .. }),
        ));
        assert_eq!(
            fake.calls(),
            ["preflight", "park", "kill", "upgrade", "readback", "halt"],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_resume_kills_the_anchor_before_halting() {
        let fake = Fake::with(|s| {
            s.park = true;
            s.launch = Step::Fail;
        });
        let host = supervisor(&fake);
        assert!(host.start().await.is_err());
        assert_eq!(
            fake.calls(),
            ["preflight", "park", "resume", "kill", "halt"],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_wsl_checks_run_while_the_vm_boots() {
        let fake = Fake::with(|s| {
            s.checks = Duration::from_millis(300);
            s.boot = Duration::from_secs(4);
        });
        let supervisor = supervisor(&fake);
        let began = Instant::now();
        supervisor.start().await.unwrap();
        assert!(
            began.elapsed() < Duration::from_millis(4100),
            "GH-291: preflight and the bundle read overlap the release read, took {:?}",
            began.elapsed(),
        );
        assert_eq!(fake.calls(), ["preflight", "launch", "handshake", "ready"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_preflight_installs_nothing_while_the_check_ran() {
        let fake = Fake::with(|s| {
            s.wsl_missing = true;
            s.installed = false;
            s.checks = Duration::from_millis(300);
        });
        let supervisor = supervisor(&fake);
        assert!(supervisor.start().await.is_err());
        assert_eq!(fake.calls(), ["preflight"]);
    }

    #[tokio::test(start_paused = true)]
    async fn installs_starts_and_stops() {
        let fake = Fake::with(|s| s.installed = false);
        let supervisor = supervisor(&fake);
        let seen = record(&supervisor);
        assert_eq!(supervisor.refresh().await, EngineState::NotInstalled);
        settle().await;
        supervisor.start().await.unwrap();
        settle().await;
        assert_eq!(supervisor.state(), EngineState::Running);
        supervisor.stop().await.unwrap();
        settle().await;
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "stopped",
                "not_installed",
                "starting",
                "running",
                "stopping",
                "stopped",
            ],
        );
        assert_eq!(
            fake.calls(),
            [
                "preflight",
                "install",
                "launch",
                "handshake",
                "ready",
                "shutdown",
                "halt",
            ],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn upgrades_when_the_release_differs() {
        let fake = Fake::with(|s| s.in_guest = Some(release("0.0.9")));
        let supervisor = supervisor(&fake);
        assert_eq!(
            supervisor.ensure_installed().await.unwrap(),
            Installed::Upgraded {
                from: Some(release("0.0.9")),
                to: release("0.1.0"),
            },
        );
        assert_eq!(fake.calls(), ["upgrade", "readback", "halt"]);
        assert!(!supervisor.guest_dirty.load(Ordering::Relaxed));
    }

    #[tokio::test(start_paused = true)]
    async fn a_foreign_distro_with_the_same_name_is_not_touched() {
        let fake = Fake::with(|s| {
            s.foreign = true;
            s.in_guest = None;
        });
        let supervisor = supervisor(&fake);
        assert_eq!(
            failure_code(&supervisor.refresh().await),
            ErrorCode::Conflict,
        );
        let err = supervisor.start().await.unwrap_err();
        assert!(err.to_string().contains("not managed by Wisp"), "{err}");
        assert_eq!(failure_code(&supervisor.state()), ErrorCode::Conflict);
        supervisor.stop().await.unwrap();
        assert_eq!(fake.calls(), ["preflight"]);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_a_current_install() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        assert_eq!(
            supervisor.ensure_installed().await.unwrap(),
            Installed::Current(release("0.1.0")),
        );
        assert!(fake.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_the_install_without_a_bundle() {
        let fake = Fake::with(|s| {
            s.bundled = None;
            s.in_guest = Some(release("0.0.1"));
        });
        let supervisor = supervisor(&fake);
        assert_eq!(
            supervisor.ensure_installed().await.unwrap(),
            Installed::Unverified,
        );
        assert!(fake.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_upgrade_that_does_not_apply_fails_the_start() {
        let fake = Fake::with(|s| {
            s.in_guest = Some(release("0.0.9"));
            s.upgrade_applies = false;
        });
        let supervisor = supervisor(&fake);
        let err = supervisor.start().await.unwrap_err();
        assert!(matches!(err, HostError::UpgradeMismatch { .. }));
        assert_eq!(failure_code(&supervisor.state()), ErrorCode::DistroCorrupt);
        assert!(!fake.calls().contains(&"launch"));
    }

    #[tokio::test(start_paused = true)]
    async fn missing_wsl_fails_before_touching_the_guest() {
        let fake = Fake::with(|s| s.wsl_missing = true);
        let supervisor = supervisor(&fake);
        assert_eq!(
            failure_code(&supervisor.refresh().await),
            ErrorCode::WslMissing,
        );
        let err = supervisor.start().await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::WslMissing);
        assert_eq!(fake.calls(), ["preflight"]);
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_timeout_kills_the_anchor_and_halts() {
        let fake = Fake::with(|s| s.handshake = Step::Hang);
        let supervisor = supervisor(&fake);
        let started = Instant::now();
        let err = supervisor.start().await.unwrap_err();
        assert!(matches!(
            err,
            HostError::Agent(AgentError::Timeout {
                phase: AgentPhase::Handshake,
                ..
            }),
        ));
        assert_eq!(started.elapsed(), Timeouts::default().handshake);
        assert_eq!(
            failure_code(&supervisor.state()),
            ErrorCode::EngineStartTimeout,
        );
        assert_eq!(
            fake.calls(),
            ["preflight", "launch", "handshake", "kill", "halt"],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ready_failure_is_reported() {
        let fake = Fake::with(|s| s.ready = Step::Fail);
        let supervisor = supervisor(&fake);
        let err = supervisor.start().await.unwrap_err();
        assert!(err.to_string().contains("dockerd crashed"));
        assert_eq!(failure_code(&supervisor.state()), ErrorCode::EngineFailed);
        assert!(fake.calls().ends_with(&["ready", "kill", "halt"]));
    }

    #[tokio::test(start_paused = true)]
    async fn ready_timeout_uses_its_own_deadline() {
        let fake = Fake::with(|s| s.ready = Step::Hang);
        let supervisor = supervisor(&fake);
        let started = Instant::now();
        let err = supervisor.start().await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::EngineStartTimeout);
        assert_eq!(started.elapsed(), Timeouts::default().ready);
    }

    #[tokio::test(start_paused = true)]
    async fn anchor_exit_during_startup_fails_fast() {
        let fake = Fake::with(|s| s.handshake = Step::Hang);
        let supervisor = Arc::new(supervisor(&fake));
        let start = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.start().await }
        });
        settle().await;
        assert_eq!(supervisor.state(), EngineState::Starting);
        fake.crash(1);
        let err = start.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            HostError::AnchorExited(AnchorExit { code: Some(1) }),
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn unexpected_exit_while_running_marks_failed_and_allows_restart() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap();
        fake.crash(137);
        settle().await;
        assert_eq!(failure_code(&supervisor.state()), ErrorCode::EngineFailed);
        assert_eq!(
            failure_code(&supervisor.refresh().await),
            ErrorCode::EngineFailed,
        );
        supervisor.start().await.unwrap();
        assert_eq!(supervisor.state(), EngineState::Running);
        assert_eq!(
            fake.calls(),
            [
                "preflight",
                "launch",
                "handshake",
                "ready",
                "halt",
                "launch",
                "handshake",
                "ready",
            ],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_terminal_report_during_stop_cannot_overwrite_stopping() {
        let fake = Fake::with(|s| s.fail_after_ready = true);
        let launched = fake.launch().await.unwrap();
        let state = Arc::new(watch::Sender::new(EngineState::Stopping));
        let transport = Arc::new(watch::Sender::new(Connected::default()));
        // Stop has published Stopping and has not yet sent the monitor request.
        let (_stop, requests) = oneshot::channel();
        supervise(
            launched,
            state.clone(),
            transport,
            requests,
            Timeouts::default().shutdown,
        )
        .await;
        assert_eq!(*state.borrow(), EngineState::Stopping);
        assert_eq!(fake.calls(), ["launch", "shutdown"]);
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_failure_revokes_both_paths_and_reaps_the_old_guest_before_restart() {
        let fake = Fake::with(|s| {
            s.fail_after_ready = true;
            s.exit_on_shutdown = false;
        });
        let host = supervisor(&fake);
        host.start().await.unwrap();
        assert!(host.transport().is_some() && host.control().is_some());
        settle().await;
        assert!(matches!(
            host.state(),
            EngineState::Failed {
                code: ErrorCode::EngineFailed,
                message,
            } if message.contains("dockerd"),
        ));
        assert!(host.transport().is_none() && host.control().is_none());
        assert!(fake.calls().ends_with(&["ready", "shutdown"]));
        // The old anchor has not exited. A new Start must wait for cleanup.
        assert_eq!(host.start_reporting().await.unwrap(), Started::Launched);
        assert!(fake.calls().ends_with(&[
            "shutdown",
            "kill",
            "halt",
            "launch",
            "handshake",
            "ready",
        ]));
        assert_eq!(host.state(), EngineState::Running);
        assert!(host.transport().is_some() && host.control().is_some());
        fake.script().exit_on_shutdown = true;
        host.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_start_fails_and_stop_halts_the_guest() {
        let fake = Fake::with(|s| s.launch = Step::Hang);
        let supervisor = Arc::new(supervisor(&fake));
        let start = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.start().await }
        });
        settle().await;
        assert_eq!(supervisor.state(), EngineState::Starting);
        start.abort();
        assert!(start.await.unwrap_err().is_cancelled());
        assert_eq!(failure_code(&supervisor.state()), ErrorCode::EngineFailed);
        supervisor.stop().await.unwrap();
        assert_eq!(supervisor.state(), EngineState::Stopped);
        assert_eq!(fake.calls(), ["preflight", "launch", "halt"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_stop_fails_and_the_next_stop_halts() {
        let fake = Fake::with(|s| {
            s.shutdown = Step::Hang;
            s.exit_on_shutdown = false;
        });
        let supervisor = Arc::new(supervisor(&fake));
        supervisor.start().await.unwrap();
        let stop = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.stop().await }
        });
        settle().await;
        assert_eq!(supervisor.state(), EngineState::Stopping);
        stop.abort();
        assert!(stop.await.unwrap_err().is_cancelled());
        assert_eq!(failure_code(&supervisor.state()), ErrorCode::EngineFailed);
        supervisor.stop().await.unwrap();
        assert_eq!(supervisor.state(), EngineState::Stopped);
        assert_eq!(fake.calls().last(), Some(&"halt"));
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_stop_fences_lazy_launch_and_reopens_on_cancellation() {
        let fake = Fake::with(|s| s.exit_on_shutdown = false);
        let host = Arc::new(supervisor(&fake));
        host.start().await.unwrap();
        // A shared launch task can be scheduled but not yet polled.
        let accepted = host.lazy_start_permit().unwrap();
        let stopping = tokio::spawn({
            let host = host.clone();
            async move { host.stop().await }
        });
        settle().await;
        assert!(host.lazy_start_permit().is_none());
        assert_eq!(host.state(), EngineState::Running);
        drop(accepted);
        settle().await;
        assert_eq!(host.state(), EngineState::Stopping);
        assert!(host.lazy_start_permit().is_none());
        stopping.abort();
        assert!(stopping.await.unwrap_err().is_cancelled());
        assert!(host.lazy_start_permit().is_some());
        host.stop().await.unwrap();
        assert_eq!(host.state(), EngineState::Stopped);
        assert!(host.lazy_start_permit().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_stop_is_reaped_before_the_next_start() {
        let fake = Fake::with(|s| s.exit_on_shutdown = false);
        let host = Arc::new(supervisor(&fake));
        host.start().await.unwrap();
        let stop = tokio::spawn({
            let host = host.clone();
            async move { host.stop().await }
        });
        settle().await;
        assert_eq!(host.state(), EngineState::Stopping);
        stop.abort();
        assert!(stop.await.unwrap_err().is_cancelled());
        assert_eq!(host.start_reporting().await.unwrap(), Started::Launched);
        assert!(fake.calls().ends_with(&[
            "shutdown",
            "kill",
            "halt",
            "launch",
            "handshake",
            "ready",
        ]));
        fake.script().exit_on_shutdown = true;
        host.stop().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stop_without_a_started_guest_does_not_halt() {
        let fake = Fake::with(|s| s.wsl_missing = true);
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap_err();
        supervisor.stop().await.unwrap();
        assert_eq!(supervisor.state(), EngineState::Stopped);
        assert_eq!(fake.calls(), ["preflight"]);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_after_a_crash_halts_and_resets() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap();
        fake.crash(1);
        settle().await;
        supervisor.stop().await.unwrap();
        assert_eq!(supervisor.state(), EngineState::Stopped);
        assert_eq!(fake.calls().last(), Some(&"halt"));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_timeout_is_an_error_but_the_guest_stops() {
        let fake = Fake::with(|s| {
            s.shutdown = Step::Hang;
            s.exit_on_shutdown = false;
        });
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap();
        let err = supervisor.stop().await.unwrap_err();
        assert!(matches!(
            err,
            HostError::Agent(AgentError::Timeout {
                phase: AgentPhase::Shutdown,
                ..
            }),
        ));
        assert_eq!(err.code(), ErrorCode::EngineFailed);
        assert_eq!(supervisor.state(), EngineState::Stopped);
        assert!(fake.calls().ends_with(&["shutdown", "kill", "halt"]));
    }

    #[tokio::test(start_paused = true)]
    async fn agent_that_does_not_exit_after_shutdown_is_killed() {
        let fake = Fake::with(|s| s.exit_on_shutdown = false);
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap();
        supervisor.stop().await.unwrap();
        assert!(fake.calls().ends_with(&["shutdown", "kill", "halt"]));
    }

    #[tokio::test(start_paused = true)]
    async fn start_and_stop_are_idempotent() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        supervisor.stop().await.unwrap();
        supervisor.start().await.unwrap();
        supervisor.start().await.unwrap();
        supervisor.stop().await.unwrap();
        supervisor.stop().await.unwrap();
        assert_eq!(
            fake.calls(),
            [
                "preflight",
                "launch",
                "handshake",
                "ready",
                "shutdown",
                "halt"
            ],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_starts_launch_once() {
        let fake = Fake::default();
        let supervisor = Arc::new(supervisor(&fake));
        let starts: Vec<_> = (0..3)
            .map(|_| {
                let supervisor = supervisor.clone();
                tokio::spawn(async move { supervisor.start().await })
            })
            .collect();
        for start in starts {
            start.await.unwrap().unwrap();
        }
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| **call == "launch")
                .count(),
            1,
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_restart_skips_the_install_check_until_a_start_fails() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap();
        supervisor.stop().await.unwrap();
        fake.script().installed = false;
        supervisor.start().await.unwrap();
        assert!(!fake.calls().contains(&"install"), "{:?}", fake.calls());
        supervisor.stop().await.unwrap();
        fake.script().ready = Step::Fail;
        supervisor.start().await.unwrap_err();
        fake.script().ready = Step::Ok;
        supervisor.start().await.unwrap();
        assert!(
            fake.calls().contains(&"install"),
            "a failed start checks the image again: {:?}",
            fake.calls(),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stop_after_a_failed_start_resets_to_stopped() {
        let fake = Fake::with(|s| s.ready = Step::Fail);
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap_err();
        supervisor.stop().await.unwrap();
        assert_eq!(supervisor.state(), EngineState::Stopped);
    }

    #[tokio::test(start_paused = true)]
    async fn start_reporting_tells_whether_it_launched() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        assert_eq!(
            supervisor.start_reporting().await.unwrap(),
            Started::Launched,
        );
        assert_eq!(
            supervisor.start_reporting().await.unwrap(),
            Started::AlreadyRunning,
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_during_an_operation_on_the_stopped_engine_waits_for_it() {
        let fake = Fake::default();
        let supervisor = Arc::new(supervisor(&fake));
        let (finish, finished) = oneshot::channel::<()>();
        let operation = tokio::spawn({
            let supervisor = supervisor.clone();
            let fake = fake.clone();
            async move {
                supervisor
                    .with_stopped(false, async move {
                        fake.call("compact");
                        let _ = finished.await;
                        fake.call("compacted");
                    })
                    .await
            }
        });
        settle().await;
        assert!(
            supervisor.lazy_start_permit().is_some(),
            "disk maintenance queues clients",
        );
        let start = tokio::spawn({
            let supervisor = supervisor.clone();
            async move { supervisor.start().await }
        });
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(!start.is_finished());
        assert_eq!(supervisor.state(), EngineState::Stopped);
        assert_eq!(fake.calls(), ["compact"]);
        finish.send(()).unwrap();
        operation.await.unwrap().unwrap();
        start.await.unwrap().unwrap();
        assert_eq!(
            fake.calls(),
            [
                "compact",
                "compacted",
                "preflight",
                "launch",
                "handshake",
                "ready",
            ],
        );
        assert_eq!(supervisor.state(), EngineState::Running);
    }

    #[tokio::test(start_paused = true)]
    async fn an_operation_on_the_stopped_engine_restarts_it_if_it_ran() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap();
        let state = supervisor
            .with_stopped(true, async {
                fake.call("compact");
                supervisor.state()
            })
            .await
            .unwrap();
        assert_eq!(state, Some(EngineState::Stopped));
        assert_eq!(supervisor.state(), EngineState::Running);
        assert_eq!(
            fake.calls(),
            [
                "preflight",
                "launch",
                "handshake",
                "ready",
                "shutdown",
                "halt",
                "compact",
                "launch",
                "handshake",
                "ready",
            ],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_operation_on_a_stopped_engine_leaves_it_stopped() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        supervisor
            .with_stopped(false, async { fake.call("compact") })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(supervisor.state(), EngineState::Stopped);
        assert_eq!(fake.calls(), ["compact"]);
    }

    /// GH-198: the engine started between the caller's look at it and the operation lock.
    #[tokio::test(start_paused = true)]
    async fn an_operation_that_may_not_stop_the_engine_leaves_a_running_one_alone() {
        let fake = Fake::default();
        let supervisor = supervisor(&fake);
        supervisor.start().await.unwrap();
        let output = supervisor
            .with_stopped(false, async { fake.call("compact") })
            .await
            .unwrap();
        assert_eq!(output, None);
        assert_eq!(supervisor.state(), EngineState::Running);
        assert_eq!(fake.calls(), ["preflight", "launch", "handshake", "ready"]);
    }
}
