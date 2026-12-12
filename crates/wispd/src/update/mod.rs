//! Auto-update (GH-60): a daily check of the signed release manifest, a verified download, and
//! after the user agreed, msiexec through a helper copy of wispd. An update whose engine fails
//! its first health check offers the way back.

mod helper;
mod service;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

pub use helper::{ExeHelper, HelperLauncher, apply};
pub use service::{Parts, Timing, UpdateApi, UpdateService};

#[cfg(windows)]
pub const DAEMON_EXE: &str = "wispd.exe";
#[cfg(not(windows))]
pub const DAEMON_EXE: &str = "wispd";

/// `%LOCALAPPDATA%\Wisp\updates`: downloads, the plan for the helper and the records that
/// survive the restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateDirs {
    pub root: PathBuf,
}

impl UpdateDirs {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("updates"),
        }
    }

    pub fn downloads(&self) -> PathBuf {
        self.root.join("downloads")
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn pending(&self) -> PathBuf {
        self.root.join("pending.json")
    }

    pub fn result(&self) -> PathBuf {
        self.root.join("result.json")
    }

    pub fn checked(&self) -> PathBuf {
        self.root.join("checked.json")
    }

    pub fn plan(&self) -> PathBuf {
        self.root.join("plan.json")
    }

    #[cfg(windows)]
    pub fn helper(&self) -> PathBuf {
        self.root.join("wisp-updater.exe")
    }

    #[cfg(not(windows))]
    pub fn helper(&self) -> PathBuf {
        self.root.join("wisp-updater")
    }
}
