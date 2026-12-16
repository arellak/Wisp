//! A guest benchmark opts in by placing a regular file in /run. The task
//! cannot select the file or contribute strings to it.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant},
};

const LOG: &str = "/run/wisp-fast-profile-timings";

pub(super) enum Event {
    First,
    Exit,
    Cleanup,
    Refill,
    Acquire,
    NetworkStart,
    NetworkEnd,
}

pub(super) struct Timings {
    start: Instant,
    file: Option<File>,
    marks: [OnceLock<Duration>; 7],
}

fn open_log(path: &Path) -> Option<File> {
    let before = fs::symlink_metadata(path).ok()?;
    if !before.is_file()
        || before.nlink() != 1
        || before.uid() != rustix::process::geteuid().as_raw()
    {
        return None;
    }
    let file = OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    let after = file.metadata().ok()?;
    (before.dev() == after.dev() && before.ino() == after.ino()).then_some(file)
}

impl Timings {
    pub fn start() -> Self {
        Self::at(Path::new(LOG))
    }

    pub(super) fn at(path: &Path) -> Self {
        Self {
            start: Instant::now(),
            file: open_log(path),
            marks: Default::default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.file.is_some()
    }

    pub fn mark(&self, event: Event) {
        if self.enabled() {
            self.marks[event as usize].get_or_init(|| self.start.elapsed());
        }
    }

    pub fn report(self, peer: bool, ok: bool) {
        let Some(mut file) = self.file else { return };
        let us = |event: Event| {
            self.marks[event as usize]
                .get()
                .map_or(-1, |d| d.as_micros() as i128)
        };
        // All offsets start at execute(), before acquiring the network.
        // Use a single append for concurrent workers. Profiling is best effort.
        let line = format!(
            "{},{},{},{},{},{},{},{},{},{}\n",
            u8::from(peer),
            u8::from(ok),
            us(Event::First),
            us(Event::Exit),
            us(Event::Cleanup),
            us(Event::Refill),
            self.start.elapsed().as_micros(),
            us(Event::Acquire),
            us(Event::NetworkStart),
            us(Event::NetworkEnd),
        );
        let _ = file.write_all(line.as_bytes());
    }
}
