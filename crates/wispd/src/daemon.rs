use std::{path::PathBuf, sync::Arc};

use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};
use tracing::{info, warn};
use wisp_agent_proto::{
    Reply as AgentReply, Request, Versions,
    daemon::{self, ApplyMode, DaemonSettings},
};
use wisp_core::{Config, EngineState, ErrorCode, resources::EngineStats};
use wisp_engine::relay::{Activity, RequestKind, StartRecord};
use wisp_ipc::{
    EngineVersions, ErrorPayload, Event, EventBus, Handler, Method, Reply, VersionInfo,
};
use wisp_platform::{EngineHost, HostError, engine::AgentControl};

use crate::{
    disk::DiskApi,
    gui::OpenGui,
    metrics::History,
    resources::{ResourceState, request_stats},
    update::UpdateApi,
};

pub struct Daemon<H> {
    engine: Arc<H>,
    config: Arc<watch::Sender<Config>>,
    config_path: PathBuf,
    config_write: tokio::sync::Mutex<()>,
    reporting: watch::Sender<bool>,
    shutdown: Arc<Notify>,
    resources: Arc<ResourceState>,
    disk: Option<Arc<dyn DiskApi>>,
    gui: Arc<dyn OpenGui>,
    metrics: Arc<History>,
    updates: Option<Arc<dyn UpdateApi>>,
    lazy_starts: Arc<StartRecord>,
    activity: Arc<Activity>,
    fast_tasks: bool,
}

impl<H: EngineHost> Daemon<H> {
    pub fn new(
        engine: Arc<H>,
        config: Arc<watch::Sender<Config>>,
        config_path: PathBuf,
        shutdown: Arc<Notify>,
        resources: Arc<ResourceState>,
        gui: Arc<dyn OpenGui>,
    ) -> Self {
        let reporting = watch::Sender::new(config.borrow().general.telemetry);
        Self {
            engine,
            reporting,
            config_write: tokio::sync::Mutex::new(()),
            config,
            config_path,
            shutdown,
            resources,
            disk: None,
            gui,
            metrics: Arc::default(),
            updates: None,
            lazy_starts: Arc::default(),
            activity: Arc::default(),
            fast_tasks: false,
        }
    }

    pub fn with_activity(mut self, activity: Arc<Activity>) -> Self {
        self.activity = activity;
        self
    }

    pub fn with_fast_tasks(mut self, enabled: bool) -> Self {
        self.fast_tasks = enabled;
        self
    }

    pub fn with_lazy_starts(mut self, lazy_starts: Arc<StartRecord>) -> Self {
        self.lazy_starts = lazy_starts;
        self
    }

    pub fn with_updates(mut self, updates: Arc<dyn UpdateApi>) -> Self {
        self.updates = Some(updates);
        self
    }

    fn updates(&self, method: &'static str) -> Result<&dyn UpdateApi, ErrorPayload> {
        self.updates.as_deref().ok_or_else(|| {
            ErrorPayload::new(
                ErrorCode::NotImplemented,
                format!("`{method}` is not available in this wispd"),
            )
        })
    }

    pub fn with_disk(mut self, disk: Arc<dyn DiskApi>) -> Self {
        self.disk = Some(disk);
        self
    }

    pub fn with_metrics(mut self, metrics: Arc<History>) -> Self {
        self.metrics = metrics;
        self
    }

    fn disk(&self, method: &Method) -> Result<&dyn DiskApi, ErrorPayload> {
        self.disk.as_deref().ok_or_else(|| {
            ErrorPayload::new(
                ErrorCode::NotImplemented,
                format!("`{}` needs the WSL engine", method.name()),
            )
        })
    }

    pub fn reporting(&self) -> watch::Receiver<bool> {
        self.reporting.subscribe()
    }

