//! `migration/state.json`: which items a run finished, so an interrupted migration resumes
//! without duplicates. Written atomically after every item transition, by one run at a time.

use std::{
    collections::BTreeMap,
    fs, io,
    io::Write as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};

use crate::{error::MigrateError, inventory::Volume};

const SCHEMA: u32 = 2;
const LOCK_FILE: &str = "migrate.lock";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    InProgress,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRecord {
    pub status: ItemStatus,
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default)]
    pub bytes: u64,
    /// The image's ID on the target, which differs from the source's with containerd's store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRecord {
    pub status: ItemStatus,
    /// Only a volume the migration created may be emptied and copied again on resume.
    pub created_by_migration: bool,
    /// `CreatedAt` of the volume the migration created, so a volume the user made under the
    /// same name later is not taken for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_created_at: Option<String>,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl VolumeRecord {
    /// Whether `target` is the very volume this record's run created.
    pub fn owns(&self, target_created_at: Option<&str>) -> bool {
        self.created_by_migration
            && self.target_created_at.is_some()
            && self.target_created_at.as_deref() == target_created_at
    }
}

/// A standalone container recreated on the target, by source container ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerRecord {
    pub status: ItemStatus,
    /// The name it got on the target.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationState {
    pub schema: u32,
    pub source_engine_id: String,
    pub target_engine_id: String,
    #[serde(default)]
    pub images: BTreeMap<String, ImageRecord>,
    #[serde(default)]
    pub volumes: BTreeMap<String, VolumeRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub containers: BTreeMap<String, ContainerRecord>,
}

impl MigrationState {
    pub fn new(source_engine_id: &str, target_engine_id: &str) -> Self {
        Self {
            schema: SCHEMA,
            source_engine_id: source_engine_id.to_owned(),
            target_engine_id: target_engine_id.to_owned(),
            images: BTreeMap::new(),
            volumes: BTreeMap::new(),
            containers: BTreeMap::new(),
        }
    }

    /// The recorded state for this pair of engines, or a fresh one. A state of another pair
    /// (another Docker Desktop, or Wisp after a reset) is refused unless `fresh` discards it.
    pub fn for_engines(
        recorded: Option<Self>,
        source_engine_id: &str,
        target_engine_id: &str,
        fresh: bool,
    ) -> Result<Self, MigrateError> {
        match recorded {
            Some(_) | None if fresh => Ok(Self::new(source_engine_id, target_engine_id)),
            Some(state)
                if state.source_engine_id == source_engine_id
                    && state.target_engine_id == target_engine_id =>
            {
                Ok(state)
            }
            Some(state) => Err(MigrateError::StateMismatch {
                recorded: format!("{} -> {}", state.source_engine_id, state.target_engine_id),
                current: format!("{source_engine_id} -> {target_engine_id}"),
            }),
            None => Ok(Self::new(source_engine_id, target_engine_id)),
        }
    }

    /// Whether the target volume is one an earlier run created and the user did not replace.
    pub fn owns_volume(&self, target: &Volume) -> bool {
        self.volumes
            .get(&target.name)
            .is_some_and(|record| record.owns(target.created_at.as_deref()))
    }
}

