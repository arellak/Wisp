use std::path::PathBuf;

use wisp_engine::context::{ContextCleanup, PluginCleanup};
use wisp_platform::user_path::PathRemoval;

use super::data::DataRemoval;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub keep_data: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStop {
    NotRunning,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineStop {
    NotRegistered,
    Stopped,
    /// A distro of Wisp's name whose disk is not in Wisp's folder; it is left alone.
    Foreign {
        found: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartRemoval {
    NotRegistered,
    Removed,
    /// The value starts another Wisp install that still exists.
    OtherInstall {
        exe: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRemoval {
    pub extra_dir: bool,
    pub copies: PluginCleanup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistroRemoval {
    NotRegistered,
    Unregistered,
    Foreign { found: PathBuf },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    KeepData,
    DaemonRunning,
    ForeignDistro,
    DistroFailed,
}

#[derive(Debug)]
pub enum Outcome<T> {
    Done(T),
    Skipped(Skip),
    Failed(anyhow::Error),
}

impl<T> Outcome<T> {
    fn of(result: anyhow::Result<T>) -> Self {
        match result {
            Ok(value) => Self::Done(value),
            Err(error) => Self::Failed(error),
        }
    }

    pub fn failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

#[derive(Debug)]
pub struct Report {
    pub daemon: Outcome<DaemonStop>,
    pub engine: Outcome<EngineStop>,
    pub autostart: Outcome<AutostartRemoval>,
    pub path: Outcome<PathRemoval>,
    pub context: Outcome<ContextCleanup>,
    pub plugins: Outcome<PluginRemoval>,
    pub distro: Outcome<DistroRemoval>,
    pub data: Outcome<DataRemoval>,
}

impl Report {
    pub fn succeeded(&self) -> bool {
        ![
            self.daemon.failed(),
            self.engine.failed(),
            self.autostart.failed(),
            self.path.failed(),
            self.context.failed(),
            self.plugins.failed(),
            self.distro.failed(),
            self.data.failed(),
        ]
        .contains(&true)
    }
}

/// The machine Wisp is removed from; tests use a fake.
pub(crate) trait Host {
    async fn stop_daemon(&self) -> anyhow::Result<DaemonStop>;
    async fn stop_engine(&self) -> anyhow::Result<EngineStop>;
    fn remove_autostart(&self) -> anyhow::Result<AutostartRemoval>;
    fn remove_path_entry(&self) -> anyhow::Result<PathRemoval>;
    fn remove_context(&self) -> anyhow::Result<ContextCleanup>;
    fn remove_plugins(&self) -> anyhow::Result<PluginRemoval>;
    async fn remove_distro(&self) -> anyhow::Result<DistroRemoval>;
    fn remove_data(&self) -> anyhow::Result<DataRemoval>;
}

/// Runs every step and goes on after a failure, so one problem does not leave the rest behind.
/// The distro and the data go only after wispd exited, and the data only after the distro is
/// gone, so the engine disk is never deleted under a registered distro.
pub(crate) async fn uninstall(host: &impl Host, options: Options) -> Report {
    let daemon = Outcome::of(host.stop_daemon().await);
    let daemon_stopped = matches!(daemon, Outcome::Done(_));
    let engine = if daemon_stopped {
        Outcome::of(host.stop_engine().await)
    } else {
        Outcome::Skipped(Skip::DaemonRunning)
    };
    let autostart = Outcome::of(host.remove_autostart());
    let path = Outcome::of(host.remove_path_entry());
    let context = Outcome::of(host.remove_context());
    let plugins = Outcome::of(host.remove_plugins());
    let (distro, data) = if options.keep_data {
        (
            Outcome::Skipped(Skip::KeepData),
            Outcome::Skipped(Skip::KeepData),
        )
    } else if !daemon_stopped {
        (
            Outcome::Skipped(Skip::DaemonRunning),
            Outcome::Skipped(Skip::DaemonRunning),
        )
    } else {
        let distro = Outcome::of(host.remove_distro().await);
        let data = match &distro {
            Outcome::Done(DistroRemoval::Foreign { .. }) => Outcome::Skipped(Skip::ForeignDistro),
            Outcome::Done(_) => Outcome::of(host.remove_data()),
            Outcome::Failed(_) | Outcome::Skipped(_) => Outcome::Skipped(Skip::DistroFailed),
        };
        (distro, data)
    };
    Report {
        daemon,
        engine,
        autostart,
        path,
        context,
        plugins,
        distro,
        data,
    }
}