    async fn set_config(&self, mut config: Config, explicit: bool) -> Result<(), ErrorPayload> {
        let guard = self.config_write.lock().await;
        // A stale client, or one predating the telemetry field, must not undo an opt-out.
        if !explicit {
            config.general.telemetry = self.config.borrow().general.telemetry;
        }
        config
            .validate()
            .and_then(|()| Ok(self.resources.check(&config.resources).map(drop)?))
            .and_then(|()| config.save(&self.config_path))
            .map_err(|e| ErrorPayload::from_error(&e))?;
        let daemon = config.docker.daemon.clone();
        if config.general.telemetry != self.config.borrow().general.telemetry {
            self.reporting.send_replace(config.general.telemetry);
        }
        let old = self.config.send_replace(config);
        drop(guard);
        info!(path = %self.config_path.display(), "config saved");
        self.apply_daemon(&old.docker.daemon, daemon).await;
        Ok(())
    }

    async fn apply_daemon(&self, old: &DaemonSettings, new: DaemonSettings) {
        match daemon::classify(old, &new) {
            Ok(change) if change.mode == ApplyMode::Unchanged => return,
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, "cannot compare the daemon.json settings");
                return;
            }
        }
        match self.engine.control() {
            Some(control) => push_daemon(control.as_ref(), new).await,
            None => info!("the daemon.json change applies at the next engine start"),
        }
    }

    async fn erase(&self, confirmation: String, reinstall: bool) -> Result<Reply, ErrorPayload> {
        let expected = if reinstall {
            "RESET WISP"
        } else {
            "PURGE WISP"
        };
        if confirmation != expected {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidArgument,
                "engine deletion was not confirmed",
            ));
        }
        engine_reply(self.engine.erase(reinstall).await)
    }

    async fn restart_engine(&self) -> Result<(), HostError> {
        self.engine.stop().await?;
        self.engine.start().await
    }

    async fn fast_task(
        &self,
        request: wisp_agent_proto::task::TaskRequest,
    ) -> Result<Reply, ErrorPayload> {
        request
            .validate()
            .map_err(|why| ErrorPayload::new(ErrorCode::InvalidArgument, why))?;
        if !self.fast_tasks || wisp_core::policy::current().disable_tools {
            return Err(ErrorPayload::new(
                ErrorCode::NotImplemented,
                "fast tasks require the isolated Wisp profile and permission to use Tools",
            ));
        }
        // A task isn't a Docker container. Hold off idle shutdown and reclaim explicitly.
        let _busy = self.activity.enter(RequestKind::Heavy).await;
        let control = self.engine.control().ok_or_else(|| {
            ErrorPayload::new(ErrorCode::EngineNotRunning, "start the Wisp engine first")
        })?;
        let required = request.required_version();
        if !control
            .protocol_version()
            .is_some_and(|v| v.supports(required))
        {
            return Err(ErrorPayload::new(
                ErrorCode::NotImplemented,
                format!("this fast task requires agent protocol {required} or later"),
            ));
        }
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            control.request(Request::FastTask(request)),
        )
        .await
        .map_err(|_| {
            ErrorPayload::new(
                ErrorCode::IpcTimeout,
                "fast task timed out, outcome unknown",
            )
        })?
        .map_err(|e| ErrorPayload::from_error(&e))?;
        match result {
            AgentReply::FastTask(result) => Ok(Reply::FastTask(result)),
            _ => Err(ErrorPayload::new(
                ErrorCode::AgentProtocol,
                "unexpected reply to fast task",
            )),
        }
    }

    async fn stats(&self) -> Result<EngineStats, ErrorPayload> {
        let control = self.engine.control().ok_or_else(|| {
            ErrorPayload::new(ErrorCode::EngineNotRunning, "the engine is not running")
        })?;
        let stats = request_stats(control.as_ref())
            .await
            .map_err(|e| ErrorPayload::from_error(&e))?;
        Ok(EngineStats {
            lazy_start: self.lazy_starts.last(),
            ..self.resources.engine_stats(&stats)
        })
    }

    /// Asks wisp-agent, which read dockerd's `/version` when dockerd started. Going through
    /// the relay instead would count as engine use and keep an idle engine running (GH-83).
    async fn engine_versions(&self) -> Result<Option<EngineVersions>, ErrorPayload> {
        let Some(control) = self.engine.control() else {
            return Ok(None);
        };
        match control.request(Request::Health).await {
            Ok(AgentReply::Health(health)) => {
                let transport = self.engine.transport().map(|t| t.kind().to_string());
                Ok(Some(engine_versions(health.versions, transport)))
            }
            Ok(other) => Err(ErrorPayload::new(
                ErrorCode::AgentProtocol,
                format!("unexpected reply to health: {other:?}"),
            )),
            Err(e) => Err(ErrorPayload::from_error(&e)),
        }
    }
}

