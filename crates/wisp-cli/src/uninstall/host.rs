use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, bail};
use wisp_core::{Config, Paths};
use wisp_engine::context::{self, ContextCleanup, PLUGIN_RECORD_FILE};
use wisp_ipc::Endpoint;
use wisp_platform::{
    autostart::{Autostart, AutostartError, RunKey, RunValueName, Target},
    probe::{self, PipeState},
    user_path::{self, PathKey, PathRemoval},
    wsl::{self, DistroName},
};

use super::{
    data::{self, DataRemoval},
    steps::{AutostartRemoval, DaemonStop, DistroRemoval, EngineStop, Host, PluginRemoval},
};
use crate::{autostart::DAEMON_EXE, context::PLUGIN_DIR, session::Session};

const DAEMON_EXIT_WAIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(200);

/// The real machine. The registry keys are parameters so that tests use memory keys.
pub(crate) struct SystemHost<R, P> {
    pub session: Session,
    pub run_key: R,
    pub run_value: RunValueName,
    pub path_key: P,
    pub docker_config: PathBuf,
    pub install_dir: PathBuf,
}

impl<R, P> SystemHost<R, P> {
    pub fn paths(&self) -> &Paths {
        &self.session.paths
    }

    pub fn distro(&self) -> &DistroName {
        &self.session.distro
    }

    pub fn plugin_dir(&self) -> PathBuf {
        self.paths().resources_dir.join(PLUGIN_DIR)
    }

    fn daemon_exe(&self) -> PathBuf {
        self.paths().resources_dir.join(DAEMON_EXE)
    }

    /// Read from the registry, so a machine without WSL needs no `wsl.exe`.
    fn registration(&self) -> anyhow::Result<Registration> {
        let install_dir = std::path::absolute(&self.install_dir)?;
        Ok(match wsl::base_path(self.distro())? {
            None => Registration::Absent,
            Some(found) if wsl::same_dir(&found, &install_dir) => Registration::Managed,
            Some(found) => Registration::Foreign(found),
        })
    }
}

enum Registration {
    Absent,
    Managed,
    /// Registered under Wisp's name, with its disk outside Wisp's install directory.
    Foreign(PathBuf),
}

fn daemon_pid(endpoint: &Endpoint) -> Option<u32> {
    let name = endpoint.address().file_name()?.to_str()?;
    match probe::pipe_state(name) {
        Ok(PipeState::Served { pid }) => Some(pid),
        _ => None,
    }
}

fn process_exists(pid: u32) -> Option<bool> {
    probe::processes()
        .ok()
        .map(|list| list.iter().any(|process| process.pid == pid))
}

/// Removes Wisp's login entry unless it starts another Wisp install that still exists.
pub(crate) fn remove_login_entry<K: RunKey>(
    entry: &Autostart<K>,
) -> Result<AutostartRemoval, AutostartError> {
    let Some(registered) = entry.status()?.registered else {
        return Ok(AutostartRemoval::NotRegistered);
    };
    if registered.target == Target::Other {
        return Ok(AutostartRemoval::OtherInstall {
            exe: registered.exe,
        });
    }
    entry.disable()?;
    Ok(AutostartRemoval::Removed)
}

/// Clears `general.start_at_login` in an existing `config.toml`, so kept settings match the
/// removed login entry; `false` when nothing changed.
pub(crate) fn clear_start_at_login(path: &Path) -> anyhow::Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let mut config = Config::load(path)?.config;
    if !config.general.start_at_login {
        return Ok(false);
    }
    config.general.start_at_login = false;
    config.save(path)?;
    Ok(true)
}

impl<R: RunKey + Clone, P: PathKey> Host for SystemHost<R, P> {
    async fn stop_daemon(&self) -> anyhow::Result<DaemonStop> {
        let Some(client) = self.session.connect().await? else {
            return Ok(DaemonStop::NotRunning);
        };
        let pid = daemon_pid(&self.session.endpoint);
        client.shutdown().await?;
        drop(client);
        let started = Instant::now();
        loop {
            let gone = match pid.and_then(process_exists) {
                Some(running) => !running,
                None => self.session.connect().await?.is_none(),
            };
            if gone {
                return Ok(DaemonStop::Stopped);
            }
            if started.elapsed() > DAEMON_EXIT_WAIT {
                bail!(
                    "wispd did not exit within {} s; quit it from the tray and run the uninstall again",
                    DAEMON_EXIT_WAIT.as_secs(),
                );
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn stop_engine(&self) -> anyhow::Result<EngineStop> {
        match self.registration()? {
            Registration::Absent => Ok(EngineStop::NotRegistered),
            Registration::Foreign(found) => Ok(EngineStop::Foreign { found }),
            Registration::Managed => {
                wsl::cli::terminate(self.distro()).await?;
                Ok(EngineStop::Stopped)
            }
        }
    }

    fn remove_autostart(&self) -> anyhow::Result<AutostartRemoval> {
        let entry = Autostart::new(
            self.run_key.clone(),
            self.run_value.clone(),
            self.daemon_exe(),
        );
        let removal = remove_login_entry(&entry)?;
        clear_start_at_login(&self.paths().config_file())
            .context("cannot clear general.start_at_login")?;
        Ok(removal)
    }

    fn remove_path_entry(&self) -> anyhow::Result<PathRemoval> {
        Ok(user_path::remove_dirs(
            &self.path_key,
            &[self.paths().bin_dir()],
            |name| std::env::var(name).ok(),
        )?)
    }

    fn remove_context(&self) -> anyhow::Result<ContextCleanup> {
        Ok(context::remove_wisp_context(&self.docker_config)?)
    }

    fn remove_plugins(&self) -> anyhow::Result<PluginRemoval> {
        let plugin_dir = self.plugin_dir();
        let extra_dir = context::remove_plugin_dir(&self.docker_config, &plugin_dir)?;
        let copies = context::remove_installed_plugins(
            &self.docker_config,
            &plugin_dir,
            &self.paths().state_dir().join(PLUGIN_RECORD_FILE),
        )?;
        Ok(PluginRemoval { extra_dir, copies })
    }

    async fn remove_distro(&self) -> anyhow::Result<DistroRemoval> {
        match self.registration()? {
            Registration::Absent => Ok(DistroRemoval::NotRegistered),
            Registration::Foreign(found) => Ok(DistroRemoval::Foreign { found }),
            Registration::Managed => {
                wsl::cli::unregister_managed(self.distro(), &self.install_dir).await?;
                std::fs::remove_dir(&self.install_dir).ok();
                Ok(DistroRemoval::Unregistered)
            }
        }
    }

    fn remove_data(&self) -> anyhow::Result<DataRemoval> {
        Ok(data::remove(self.paths())?)
    }
}
