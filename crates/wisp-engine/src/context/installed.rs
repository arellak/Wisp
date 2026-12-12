//! The CLI plugins Wisp copied into `<docker config dir>/cli-plugins`, so that uninstalling
//! removes exactly those copies and nothing the user replaced since (GH-61).

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wisp_core::config::write_atomic;

use super::{ContextError, fs_util::read_optional, plugins::user_plugin_dir};

/// Kept in Wisp's state directory.
pub const PLUGIN_RECORD_FILE: &str = "cli-plugins.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedPlugin {
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRecord {
    pub plugins: Vec<RecordedPlugin>,
}

impl PluginRecord {
    pub fn load(path: &Path) -> Result<Self, ContextError> {
        let Some(bytes) = read_optional(path)? else {
            return Ok(Self::default());
        };
        serde_json::from_slice(&bytes).map_err(|source| ContextError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Writes the record, or deletes the file when nothing is recorded.
    pub fn save(&self, path: &Path) -> Result<(), ContextError> {
        let write_error = |source| ContextError::Write {
            path: path.to_path_buf(),
            source,
        };
        if self.plugins.is_empty() {
            return match fs::remove_file(path) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => Err(write_error(err)),
                _ => Ok(()),
            };
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(|source| ContextError::Encode {
            path: path.to_path_buf(),
            source,
        })?;
        write_atomic(path, &bytes).map_err(write_error)
    }

    fn sha256_of(&self, path: &Path) -> Option<&str> {
        self.plugins
            .iter()
            .find(|plugin| plugin.path == path)
            .map(|plugin| plugin.sha256.as_str())
    }
}

fn sha256_file(path: &Path) -> Result<Option<String>, ContextError> {
    Ok(read_optional(path)?.map(|bytes| sha256_hex(&bytes)))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Adds the files `configure_plugins` just copied, with their hashes, to the record at `record`.
pub fn record_installed(record: &Path, installed: &[PathBuf]) -> Result<(), ContextError> {
    if installed.is_empty() {
        return Ok(());
    }
    let mut current = PluginRecord::load(record)?;
    for path in installed {
        let Some(sha256) = sha256_file(path)? else {
            continue;
        };
        current.plugins.retain(|plugin| plugin.path != *path);
        current.plugins.push(RecordedPlugin {
            path: path.clone(),
            sha256,
        });
    }
    current.save(record)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginCleanup {
    pub removed: Vec<PathBuf>,
    /// Plugins of Wisp's names that are not the copy Wisp put there; they stay.
    pub kept: Vec<PathBuf>,
}

/// Deletes the plugins in `<config dir>/cli-plugins`, and those in the record, that still hold
/// the bytes Wisp recorded for them or the bytes of Wisp's own copy in `wisp_dir`. Anything
/// else stays. The record keeps only what was not removed.
pub fn remove_installed_plugins(
    config_dir: &Path,
    wisp_dir: &Path,
    record_path: &Path,
) -> Result<PluginCleanup, ContextError> {
    let mut record = PluginRecord::load(record_path)?;
    let user_dir = user_plugin_dir(config_dir);
    let mut candidates: Vec<PathBuf> = record
        .plugins
        .iter()
        .map(|plugin| plugin.path.clone())
        .collect();
    for name in plugin_files(wisp_dir) {
        let path = user_dir.join(name);
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    }
    let mut cleanup = PluginCleanup::default();
    for path in candidates {
        let Some(name) = path.file_name() else {
            continue;
        };
        let Some(actual) = sha256_file(&path)? else {
            continue;
        };
        let bundled = sha256_file(&wisp_dir.join(name))?;
        let ours =
            record.sha256_of(&path) == Some(actual.as_str()) || bundled.as_deref() == Some(&actual);
        if !ours {
            cleanup.kept.push(path);
            continue;
        }
        fs::remove_file(&path).map_err(|source| ContextError::Write {
            path: path.clone(),
            source,
        })?;
        cleanup.removed.push(path);
    }
    record
        .plugins
        .retain(|plugin| !cleanup.removed.contains(&plugin.path) && plugin.path.is_file());
    record.save(record_path)?;
    Ok(cleanup)
}

fn plugin_files(dir: &Path) -> Vec<std::ffi::OsString> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .map(|entry| entry.file_name())
        .filter(|name| name.to_string_lossy().starts_with("docker-"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _root: tempfile::TempDir,
        config_dir: PathBuf,
        wisp_dir: PathBuf,
        record: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let config_dir = root.path().join("docker");
            let wisp_dir = root.path().join("wisp").join("cli-plugins");
            fs::create_dir_all(user_plugin_dir(&config_dir)).unwrap();
            fs::create_dir_all(&wisp_dir).unwrap();
            Self {
                record: root.path().join("state").join(PLUGIN_RECORD_FILE),
                _root: root,
                config_dir,
                wisp_dir,
            }
        }

        fn user(&self, name: &str) -> PathBuf {
            user_plugin_dir(&self.config_dir).join(name)
        }

        fn bundle(&self, name: &str, body: &str) {
            fs::write(self.wisp_dir.join(name), body).unwrap();
        }
    }

    #[test]
    fn removes_recorded_copies_and_keeps_replaced_ones() {
        let f = Fixture::new();
        let compose = f.user("docker-compose.exe");
        let buildx = f.user("docker-buildx.exe");
        fs::write(&compose, "compose 5.1").unwrap();
        fs::write(&buildx, "buildx 0.30").unwrap();
        record_installed(&f.record, &[compose.clone(), buildx.clone()]).unwrap();
        assert_eq!(PluginRecord::load(&f.record).unwrap().plugins.len(), 2);
        fs::write(&buildx, "buildx 0.31 from the user").unwrap();

        let cleanup = remove_installed_plugins(&f.config_dir, &f.wisp_dir, &f.record).unwrap();
        assert_eq!(cleanup.removed, std::slice::from_ref(&compose));
        assert_eq!(cleanup.kept, std::slice::from_ref(&buildx));
        assert!(!compose.exists());
        assert_eq!(
            fs::read_to_string(&buildx).unwrap(),
            "buildx 0.31 from the user",
        );
        let left = PluginRecord::load(&f.record).unwrap();
        assert_eq!(left.plugins.len(), 1);
        assert_eq!(left.plugins[0].path, buildx);
    }

    #[test]
    fn removes_unrecorded_copies_identical_to_wisps_own() {
        let f = Fixture::new();
        f.bundle("docker-compose.exe", "compose 5.1");
        f.bundle("docker-buildx.exe", "buildx 0.30");
        let compose = f.user("docker-compose.exe");
        let buildx = f.user("docker-buildx.exe");
        let scan = f.user("docker-scan.exe");
        fs::write(&compose, "compose 5.1").unwrap();
        fs::write(&buildx, "buildx 0.29 from Docker Desktop").unwrap();
        fs::write(&scan, "compose 5.1").unwrap();

        let cleanup = remove_installed_plugins(&f.config_dir, &f.wisp_dir, &f.record).unwrap();
        assert_eq!(cleanup.removed, std::slice::from_ref(&compose));
        assert_eq!(cleanup.kept, std::slice::from_ref(&buildx));
        assert!(buildx.exists() && scan.exists());
        assert!(!f.record.exists());
    }

    #[test]
    fn the_last_removal_deletes_the_record() {
        let f = Fixture::new();
        let compose = f.user("docker-compose.exe");
        fs::write(&compose, "compose").unwrap();
        record_installed(&f.record, std::slice::from_ref(&compose)).unwrap();
        assert!(f.record.is_file());
        let cleanup = remove_installed_plugins(&f.config_dir, &f.wisp_dir, &f.record).unwrap();
        assert_eq!(cleanup.removed, [compose]);
        assert!(!f.record.exists());
        let again = remove_installed_plugins(&f.config_dir, &f.wisp_dir, &f.record).unwrap();
        assert_eq!(again, PluginCleanup::default());
    }
}