/// Held while a run writes; a second `wisp migrate` refuses to start. The operating system
/// drops the lock when the process dies, so a killed run never leaves a stale one.
#[derive(Debug)]
pub struct MigrationLock {
    _file: fs::File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateFile {
    path: PathBuf,
}

impl StateFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// `migration/state.json` below Wisp's data directory.
    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self::new(data_dir.join("migration").join("state.json"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn dir(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new("."))
    }

    pub fn lock(&self) -> Result<MigrationLock, MigrateError> {
        let path = self.dir().join(LOCK_FILE);
        let io_error = |source| MigrateError::StateIo {
            path: path.clone(),
            source,
        };
        fs::create_dir_all(self.dir()).map_err(io_error)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(io_error)?;
        match file.try_lock() {
            Ok(()) => Ok(MigrationLock { _file: file }),
            Err(fs::TryLockError::WouldBlock) => Err(MigrateError::Locked { path }),
            Err(fs::TryLockError::Error(source)) => Err(io_error(source)),
        }
    }

    /// The state for this pair of engines. With `fresh` the file is not read at all, so a
    /// damaged one does not stand in the way.
    pub fn open(
        &self,
        source_engine_id: &str,
        target_engine_id: &str,
        fresh: bool,
    ) -> Result<MigrationState, MigrateError> {
        let recorded = if fresh { None } else { self.load()? };
        MigrationState::for_engines(recorded, source_engine_id, target_engine_id, fresh)
    }

    pub fn load(&self) -> Result<Option<MigrationState>, MigrateError> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(MigrateError::StateIo {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        let parse_error = |reason: String| MigrateError::StateParse {
            path: self.path.clone(),
            reason,
        };
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| parse_error(e.to_string()))?;
        let schema = value.get("schema").and_then(serde_json::Value::as_u64);
        if schema != Some(u64::from(SCHEMA)) {
            return Err(parse_error(format!(
                "schema {} instead of {SCHEMA}",
                schema.map_or_else(|| "missing".to_owned(), |s| s.to_string()),
            )));
        }
        serde_json::from_value(value)
            .map(Some)
            .map_err(|e| parse_error(e.to_string()))
    }

    /// Writes to a temporary file of this process and renames it over the state.
    pub fn save(&self, state: &MigrationState) -> Result<(), MigrateError> {
        static WRITES: AtomicU64 = AtomicU64::new(0);
        let io_error = |source| MigrateError::StateIo {
            path: self.path.clone(),
            source,
        };
        let text = serde_json::to_vec_pretty(state).map_err(|e| io_error(e.into()))?;
        fs::create_dir_all(self.dir()).map_err(io_error)?;
        let file_name = self
            .path
            .file_name()
            .map_or_else(|| "state.json".into(), |name| name.to_string_lossy());
        let tmp = self.dir().join(format!(
            ".{file_name}.{}-{}.tmp",
            std::process::id(),
            WRITES.fetch_add(1, Ordering::Relaxed),
        ));
        let written = (|| {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&text)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written.map_err(io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::tests::volume;

    fn record(status: ItemStatus, created_at: Option<&str>) -> VolumeRecord {
        VolumeRecord {
            status,
            created_by_migration: true,
            target_created_at: created_at.map(str::to_owned),
            bytes: 0,
            manifest: None,
            error: None,
        }
    }

    #[test]
    fn state_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = StateFile::in_data_dir(dir.path());
        assert_eq!(file.load().unwrap(), None);
        let mut state = MigrationState::new("SRC", "DST");
        let pgdata = volume("pgdata", 1);
        state.volumes.insert(
            "pgdata".to_owned(),
            record(ItemStatus::InProgress, pgdata.created_at.as_deref()),
        );
        file.save(&state).unwrap();
        file.save(&state).unwrap();
        assert_eq!(file.load().unwrap(), Some(state.clone()));
        assert!(file.path().ends_with("migration/state.json"));
        assert!(state.owns_volume(&pgdata));
        assert!(!state.owns_volume(&volume("other", 1)));
        let leftovers: Vec<_> = fs::read_dir(file.dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_volume_recreated_under_the_same_name_is_not_owned() {
        let mut state = MigrationState::new("SRC", "DST");
        state.volumes.insert(
            "pgdata".to_owned(),
            record(ItemStatus::InProgress, Some("2026-12-01T10:00:00Z")),
        );
        let mut recreated = volume("pgdata", 1);
        recreated.created_at = Some("2026-12-02T08:00:00Z".to_owned());
        assert!(!state.owns_volume(&recreated));
        recreated.created_at = None;
        assert!(!state.owns_volume(&recreated));
        state
            .volumes
            .insert("pgdata".to_owned(), record(ItemStatus::Done, None));
        assert!(!state.owns_volume(&recreated));
    }

    #[test]
    fn a_state_of_another_engine_pair_needs_fresh() {
        let recorded = MigrationState::new("OLD", "WISP");
        for (source, target) in [("NEW", "WISP"), ("OLD", "RESET")] {
            let err = MigrationState::for_engines(Some(recorded.clone()), source, target, false)
                .unwrap_err();
            assert!(matches!(err, MigrateError::StateMismatch { .. }), "{err}");
            assert!(err.to_string().contains("--fresh"), "{err}");
            let fresh =
                MigrationState::for_engines(Some(recorded.clone()), source, target, true).unwrap();
            assert_eq!(fresh, MigrationState::new(source, target));
        }
        let resumed =
            MigrationState::for_engines(Some(recorded.clone()), "OLD", "WISP", false).unwrap();
        assert_eq!(resumed, recorded);
        let first = MigrationState::for_engines(None, "NEW", "WISP", false).unwrap();
        assert_eq!(first.source_engine_id, "NEW");
    }

    #[test]
    fn a_damaged_state_is_reported_and_fresh_ignores_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = StateFile::new(dir.path().join("state.json"));
        for damaged in ["{", r#"{"schema": 1, "source_engine_id": "X"}"#, "[]"] {
            fs::write(file.path(), damaged).unwrap();
            let err = file.open("SRC", "DST", false).unwrap_err();
            assert!(matches!(err, MigrateError::StateParse { .. }), "{err}");
            assert!(err.to_string().contains("--fresh"), "{err}");
            assert_eq!(
                file.open("SRC", "DST", true).unwrap(),
                MigrationState::new("SRC", "DST"),
            );
        }
    }

    #[test]
    fn a_second_lock_is_refused_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let file = StateFile::in_data_dir(dir.path());
        let first = file.lock().unwrap();
        let second = StateFile::in_data_dir(dir.path()).lock().unwrap_err();
        assert!(matches!(second, MigrateError::Locked { .. }), "{second}");
        drop(first);
        file.lock().unwrap();
    }
}
