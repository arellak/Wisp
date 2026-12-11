use std::{
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::state::timestamp::Timestamp;

/// `web-20261211-100002.log`: the container's name and the UTC time, safe as a Windows file name.
pub fn file_name(container: &str, now: SystemTime) -> String {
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
    format!("{name}-{date}-{time}.log")
}

/// Writes the log text into `dir`, which is created when missing; returns the file's path.
pub fn save(dir: &Path, container: &str, text: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(file_name(container, SystemTime::now()));
    std::fs::write(&path, text)?;
    Ok(path)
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
}
