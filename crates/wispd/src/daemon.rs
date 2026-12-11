use std::{path::PathBuf, sync::Arc};

use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};
use tracing::info;
use wisp_core::{Config, EngineState, ErrorCode};
use wisp_ipc::{ErrorPayload, Event, EventBus, Handler, Method, Reply, VersionInfo};
use wisp_platform::{EngineHost, HostError};

pub struct Daemon<H> {
    engine: Arc<H>,
    config: Arc<watch::Sender<Config>>,
    config_path: PathBuf,
    shutdown: Arc<Notify>,
}

impl<H: EngineHost> Daemon<H> {
    pub fn new(
        engine: Arc<H>,
        config: Arc<watch::Sender<Config>>,
        config_path: PathBuf,
        shutdown: Arc<Notify>,
    ) -> Self {
        Self {
            engine,
            config,
            config_path,
            shutdown,
        }
    }

    fn set_config(&self, config: Config) -> Result<(), ErrorPayload> {
        config
            .validate()
            .and_then(|()| config.save(&self.config_path))
            .map_err(|e| ErrorPayload::from_error(&e))?;
        self.config.send_replace(config);
        info!(path = %self.config_path.display(), "config saved");
        Ok(())
    }

    async fn restart_engine(&self) -> Result<(), HostError> {
        self.engine.stop().await?;
        self.engine.start().await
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
            Method::StartEngine => engine_reply(self.engine.start().await),
            Method::StopEngine => engine_reply(self.engine.stop().await),
            Method::RestartEngine => engine_reply(self.restart_engine().await),
            Method::GetConfig => Ok(Reply::Config(Box::new(self.config.borrow().clone()))),
            Method::SetConfig(config) => self.set_config(*config).map(|()| Reply::Ok),
            Method::GetVersion => Ok(Reply::Version(VersionInfo::current())),
            Method::Shutdown => {
                info!("shutdown requested over IPC");
                self.shutdown.notify_one();
                Ok(Reply::Ok)
            }
            Method::ShowGui => Err(ErrorPayload::new(
                ErrorCode::NotImplemented,
                format!("`{}` is not implemented yet", method.name()),
            )),
        }
    }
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

    use wisp_core::HasErrorCode;
    use wisp_ipc::Topic;
    use wisp_platform::{engine::Transport, wsl::WslError};

    use super::*;

    struct StubEngine {
        state: watch::Sender<EngineState>,
        wsl_missing: bool,
        calls: Mutex<Vec<&'static str>>,
    }

    impl StubEngine {
        fn new(wsl_missing: bool) -> Arc<Self> {
            Arc::new(Self {
                state: watch::Sender::new(EngineState::Stopped),
                wsl_missing,
                calls: Mutex::default(),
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

        async fn stop(&self) -> Result<(), HostError> {
            self.calls.lock().unwrap().push("stop");
            self.state.send_replace(EngineState::Stopped);
            Ok(())
        }

        fn transport(&self) -> Option<Arc<dyn Transport>> {
            None
        }
    }

    fn daemon(
        dir: &tempfile::TempDir,
        engine: Arc<StubEngine>,
    ) -> (Daemon<StubEngine>, Arc<Notify>) {
        let shutdown = Arc::new(Notify::new());
        let daemon = Daemon::new(
            engine,
            Arc::new(watch::Sender::new(Config::default())),
            dir.path().join("config.toml"),
            shutdown.clone(),
        );
        (daemon, shutdown)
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
    async fn show_gui_is_not_implemented_yet() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir, StubEngine::new(false));
        let err = daemon.handle(Method::ShowGui).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::NotImplemented);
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