fn engine_versions(versions: Versions, transport: Option<String>) -> EngineVersions {
    EngineVersions {
        transport,
        agent: versions.agent,
        dockerd: versions.dockerd,
        containerd: versions.containerd,
    }
}

fn engine_reply(result: Result<(), HostError>) -> Result<Reply, ErrorPayload> {
    result
        .map(|()| Reply::Ok)
        .map_err(|e| ErrorPayload::from_error(&e))
}

impl<H: EngineHost> Handler for Daemon<H> {
    async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
        match method {
            Method::GetState => Ok(Reply::State(self.engine.state())),
            Method::FastTask(request) => self.fast_task(request).await,
            Method::StartEngine => engine_reply(self.engine.start().await),
            Method::StopEngine => engine_reply(self.engine.stop().await),
            Method::RestartEngine => engine_reply(self.restart_engine().await),
            Method::ResetEngine(text) => self.erase(text, true).await,
            Method::PurgeEngine(text) => self.erase(text, false).await,
            Method::GetConfig => Ok(Reply::Config(Box::new(self.config.borrow().clone()))),
            Method::SetConfig(config) => self.set_config(*config, false).await.map(|()| Reply::Ok),
            Method::SetConfigWithTelemetry(config) => {
                self.set_config(*config, true).await.map(|()| Reply::Ok)
            }
            Method::GetVersion => Ok(Reply::Version(VersionInfo::current())),
            Method::GetStats => self.stats().await.map(|s| Reply::Stats(Box::new(s))),
            Method::GetEngineVersions => self.engine_versions().await.map(Reply::EngineVersions),
            Method::GetMetrics => Ok(Reply::Metrics(self.metrics.snapshot())),
            Method::Shutdown => {
                info!("shutdown requested over IPC");
                self.shutdown.notify_one();
                Ok(Reply::Ok)
            }
            Method::DiskUsage => self
                .disk(&method)?
                .usage()
                .await
                .map(|report| Reply::Disk(Box::new(report))),
            Method::DiskTrim => self.disk(&method)?.trim().await.map(Reply::DiskTrim),
            Method::DiskCompact(params) => self
                .disk(&method)?
                .compact(params.unwrap_or_default().running_engine)
                .await
                .map(Reply::DiskCompact),
            Method::GetUpdate => Ok(Reply::Update(Box::new(self.updates("get_update")?.state()))),
            Method::CheckUpdate => self
                .updates("check_update")?
                .check()
                .map(|state| Reply::Update(Box::new(state))),
            Method::InstallUpdate(params) => self
                .updates("install_update")?
                .install(params)
                .await
                .map(|()| Reply::Ok),
            Method::DowngradeUpdate(params) => self
                .updates("downgrade_update")?
                .downgrade(params)
                .map(|()| Reply::Ok),
            Method::ShowGui(request) => self
                .gui
                .show(request)
                .map(|_| Reply::Ok)
                .map_err(|e| ErrorPayload::from_error(&e)),
        }
    }
}

/// The agent compares the settings with the ones dockerd runs with, so its verdict is the one
/// that counts: a restart-only change saved earlier makes a later reloadable one wait too.
async fn push_daemon(control: &dyn AgentControl, settings: DaemonSettings) {
    match control
        .request(Request::ApplyDaemon(Box::new(settings)))
        .await
    {
        Ok(AgentReply::Daemon(change)) => match change.mode {
            ApplyMode::Unchanged => {}
            ApplyMode::Reload => info!(keys = ?change.changed, "daemon.json applied"),
            ApplyMode::Restart => info!(
                keys = ?change.changed,
                "the daemon.json change needs an engine restart; it applies at the next start",
            ),
        },
        Ok(other) => warn!(reply = ?other, "unexpected reply to apply_daemon"),
        Err(e) => warn!(error = %e, "cannot apply the daemon.json change"),
    }
}

