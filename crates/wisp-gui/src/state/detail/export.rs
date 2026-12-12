use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::state::timestamp::Timestamp;

/// `web-20261211-100002`: the container's name and the UTC time, safe as a Windows file name.
fn stem(container: &str, now: SystemTime) -> String {
    let stamp: String = Timestamp::from_system(now)
        .display_millis()
        .chars()
        .take(19)
        .filter(char::is_ascii_digit)
        .collect();
    let (date, time) = stamp.split_at(8.min(stamp.len()));
    let name: String = container
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = name.trim_matches('.');
    let name = if name.is_empty() { "container" } else { name };
    format!("{name}-{date}-{time}")
}

pub fn file_name(container: &str, now: SystemTime) -> String {
    format!("{}.log", stem(container, now))
}

/// Saves within the same second get `-2`, `-3` and so on, up to this number.
const MAX_SUFFIX: u32 = 1_000;

/// Writes the log text into a new file in `dir`, which is created when missing; an existing
/// file is never replaced. Returns the file's path.
pub fn save(dir: &Path, container: &str, text: &str) -> io::Result<PathBuf> {
    save_at(dir, container, text, SystemTime::now())
}

/// [`save`] at the time `now`.
pub fn save_at(dir: &Path, container: &str, text: &str, now: SystemTime) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stem = stem(container, now);
    for suffix in 1..=MAX_SUFFIX {
        let name = if suffix == 1 {
            format!("{stem}.log")
        } else {
            format!("{stem}-{suffix}.log")
        };
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(text.as_bytes()) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(error);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{stem}.log and {MAX_SUFFIX} numbered copies exist already"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_safe_and_dated() {
        let now = Timestamp {
            secs: 1_796_983_202,
            nanos: 0,
        }
        .to_system();
        assert_eq!(file_name("web", now), "web-20261211-100002.log");
        assert_eq!(file_name("a/b:c", now), "a_b_c-20261211-100002.log");
        assert_eq!(file_name("..", now), "container-20261211-100002.log");
    }

    #[test]
    fn saves_into_a_new_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Downloads");
        let path = save(&target, "web", "a\nb\n").unwrap();
        assert!(path.starts_with(&target));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "a\nb\n");
    }

    #[test]
    fn a_second_save_in_the_same_second_keeps_the_first_file() {
        let dir = tempfile::tempdir().unwrap();
        let now = Timestamp {
            secs: 1_796_983_202,
            nanos: 0,
        }
        .to_system();
        let first = save_at(dir.path(), "web", "first", now).unwrap();
        let second = save_at(dir.path(), "web", "second", now).unwrap();
        let third = save_at(dir.path(), "web", "third", now).unwrap();
        assert_eq!(first, dir.path().join("web-20261211-100002.log"));
        assert_eq!(second, dir.path().join("web-20261211-100002-2.log"));
        assert_eq!(third, dir.path().join("web-20261211-100002-3.log"));
        assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "second");
        assert_eq!(std::fs::read_to_string(third).unwrap(), "third");
    }
}
