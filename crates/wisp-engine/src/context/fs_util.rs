use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use tempfile::NamedTempFile;

use super::ContextError;

const MAX_BACKUPS_PER_SECOND: u32 = 100;
/// Backups of `config.json` can hold credentials, so only the newest few are kept.
pub(crate) const KEPT_BACKUPS: usize = 3;
const BACKUP_MARKER: &str = ".wisp-backup-";

/// What the file must still hold right before it is replaced.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Expected<'a> {
    Absent,
    Bytes(&'a [u8]),
}

/// Writes through a uniquely named sibling temp file and a rename, so readers never see a
/// half-written file. When the file no longer matches `expected`, nothing is written and
/// [`ContextError::ConcurrentModification`] is returned; `before_replace` runs after that check.
pub(crate) fn write_atomic_checked(
    path: &Path,
    bytes: &[u8],
    expected: Expected<'_>,
    before_replace: impl FnOnce() -> Result<(), ContextError>,
) -> Result<(), ContextError> {
    let target = resolve_symlink(path);
    let write_error = |source| ContextError::Write {
        path: target.clone(),
        source,
    };
    let mut tmp = new_temp_sibling(&target)?;
    tmp.write_all(bytes)
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(write_error)?;
    let current = read_optional(&target)?;
    let unchanged = match expected {
        Expected::Absent => current.is_none(),
        Expected::Bytes(bytes) => current.as_deref() == Some(bytes),
    };
    if !unchanged {
        return Err(ContextError::ConcurrentModification { path: target });
    }
    before_replace()?;
    tmp.persist(&target).map_err(|err| write_error(err.error))?;
    Ok(())
}

/// A temp file next to `target` whose name is unique across processes.
pub(crate) fn new_temp_sibling(target: &Path) -> Result<NamedTempFile, ContextError> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ContextError::Write {
        path: parent.to_path_buf(),
        source,
    })?;
    let mut prefix = target.file_name().unwrap_or_default().to_os_string();
    prefix.push(".wisp-tmp-");
    tempfile::Builder::new()
        .prefix(&prefix)
        .tempfile_in(parent)
        .map_err(|source| ContextError::Write {
            path: target.to_path_buf(),
            source,
        })
}

fn resolve_symlink(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, ContextError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ContextError::Read {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Copies `bytes` next to `path` as `<name>.wisp-backup-<UTC timestamp>` without overwriting,
/// then deletes all but the newest [`KEPT_BACKUPS`].
pub(crate) fn write_backup(path: &Path, bytes: &[u8]) -> Result<PathBuf, ContextError> {
    let backup = create_backup(path, bytes)?;
    prune_backups(path, KEPT_BACKUPS);
    Ok(backup)
}

/// A new backup always sorts after the existing ones, even after older ones were pruned.
fn create_backup(path: &Path, bytes: &[u8]) -> Result<PathBuf, ContextError> {
    let stamp = utc_timestamp(SystemTime::now());
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let first = list_backups(path)
        .into_iter()
        .filter(|(key, _)| key.stamp == stamp)
        .map(|(key, _)| key.attempt + 1)
        .max()
        .unwrap_or(0);
    let mut backup = path.to_path_buf();
    for attempt in first..first.saturating_add(MAX_BACKUPS_PER_SECOND) {
        backup = if attempt == 0 {
            path.with_file_name(format!("{name}{BACKUP_MARKER}{stamp}"))
        } else {
            path.with_file_name(format!("{name}{BACKUP_MARKER}{stamp}-{attempt}"))
        };
        let created = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup);
        match created {
            Ok(mut file) => {
                return file
                    .write_all(bytes)
                    .map(|()| backup.clone())
                    .map_err(|source| ContextError::Write {
                        path: backup,
                        source,
                    });
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(ContextError::Write {
                    path: backup,
                    source,
                });
            }
        }
    }
    Err(ContextError::Write {
        path: backup,
        source: io::ErrorKind::AlreadyExists.into(),
    })
}

/// Best effort: a backup that cannot be deleted must not fail the save it protected.
fn prune_backups(path: &Path, keep: usize) {
    let mut backups = list_backups(path);
    backups.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old) in backups.into_iter().skip(keep) {
        fs::remove_file(old).ok();
    }
}

fn list_backups(path: &Path) -> Vec<(BackupKey, PathBuf)> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let prefix = format!("{}{BACKUP_MARKER}", name.to_string_lossy());
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let key = BackupKey::parse(file_name.to_str()?.strip_prefix(&prefix)?)?;
            Some((key, entry.path()))
        })
        .collect()
}

