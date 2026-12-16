//! A private file created by the guest operator opts a crun worker into
//! recording its init lifecycle. No request strings enter the report.

use std::{
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::Write as _,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant, SystemTime},
};

const LOG: &str = "/run/wisp-fast-shim-timings";
const LIMIT: u64 = 1 << 20;

// CSV columns after worker PID and Unix start time in microseconds.
pub(super) enum Mark {
    Ready,
    Create,
    CreateOci,
    CreatedOci,
    Created,
    Start,
    Started,
    Kill,
    Reaped,
    Exited,
    Delete,
    DeleteOci,
    DeletedOci,
    Deleted,
    Shutdown,
    Cleaned,
}

const COUNT: usize = Mark::Cleaned as usize + 1;

#[derive(Default)]
pub(super) struct Timings(Option<Box<Sample>>);

struct Sample {
    file: File,
    wall: Duration,
    start: Instant,
    marks: [OnceLock<Duration>; COUNT],
}

fn private(metadata: &fs::Metadata, owner: u32) -> bool {
    metadata.is_file()
        && metadata.nlink() == 1
        && metadata.uid() == owner
        && metadata.mode() & 0o7777 == 0o600
        && metadata.len() < LIMIT
}

impl Timings {
    pub fn start(enabled: bool) -> Self {
        if enabled {
            Self::at(Path::new(LOG), 0).unwrap_or_default()
        } else {
            Self::default()
        }
    }

    fn at(path: &Path, owner: u32) -> Option<Self> {
        let before = fs::symlink_metadata(path).ok()?;
        if !private(&before, owner) {
            return None;
        }
        let file = OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
            .ok()?;
        let after = file.metadata().ok()?;
        if !private(&after, owner) || before.dev() != after.dev() || before.ino() != after.ino() {
            return None;
        }
        Some(Self(Some(Box::new(Sample {
            file,
            wall: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()?,
            start: Instant::now(),
            marks: Default::default(),
        }))))
    }

    pub fn mark(&self, mark: Mark) {
        if let Some(sample) = &self.0 {
            sample.marks[mark as usize].get_or_init(|| sample.start.elapsed());
        }
    }
}

impl Drop for Sample {
    fn drop(&mut self) {
        let mut line = format!("{},{}", std::process::id(), self.wall.as_micros());
        for mark in &self.marks {
            let us = mark.get().map_or(-1, |d| d.as_micros() as i128);
            let _ = write!(line, ",{us}");
        }
        line.push('\n');
        // Never delay shutdown behind another writer. Recheck the bound
        // under the lock since many workers can start before one finishes.
        if self.file.try_lock().is_ok()
            && self
                .file
                .metadata()
                .is_ok_and(|m| m.len() <= LIMIT - line.len() as u64)
        {
            let _ = self.file.write_all(line.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn only_a_private_preexisting_log_receives_bounded_numeric_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let owner = rustix::process::geteuid().as_raw();
        assert!(Timings::at(&path, owner).is_none());
        let file = File::create_new(&path).unwrap();
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(Timings::at(&path, owner).is_none());
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        assert!(Timings::at(&path, owner ^ 1).is_none());
        let link = dir.path().join("alias");
        symlink(&path, &link).unwrap();
        assert!(Timings::at(&link, owner).is_none());
        fs::remove_file(&link).unwrap();
        fs::hard_link(&path, &link).unwrap();
        assert!(Timings::at(&path, owner).is_none());
        fs::remove_file(link).unwrap();

        let trace = Timings::at(&path, owner).unwrap();
        trace.mark(Mark::Ready);
        trace.mark(Mark::Cleaned);
        drop(trace);
        let line = fs::read_to_string(&path).unwrap();
        let values: Vec<i128> = line
            .trim_end()
            .split(',')
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(values.len(), 2 + COUNT);
        assert_eq!(values[0], i128::from(std::process::id()));
        assert!(values[1] > 0 && values[2] >= 0);
        assert!(values[3..COUNT + 1].iter().all(|v| *v == -1));
        assert!(values[COUNT + 1] >= values[2]);

        let trace = Timings::at(&path, owner).unwrap();
        file.set_len(LIMIT - 1).unwrap();
        drop(trace);
        assert_eq!(file.metadata().unwrap().len(), LIMIT - 1);
        file.set_len(LIMIT).unwrap();
        assert!(Timings::at(&path, owner).is_none());
    }
}