/// Sends the current `[docker.daemon]` settings each time the engine is running, so a change
/// saved while it was starting is not lost (GH-31).
pub fn sync_daemon_settings<H: EngineHost>(
    engine: Arc<H>,
    config: watch::Receiver<Config>,
) -> JoinHandle<()> {
    let mut states = engine.subscribe();
    tokio::spawn(async move {
        loop {
            if *states.borrow_and_update() == EngineState::Running
                && let Some(control) = engine.control()
            {
                let settings = config.borrow().docker.daemon.clone();
                push_daemon(control.as_ref(), settings).await;
            }
            if states.changed().await.is_err() {
                return;
            }
        }
    })
}

pub fn publish_engine_states(
    mut states: watch::Receiver<EngineState>,
    events: EventBus,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while states.changed().await.is_ok() {
            let state = states.borrow_and_update().clone();
            events.publish(Event::EngineState(state));
        }
    })
}

#[cfg(test)]
mod tests {
    use std::{sync::Mutex, time::Duration};

    use wisp_core::{ErrorCode, HasErrorCode};
    use wisp_ipc::{DowngradeUpdate, GuiPage, InstallUpdate, ShowGui, Topic, VersionInfo};
    use wisp_platform::{
        engine::{AgentControl, RequestFuture, Transport},
        wsl::WslError,
    };

    use super::*;
    use crate::gui::{GuiError, Shown};

    #[derive(Default)]
    struct StubGui {
        requests: Mutex<Vec<ShowGui>>,
    }

    impl OpenGui for StubGui {
        fn show(&self, request: ShowGui) -> Result<Shown, GuiError> {
            self.requests.lock().unwrap().push(request);
            match request.page {
                Some(GuiPage::Settings) => Err(GuiError::Missing),
                _ => Ok(Shown::Launched),
            }
        }
    }

    struct StubEngine {
        state: watch::Sender<EngineState>,
        wsl_missing: bool,
        calls: Mutex<Vec<&'static str>>,
        control: Arc<StubControl>,
    }

    #[derive(Default)]
    struct StubControl {
        requests: Mutex<Vec<Request>>,
        version: Mutex<Option<wisp_agent_proto::ProtocolVersion>>,
    }

    impl AgentControl for StubControl {
        fn protocol_version(&self) -> Option<wisp_agent_proto::ProtocolVersion> {
            *self.version.lock().unwrap()
        }

