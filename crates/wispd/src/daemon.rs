use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::Notify;
use tracing::info;
use wisp_core::{Config, EngineState, ErrorCode};
use wisp_ipc::{ErrorPayload, Handler, Method, Reply, VersionInfo};

pub struct Daemon {
    state: Mutex<EngineState>,
    config: Mutex<Config>,
    config_path: PathBuf,
    shutdown: Arc<Notify>,
}

impl Daemon {
    pub fn new(config: Config, config_path: PathBuf, shutdown: Arc<Notify>) -> Self {
        Self {
            state: Mutex::new(EngineState::Stopped),
            config: Mutex::new(config),
            config_path,
            shutdown,
        }
    }

    fn set_config(&self, config: Config) -> Result<(), ErrorPayload> {
        config
            .validate()
            .and_then(|()| config.save(&self.config_path))
            .map_err(|e| ErrorPayload::from_error(&e))?;
        *lock(&self.config) = config;
        info!(path = %self.config_path.display(), "config saved");
        Ok(())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Handler for Daemon {
    async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
        match method {
            Method::GetState => Ok(Reply::State(lock(&self.state).clone())),
            Method::GetConfig => Ok(Reply::Config(Box::new(lock(&self.config).clone()))),
            Method::SetConfig(config) => self.set_config(*config).map(|()| Reply::Ok),
            Method::GetVersion => Ok(Reply::Version(VersionInfo::current())),
            Method::Shutdown => {
                info!("shutdown requested over IPC");
                self.shutdown.notify_one();
                Ok(Reply::Ok)
            }
            Method::StartEngine | Method::StopEngine | Method::RestartEngine | Method::ShowGui => {
                Err(ErrorPayload::new(
                    ErrorCode::NotImplemented,
                    format!("`{}` is not implemented yet", method.name()),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon(dir: &tempfile::TempDir) -> (Daemon, Arc<Notify>) {
        let shutdown = Arc::new(Notify::new());
        let daemon = Daemon::new(
            Config::default(),
            dir.path().join("config.toml"),
            shutdown.clone(),
        );
        (daemon, shutdown)
    }

    #[tokio::test]
    async fn reports_stopped_engine() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir);
        assert_eq!(
            daemon.handle(Method::GetState).await.unwrap(),
            Reply::State(EngineState::Stopped),
        );
    }

    #[tokio::test]
    async fn set_config_persists_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir);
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
        let (daemon, _) = daemon(&dir);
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
    async fn engine_control_is_not_implemented_yet() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, _) = daemon(&dir);
        for method in [
            Method::StartEngine,
            Method::StopEngine,
            Method::RestartEngine,
        ] {
            let err = daemon.handle(method).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::NotImplemented);
        }
    }

    #[tokio::test]
    async fn shutdown_notifies_main() {
        let dir = tempfile::tempdir().unwrap();
        let (daemon, shutdown) = daemon(&dir);
        daemon.handle(Method::Shutdown).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), shutdown.notified())
            .await
            .unwrap();
    }
}
