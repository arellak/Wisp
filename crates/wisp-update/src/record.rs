//! What survives wispd's restart around an install: the update that is under way, and what
//! msiexec made of it.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{UpdateError, install::InstallOutcome, manifest::Installer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateKind {
    Upgrade,
    Downgrade,
}

/// Written before msiexec runs; removed once the engine of the new version passed its health
/// check (or when nothing changed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdate {
    pub kind: UpdateKind,
    pub from: Version,
    pub to: Version,
    /// The package of `to`, kept until the update is confirmed: a downgrade uninstalls the
    /// product with it.
    pub msi: PathBuf,
    pub installer: Installer,
    pub engine_was_running: bool,
    pub started_at: u64,
    /// msiexec installed `to`, but it takes effect only once Windows restarts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reboot_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallResult {
    pub version: String,
    pub outcome: InstallOutcome,
    pub log_dir: PathBuf,
    pub finished_at: u64,
}

impl PendingUpdate {
    pub fn load(path: &Path) -> Result<Option<Self>, UpdateError> {
        load(path)
    }

    pub fn save(&self, path: &Path) -> Result<(), UpdateError> {
        save(self, path)
    }
}

impl InstallResult {
    pub fn load(path: &Path) -> Result<Option<Self>, UpdateError> {
        load(path)
    }

    pub fn save(&self, path: &Path) -> Result<(), UpdateError> {
        save(self, path)
    }
}

fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, UpdateError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| UpdateError::io(path, io::Error::new(io::ErrorKind::InvalidData, e))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(UpdateError::io(path, e)),
    }
}

fn save<T: Serialize>(value: &T, path: &Path) -> Result<(), UpdateError> {
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|e| UpdateError::io(path, io::Error::other(e)))?;
    write_atomic(path, &bytes)
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), UpdateError> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| UpdateError::io(dir, e))?;
    }
    let partial = path.with_extension("tmp");
    fs::write(&partial, bytes).map_err(|e| UpdateError::io(&partial, e))?;
    fs::rename(&partial, path).map_err(|e| UpdateError::io(path, e))
}

pub fn remove(path: &Path) -> Result<(), UpdateError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(UpdateError::io(path, e)),
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Arch;

    #[test]
    fn records_round_trip_and_a_missing_one_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("updates").join("pending.json");
        assert_eq!(PendingUpdate::load(&path).unwrap(), None);
        let pending = PendingUpdate {
            kind: UpdateKind::Upgrade,
            from: Version::new(0, 1, 0),
            to: Version::new(0, 2, 0),
            msi: dir.path().join("Wisp-0.2.0-x64.msi"),
            installer: Installer {
                arch: Arch::X64,
                url: "https://github.com/arellak/Wisp/releases/download/v0.2.0/Wisp-0.2.0-x64.msi"
                    .to_owned(),
                sha256: "ab".repeat(32),
                size: 1,
            },
            engine_was_running: true,
            started_at: 7,
            reboot_required: false,
        };
        pending.save(&path).unwrap();
        assert_eq!(PendingUpdate::load(&path).unwrap(), Some(pending));
        remove(&path).unwrap();
        remove(&path).unwrap();
        assert_eq!(PendingUpdate::load(&path).unwrap(), None);
    }

    #[test]
    fn a_corrupt_record_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        fs::write(&path, b"{").unwrap();
        assert!(InstallResult::load(&path).is_err());
    }
}