        fn request(&self, request: Request) -> RequestFuture<'_> {
            Box::pin(async move {
                if matches!(request, Request::Health) {
                    return Ok(AgentReply::Health(wisp_agent_proto::Health {
                        containerd: Default::default(),
                        dockerd: Default::default(),
                        versions: Versions {
                            agent: "0.1.0".to_owned(),
                            dockerd: Some("29.1.3".to_owned()),
                            containerd: Some("v2.2.1".to_owned()),
                        },
                    }));
                }
                if matches!(request, Request::Stats) {
                    return Ok(AgentReply::Stats(wisp_agent_proto::Stats {
                        memory: Default::default(),
                        cpu: Default::default(),
                        disk: None,
                    }));
                }
                if matches!(request, Request::FastTask(_)) {
                    self.requests.lock().unwrap().push(request);
                    return Ok(AgentReply::FastTask(Default::default()));
                }
                self.requests.lock().unwrap().push(request);
                Ok(AgentReply::Daemon(daemon::DaemonChange {
                    mode: ApplyMode::Reload,
                    changed: vec!["debug".to_owned()],
                }))
            })
        }
    }

    impl StubEngine {
        fn new(wsl_missing: bool) -> Arc<Self> {
            Arc::new(Self {
                state: watch::Sender::new(EngineState::Stopped),
                wsl_missing,
                calls: Mutex::default(),
                control: Arc::default(),
            })
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl EngineHost for StubEngine {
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
            self.calls.lock().unwrap().push("start");
            if self.wsl_missing {
                let error = HostError::from(WslError::NotInstalled);
                self.state.send_replace(error.to_state());
                return Err(error);
            }
            self.state.send_replace(EngineState::Running);
            Ok(())
        }

        async fn erase(&self, reinstall: bool) -> Result<(), HostError> {
            self.calls
                .lock()
                .unwrap()
                .push(if reinstall { "reset" } else { "purge" });
            Ok(())
        }

        async fn stop(&self) -> Result<(), HostError> {
            self.calls.lock().unwrap().push("stop");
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

    fn daemon(
        dir: &tempfile::TempDir,
        engine: Arc<StubEngine>,
    ) -> (Daemon<StubEngine>, Arc<Notify>) {
        let (daemon, shutdown, _) = daemon_with_gui(dir, engine);
        (daemon, shutdown)
    }

    fn daemon_with_gui(
        dir: &tempfile::TempDir,
        engine: Arc<StubEngine>,
    ) -> (Daemon<StubEngine>, Arc<Notify>, Arc<StubGui>) {
        let shutdown = Arc::new(Notify::new());
        let gui = Arc::new(StubGui::default());
        let daemon = Daemon::new(
            engine,
            Arc::new(watch::Sender::new(Config::default())),
            dir.path().join("config.toml"),
            shutdown.clone(),
            Arc::default(),
            gui.clone(),
        );
        (daemon, shutdown, gui)
    }

    #[tokio::test]
    async fn fast_tasks_reject_unsafe_arguments_and_unsupported_peers_without_dispatch() {
        use wisp_agent_proto::task::TaskRequest;

        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        let (daemon, _) = daemon(&dir, engine.clone());
        let prune = Method::FastTask(TaskRequest::Prune {});
        let disabled = daemon.handle(prune.clone()).await.unwrap_err();
        assert_eq!(disabled.code, ErrorCode::NotImplemented);
        let daemon = daemon.with_fast_tasks(true);
        let stopped = daemon.handle(prune.clone()).await.unwrap_err();
        assert_eq!(stopped.code, ErrorCode::EngineNotRunning);
        assert!(engine.calls().is_empty());
        engine.state.send_replace(EngineState::Running);
        let unsafe_request = Method::FastTask(TaskRequest::Run {
            image: "../../outside".into(),
            argv: vec!["/bin/true".into()],
        });
        let rejected = daemon.handle(unsafe_request).await.unwrap_err();
        assert_eq!(rejected.code, ErrorCode::InvalidArgument);
        let legacy = daemon.handle(prune).await.unwrap_err();
        assert_eq!(legacy.code, ErrorCode::NotImplemented);
        assert!(engine.control.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_peer_tasks_require_an_agent_with_peer_support() {
        use wisp_agent_proto::task::{PEER_VERSION, TaskRequest, VERSION};

        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        let (daemon, _) = daemon(&dir, engine.clone());
        let daemon = daemon.with_fast_tasks(true);
        engine.state.send_replace(EngineState::Running);
        let peer = |port| TaskRequest::RunPeer {
            image: format!("sha256:{}", "a".repeat(64)),
            argv: vec![String::from("id")],
            port,
            prepared: true,
            bridge: false,
            fresh: true,
        };
        *engine.control.version.lock().unwrap() = Some(VERSION);
        let unsupported = daemon.fast_task(peer(80)).await.unwrap_err();
        assert_eq!(unsupported.code, ErrorCode::NotImplemented);
        assert!(engine.control.requests.lock().unwrap().is_empty());
        daemon.fast_task(TaskRequest::Prune {}).await.unwrap();
        *engine.control.version.lock().unwrap() = Some(PEER_VERSION);
        let invalid = daemon.fast_task(peer(0)).await.unwrap_err();
        assert_eq!(invalid.code, ErrorCode::InvalidArgument);
        daemon.fast_task(peer(80)).await.unwrap();
        assert_eq!(
            *engine.control.requests.lock().unwrap(),
            [
                Request::FastTask(TaskRequest::Prune {}),
                Request::FastTask(peer(80)),
            ],
        );
    }

    #[tokio::test]
    async fn reports_the_engine_state() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        let (daemon, _) = daemon(&dir, engine.clone());
        assert_eq!(
            daemon.handle(Method::GetState).await.unwrap(),
            Reply::State(EngineState::Stopped),
        );
        engine.state.send_replace(EngineState::NotInstalled);
        assert_eq!(
            daemon.handle(Method::GetState).await.unwrap(),
            Reply::State(EngineState::NotInstalled),
        );
    }

    #[tokio::test]
    async fn reports_the_engine_versions_from_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        let (daemon, _) = daemon(&dir, engine.clone());
        assert_eq!(
            daemon.handle(Method::GetEngineVersions).await.unwrap(),
            Reply::EngineVersions(None),
        );
        engine.start().await.unwrap();
        let Reply::EngineVersions(Some(versions)) =
            daemon.handle(Method::GetEngineVersions).await.unwrap()
        else {
            panic!("a running engine reports its versions");
        };
        assert_eq!(versions.dockerd.as_deref(), Some("29.1.3"));
        assert_eq!(versions.containerd.as_deref(), Some("v2.2.1"));
        assert!(engine.control.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn set_config_persists_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(false));
        let mut config = Config::default();
        config.general.notifications = false;
        daemon
            .handle(Method::SetConfig(Box::new(config.clone())))
            .await
            .unwrap();
        assert_eq!(
            daemon.handle(Method::GetConfig).await.unwrap(),
            Reply::Config(Box::new(config.clone())),
        );
        let saved = Config::load(&dir.path().join("config.toml")).unwrap();
        assert_eq!(saved.config, config);
    }

    #[tokio::test]
    async fn only_an_explicit_action_can_change_reporting() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(false));
        let mut reporting = daemon.reporting();
        assert!(*reporting.borrow_and_update());
        let mut off = Config::default();
        off.general.telemetry = false;
        daemon
            .handle(Method::SetConfigWithTelemetry(Box::new(off)))
            .await
            .unwrap();
        assert!(!*reporting.borrow_and_update());
        daemon
            .handle(Method::SetConfig(Box::default()))
            .await
            .unwrap();
        assert!(!reporting.has_changed().unwrap());
        assert!(
            !Config::load(&dir.path().join("config.toml"))
                .unwrap()
                .config
                .general
                .telemetry,
        );
        daemon
            .handle(Method::SetConfigWithTelemetry(Box::default()))
            .await
            .unwrap();
        assert!(*reporting.borrow_and_update());
    }

    #[tokio::test]
    async fn reloadable_daemon_changes_reach_a_running_engine() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        let (daemon, _) = daemon(&dir, engine.clone());
        let mut config = Config::default();
        config.docker.daemon.debug = Some(true);
        daemon
            .handle(Method::SetConfig(Box::new(config.clone())))
            .await
            .unwrap();
        assert!(
            engine.control.requests.lock().unwrap().is_empty(),
            "a stopped engine reads the change at its next start",
        );

        engine.start().await.unwrap();
        config.docker.daemon.debug = Some(false);
        daemon
            .handle(Method::SetConfig(Box::new(config.clone())))
            .await
            .unwrap();
        config.docker.daemon.dns = Some(vec!["1.1.1.1".parse().unwrap()]);
        daemon
            .handle(Method::SetConfig(Box::new(config.clone())))
            .await
            .unwrap();
        config.general.notifications = false;
        daemon
            .handle(Method::SetConfig(Box::new(config)))
            .await
            .unwrap();
        let sent = engine.control.requests.lock().unwrap().clone();
        assert_eq!(
            sent.len(),
            2,
            "every daemon.json change reaches the agent, which decides: {sent:?}",
        );
        assert!(matches!(
            &sent[0],
            Request::ApplyDaemon(settings) if settings.debug == Some(false),
        ));
        assert!(matches!(
            &sent[1],
            Request::ApplyDaemon(settings) if settings.dns.is_some(),
        ));
    }

    #[tokio::test]
    async fn a_change_saved_while_starting_reaches_the_engine_once_running() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        engine.state.send_replace(EngineState::Starting);
        let (daemon, _) = daemon(&dir, engine.clone());
        let sync = sync_daemon_settings(engine.clone(), daemon.config.subscribe());
        let mut config = Config::default();
        config.docker.daemon.debug = Some(true);
        daemon
            .handle(Method::SetConfig(Box::new(config)))
            .await
            .unwrap();
        assert!(engine.control.requests.lock().unwrap().is_empty());
        engine.state.send_replace(EngineState::Running);
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.control.requests.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            &engine.control.requests.lock().unwrap()[0],
            Request::ApplyDaemon(settings) if settings.debug == Some(true),
        ));
        sync.abort();
    }

    #[tokio::test]
    async fn invalid_config_is_rejected_and_not_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(false));
        let mut config = Config::default();
        config.resources.cpus = Some(-1.0);
        let err = daemon
            .handle(Method::SetConfig(Box::new(config)))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ConfigInvalid);
        assert!(!dir.path().join("config.toml").exists());
    }

    #[tokio::test]
    async fn resources_that_do_not_fit_the_vm_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let resources = Arc::new(ResourceState::default());
        resources.set_vm_memory(Some(8 << 30));
        let daemon = Daemon::new(
            StubEngine::new(false),
            Arc::new(watch::Sender::new(Config::default())),
            dir.path().join("config.toml"),
            Arc::new(Notify::new()),
            resources,
            Arc::new(StubGui::default()),
        );
        let mut config = Config::default();
        config.resources.memory_high = Some(wisp_core::ByteSize::gib(6));
        config.resources.swap_max = Some(wisp_core::ByteSize::gib(1).into());
        let err = daemon
            .handle(Method::SetConfig(Box::new(config)))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ConfigInvalid);
        assert!(err.message.contains("memory_high"), "{}", err.message);
        assert!(!dir.path().join("config.toml").exists());
    }

    #[tokio::test]
    async fn metrics_come_from_the_history() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(false));
        assert_eq!(
            daemon.handle(Method::GetMetrics).await.unwrap(),
            Reply::Metrics(Vec::new()),
        );
        let history = Arc::new(History::default());
        let sample = wisp_core::metrics::MetricsSample {
            at: 7,
            ..Default::default()
        };
        history.push(sample.clone());
        let daemon = daemon.with_metrics(history);
        assert_eq!(
            daemon.handle(Method::GetMetrics).await.unwrap(),
            Reply::Metrics(vec![sample]),
        );
    }

    #[tokio::test]
    async fn stats_need_a_running_engine() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(false));
        let err = daemon.handle(Method::GetStats).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::EngineNotRunning);
    }

    #[tokio::test]
    async fn stats_name_the_client_that_started_the_engine() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        engine.state.send_replace(EngineState::Running);
        let record = Arc::new(StartRecord::default());
        let (daemon, _) = daemon(&dir, engine.clone());
        let daemon = daemon.with_lazy_starts(record.clone());
        let Reply::Stats(stats) = daemon.handle(Method::GetStats).await.unwrap() else {
            panic!("not stats");
        };
        assert_eq!(stats.lazy_start, None);
        let start = wisp_core::state::LazyStart {
            at: 1,
            client: wisp_core::state::ApiClient {
                pid: Some(7),
                exe: Some("docker.exe".to_owned()),
                parent: Some("pwsh.exe".to_owned()),
            },
            request: "GET /containers/json".to_owned(),
        };
        let kept = tokio::spawn({
            let record = record.clone();
            let start = start.clone();
            let states = engine.subscribe();
            async move { record.keep_while_running(start, states).await }
        });
        record.subscribe().wait_for(Option::is_some).await.unwrap();
        let Reply::Stats(stats) = daemon.handle(Method::GetStats).await.unwrap() else {
            panic!("not stats");
        };
        assert_eq!(stats.lazy_start, Some(start));
        engine.state.send_replace(EngineState::Stopped);
        kept.await.unwrap();
        assert_eq!(record.last(), None);
    }

    #[tokio::test]
    async fn data_loss_needs_the_exact_phrase_for_the_selected_operation() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        let (daemon, _) = daemon(&dir, engine.clone());
        for method in [
            Method::ResetEngine(String::new()),
            Method::ResetEngine("PURGE WISP".to_owned()),
            Method::PurgeEngine("RESET WISP".to_owned()),
            Method::PurgeEngine("purge wisp".to_owned()),
        ] {
            assert_eq!(
                daemon.handle(method).await.unwrap_err().code,
                ErrorCode::InvalidArgument,
            );
        }
        assert!(engine.calls().is_empty());
        daemon
            .handle(Method::ResetEngine("RESET WISP".to_owned()))
            .await
            .unwrap();
        daemon
            .handle(Method::PurgeEngine("PURGE WISP".to_owned()))
            .await
            .unwrap();
        assert_eq!(engine.calls(), ["reset", "purge"]);
    }

    #[tokio::test]
    async fn engine_control_reaches_the_engine_host() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        let (daemon, _) = daemon(&dir, engine.clone());
        for method in [
            Method::StartEngine,
            Method::RestartEngine,
            Method::StopEngine,
        ] {
            assert_eq!(daemon.handle(method).await.unwrap(), Reply::Ok);
        }
        assert_eq!(engine.calls(), ["start", "stop", "start", "stop"]);
        assert_eq!(engine.state(), EngineState::Stopped);
    }

    #[tokio::test]
    async fn engine_errors_keep_their_code() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(true));
        let err = daemon.handle(Method::StartEngine).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::WslMissing);
        assert_eq!(err.code, WslError::NotInstalled.code());
        assert!(err.message.contains("wsl --install"));
    }

    #[tokio::test]
    async fn state_changes_are_published() {
        let engine = StubEngine::new(false);
        let events = EventBus::new();
        let mut received = events.subscribe(Topic::EngineState);
        let task = publish_engine_states(engine.subscribe(), events.clone());
        engine.start().await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event, Event::EngineState(EngineState::Running));
        task.abort();
    }

    #[tokio::test]
    async fn show_gui_reaches_the_gui_control() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _, gui) = daemon_with_gui(&dir, StubEngine::new(false));
        let troubleshoot = ShowGui::page(GuiPage::Troubleshoot);
        assert_eq!(
            daemon.handle(Method::ShowGui(troubleshoot)).await.unwrap(),
            Reply::Ok,
        );
        let err = daemon
            .handle(Method::ShowGui(ShowGui::page(GuiPage::Settings)))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
        assert_eq!(gui.requests.lock().unwrap()[0], troubleshoot);
    }

    #[tokio::test]
    async fn update_methods_need_the_update_service() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(false));
        for method in [
            Method::GetUpdate,
            Method::CheckUpdate,
            Method::InstallUpdate(InstallUpdate {
                version: "9.0.0".to_owned(),
                stop_containers: true,
            }),
            Method::DowngradeUpdate(DowngradeUpdate {
                version: "0.0.1".to_owned(),
            }),
        ] {
            let name = method.name();
            let err = daemon.handle(method).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotImplemented);
            assert!(err.message.contains(name), "{}", err.message);
        }
    }

    #[tokio::test]
    async fn disk_methods_need_the_wsl_engine_and_leave_it_alone() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StubEngine::new(false);
        let (daemon, _) = daemon(&dir, engine.clone());
        for method in [
            Method::DiskUsage,
            Method::DiskTrim,
            Method::DiskCompact(None),
        ] {
            let name = method.name();
            let err = daemon.handle(method).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotImplemented);
            assert!(err.message.contains(name), "{}", err.message);
        }
        assert_eq!(engine.state(), EngineState::Stopped);
    }

    #[tokio::test]
    async fn the_version_is_this_wispd_s_own() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(false));
        assert_eq!(
            daemon.handle(Method::GetVersion).await.unwrap(),
            Reply::Version(VersionInfo::current()),
        );
    }

    #[tokio::test]
    async fn shutdown_notifies_main() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, shutdown) = daemon(&dir, StubEngine::new(false));
        daemon.handle(Method::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), shutdown.notified())
            .await
            .unwrap();
    }
}
