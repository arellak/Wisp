//! `migration/state.json`: which items a run finished, so an interrupted migration resumes
//! without duplicates. Written atomically after every item transition.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::error::MigrateError;

const SCHEMA: u32 = 1;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRecord {
    pub status: ItemStatus,
    /// Only a volume the migration created may be emptied and copied again on resume.
    pub created_by_migration: bool,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationState {
    pub schema: u32,
    pub source_engine_id: String,
    #[serde(default)]
    pub images: BTreeMap<String, ImageRecord>,
    #[serde(default)]
    pub volumes: BTreeMap<String, VolumeRecord>,
}

impl MigrationState {
    pub fn new(source_engine_id: &str) -> Self {
        Self {
            schema: SCHEMA,
            source_engine_id: source_engine_id.to_owned(),
            images: BTreeMap::new(),
            volumes: BTreeMap::new(),
        }
    }

    /// The recorded state for this source engine, or a fresh one. A state of another engine
    /// is refused unless `fresh` discards it.
    pub fn for_source(
        recorded: Option<Self>,
        source_engine_id: &str,
        fresh: bool,
    ) -> Result<Self, MigrateError> {
        match recorded {
            Some(state) if state.source_engine_id == source_engine_id && !fresh => Ok(state),
            Some(state) if !fresh => Err(MigrateError::StateMismatch {
                recorded: state.source_engine_id,
                current: source_engine_id.to_owned(),
            }),
            _ => Ok(Self::new(source_engine_id)),
        }
    }

    pub fn volume_created_by_migration(&self, name: &str) -> bool {
        self.volumes
            .get(name)
            .is_some_and(|record| record.created_by_migration)
    }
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
        let state: MigrationState =
            serde_json::from_str(&text).map_err(|e| MigrateError::StateParse {
                path: self.path.clone(),
                reason: e.to_string(),
            })?;
        if state.schema != SCHEMA {
            return Err(MigrateError::StateParse {
                path: self.path.clone(),
                reason: format!("unknown schema {}", state.schema),
            });
        }
        Ok(Some(state))
    }

    pub fn save(&self, state: &MigrationState) -> Result<(), MigrateError> {
        let io_error = |source| MigrateError::StateIo {
            path: self.path.clone(),
            source,
        };
        let text = serde_json::to_vec_pretty(state).map_err(|e| io_error(e.into()))?;
        wisp_core::config::write_atomic(&self.path, &text).map_err(io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = StateFile::in_data_dir(dir.path());
        assert_eq!(file.load().unwrap(), None);
        let mut state = MigrationState::new("ENGINE");
        state.volumes.insert(
            "pgdata".to_owned(),
            VolumeRecord {
                status: ItemStatus::InProgress,
                created_by_migration: true,
                bytes: 0,
                manifest: None,
                error: None,
            },
        );
        file.save(&state).unwrap();
        assert_eq!(file.load().unwrap(), Some(state.clone()));
        assert!(file.path().ends_with("migration/state.json"));
        assert!(state.volume_created_by_migration("pgdata"));
        assert!(!state.volume_created_by_migration("other"));
    }

    #[test]
    fn a_state_of_another_engine_needs_fresh() {
        let recorded = MigrationState::new("OLD");
        let err = MigrationState::for_source(Some(recorded.clone()), "NEW", false).unwrap_err();
        assert!(matches!(err, MigrateError::StateMismatch { .. }), "{err}");
        let fresh = MigrationState::for_source(Some(recorded.clone()), "NEW", true).unwrap();
        assert_eq!(fresh, MigrationState::new("NEW"));
        let resumed = MigrationState::for_source(Some(recorded.clone()), "OLD", false).unwrap();
        assert_eq!(resumed, recorded);
        let first = MigrationState::for_source(None, "NEW", false).unwrap();
        assert_eq!(first.source_engine_id, "NEW");
    }

    #[test]
    fn a_damaged_state_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let file = StateFile::new(dir.path().join("state.json"));
        fs::write(file.path(), "{").unwrap();
        assert!(matches!(file.load(), Err(MigrateError::StateParse { .. }),));
    }
}
