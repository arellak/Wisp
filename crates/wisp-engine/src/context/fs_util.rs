use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use super::ContextError;

const MAX_BACKUPS_PER_SECOND: u32 = 100;

/// Writes through a sibling temp file and a rename, so readers never see a half-written file.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ContextError> {
    let target = resolve_symlink(path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|source| ContextError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let mut tmp_name = target.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".wisp-tmp-{}", std::process::id()));
    let tmp = target.with_file_name(tmp_name);
    let written = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, &target));
    written.map_err(|source| {
        fs::remove_file(&tmp).ok();
        ContextError::Write {
            path: target.clone(),
            source,
        }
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

/// Copies `bytes` next to `path` as `<name>.wisp-backup-<UTC timestamp>` without overwriting.
pub(crate) fn write_backup(path: &Path, bytes: &[u8]) -> Result<PathBuf, ContextError> {
    let stamp = utc_timestamp(SystemTime::now());
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut backup = path.with_file_name(format!("{name}.wisp-backup-{stamp}"));
    for attempt in 1..=MAX_BACKUPS_PER_SECOND {
        let created = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup);
        match created {
            Ok(mut file) => {
                return io::Write::write_all(&mut file, bytes)
                    .map(|()| backup.clone())
                    .map_err(|source| ContextError::Write {
                        path: backup,
                        source,
                    });
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                backup = path.with_file_name(format!("{name}.wisp-backup-{stamp}-{attempt}"));
            }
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
    fn atomic_write_creates_parents_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a").join("meta.json");
        write_atomic(&path, b"{}").unwrap();
        write_atomic(&path, b"{\"x\":1}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"x\":1}");
        let entries = fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(entries, 1);
    }
}
