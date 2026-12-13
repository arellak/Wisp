//! Per-user volume schedules shared by the daemon and the on-demand export worker.
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const FILE: &str = "volume-backups.json";
const RETRY: u64 = 15 * 60;
const MAX_ERROR: usize = 300;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Archive {
    pub timestamp: u64,
    pub size: u64,
    pub digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub folder: PathBuf,
    pub remote: bool,
    pub hours: u16,
    pub keep: u16,
    pub max_gib: u16,
    pub next: u64,
    pub retry: Option<u64>,
    pub last: Option<u64>,
    pub created: Option<String>,
    pub archives: Vec<Archive>,
    pub skipped_cleanup: bool,
    /// Why the last scheduled run failed, until one succeeds (GH-233).
    #[serde(default)]
    pub error: Option<String>,
}

impl Schedule {
    pub fn valid(&self) -> bool {
        (1..=8760).contains(&self.hours)
            && (1..=100).contains(&self.keep)
            && (1..=4096).contains(&self.max_gib)
            && self.folder.is_absolute()
    }

    pub fn due(&self, now: u64) -> bool {
        self.valid() && now >= self.next && self.retry.is_none_or(|retry| now >= retry)
    }

    pub fn failed(&mut self, now: u64, reason: &str) {
        self.retry = Some(now.saturating_add(RETRY));
        let line = reason.lines().next().unwrap_or("").trim();
        self.error = Some(line.chars().take(MAX_ERROR).collect());
    }

    /// Keep the original UTC cadence. A single catch-up covers all missed intervals.
    pub fn succeeded(&mut self, now: u64) {
        let interval = u64::from(self.hours.max(1)) * 3600;
        let remainder = now.saturating_sub(self.next) % interval;
        self.next = now.saturating_add(interval - remainder);
        self.retry = None;
        self.error = None;
        self.last = Some(now);
    }
}

pub type Plans = BTreeMap<String, Schedule>;

/// Failed runs as volume name and retry time; a new failure has a new retry time.
pub fn failures(plans: &Plans) -> Vec<(String, u64)> {
    plans
        .iter()
        .filter(|(_, plan)| plan.error.is_some())
        .filter_map(|(name, plan)| Some((name.clone(), plan.retry?)))
        .collect()
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn load(state: &Path) -> io::Result<Plans> {
    let path = state.join(FILE);
    match fs::metadata(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Plans::new()),
        Err(err) => return Err(err),
        Ok(meta) if !meta.is_file() || meta.len() > 4 << 20 => {
            return Err(io::ErrorKind::InvalidData.into());
        }
        _ => {}
    }
    serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)
}

/// The lock also serializes simultaneous GUI instances and a running export.
pub struct Locked {
    _lock: File,
    file: PathBuf,
    pub plans: Plans,
}

impl Locked {
    pub fn open(state: &Path) -> io::Result<Self> {
        fs::create_dir_all(state)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(state.join("volume-backups.lock"))?;
        lock.try_lock().map_err(io::Error::other)?;
        Ok(Self {
            _lock: lock,
            file: state.join(FILE),
            plans: load(state)?,
        })
    }

    pub fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.plans).map_err(io::Error::other)?;
        if bytes.len() > 4 << 20 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        crate::config::write_atomic(&self.file, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default_and_locked_during_export() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).unwrap().is_empty());
        let book = Locked::open(dir.path()).unwrap();
        assert!(Locked::open(dir.path()).is_err());
        book.save().unwrap();
        drop(book);
        assert!(Locked::open(dir.path()).is_ok());
    }

    #[test]
    fn utc_schedule_coalesces_missed_runs_and_retries_without_moving_the_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = Schedule {
            folder: dir.path().into(),
            remote: false,
            hours: 24,
            keep: 3,
            max_gib: 8,
            next: 100,
            retry: None,
            last: None,
            created: None,
            archives: vec![],
            skipped_cleanup: false,
            error: None,
        };
        let resumed = 100 + 3 * 86400 + 3600;
        assert!(plan.due(resumed));
        plan.failed(resumed, "disk full\nsecond line");
        assert_eq!(plan.error.as_deref(), Some("disk full"));
        assert_eq!(plan.next, 100);
        assert!(!plan.due(resumed + RETRY - 1));
        assert!(plan.due(resumed + RETRY));
        let mut plans = Plans::new();
        plans.insert("data".into(), plan.clone());
        assert_eq!(failures(&plans), [("data".to_owned(), resumed + RETRY)]);
        plan.succeeded(resumed + RETRY);
        assert_eq!(plan.error, None);
        plans.insert("data".into(), plan.clone());
        assert!(failures(&plans).is_empty());
        assert_eq!(plan.next, 100 + 4 * 86400);
        assert!(!plan.due(resumed - 3600));
        assert!(plan.due(plan.next));
        assert_eq!(plan.retry, None);
    }
}