/// `<stamp>` or `<stamp>-<attempt>`; the stamp sorts as text, the attempt as a number.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BackupKey {
    stamp: String,
    attempt: u32,
}

impl BackupKey {
    fn parse(suffix: &str) -> Option<Self> {
        let (stamp, attempt) = match suffix.split_once('-') {
            Some((stamp, attempt)) => (stamp, attempt.parse().ok()?),
            None => (suffix, 0),
        };
        let valid = stamp.len() == 16
            && stamp.ends_with('Z')
            && stamp.as_bytes()[8] == b'T'
            && stamp
                .bytes()
                .enumerate()
                .all(|(i, b)| i == 8 || i == 15 || b.is_ascii_digit());
        valid.then(|| Self {
            stamp: stamp.to_owned(),
            attempt,
        })
    }
}

/// Formats as `YYYYMMDDTHHMMSSZ`, which sorts chronologically and is valid in file names.
pub(crate) fn utc_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
    )
}

/// Howard Hinnant's days-to-civil algorithm for the proleptic Gregorian calendar.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn formats_utc_timestamps() {
        assert_eq!(utc_timestamp(UNIX_EPOCH), "19700101T000000Z");
        let time = UNIX_EPOCH + Duration::from_secs(1_796_973_961);
        assert_eq!(utc_timestamp(time), "20261211T072601Z");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400);
        assert_eq!(utc_timestamp(leap), "20000229T000000Z");
    }

    #[test]
    fn backups_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let first = write_backup(&path, b"one").unwrap();
        let second = write_backup(&path, b"two").unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(first).unwrap(), b"one");
        assert_eq!(fs::read(second).unwrap(), b"two");
    }

    #[test]
    fn only_the_newest_backups_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let old = dir.path().join("config.json.wisp-backup-20200101T000000Z");
        fs::write(&old, "old").unwrap();
        let foreign = dir.path().join("config.json.wisp-backup-mine");
        fs::write(&foreign, "keep").unwrap();
        let written: Vec<PathBuf> = (0..12)
            .map(|i| write_backup(&path, format!("{i}").as_bytes()).unwrap())
            .collect();
        let mut left: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| *path != foreign)
            .collect();
        left.sort();
        let mut newest = written[written.len() - KEPT_BACKUPS..].to_vec();
        newest.sort();
        assert_eq!(left, newest);
        assert!(!old.exists());
        assert!(foreign.exists());
    }

    #[test]
    fn backup_keys_order_attempts_numerically() {
        let key = |s| BackupKey::parse(s).unwrap();
        assert!(key("20261211T072601Z-10") > key("20261211T072601Z-9"));
        assert!(key("20261211T072601Z-1") > key("20261211T072601Z"));
        assert!(key("20261211T072602Z") > key("20261211T072601Z-99"));
        assert!(BackupKey::parse("mine").is_none());
        assert!(BackupKey::parse("20261211T072601Z-x").is_none());
    }

    #[test]
    fn atomic_write_creates_parents_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a").join("meta.json");
        write_atomic_checked(&path, b"{}", Expected::Absent, || Ok(())).unwrap();
        write_atomic_checked(&path, b"{\"x\":1}", Expected::Bytes(b"{}"), || Ok(())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"x\":1}");
        let entries = fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(entries, 1);
    }

    #[test]
    fn checked_write_refuses_a_changed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "theirs").unwrap();
        let result = write_atomic_checked(&path, b"ours", Expected::Bytes(b"loaded"), || {
            panic!("must not run before a failed check")
        });
        assert!(matches!(
            result,
            Err(ContextError::ConcurrentModification { .. }),
        ));
        let result = write_atomic_checked(&path, b"ours", Expected::Absent, || Ok(()));
        assert!(matches!(
            result,
            Err(ContextError::ConcurrentModification { .. }),
        ));
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        write_atomic_checked(&path, b"ours", Expected::Bytes(b"theirs"), || Ok(())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"ours");
    }

    #[test]
    fn temp_names_differ_within_one_process() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.json");
        let a = new_temp_sibling(&target).unwrap();
        let b = new_temp_sibling(&target).unwrap();
        assert_ne!(a.path(), b.path());
        assert!(
            a.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("config.json.wisp-tmp-"),
        );
    }
}
