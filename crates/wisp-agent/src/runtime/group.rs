//! Operations confined to the validated leaf of one Wisp task.

use std::{
    fs, future, io,
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use rustix::{
    fs::inotify::{self, CreateFlags, WatchFlags},
    process::{self, Pid, PidfdFlags},
};
use tokio::io::Interest;

use super::{model::Cgroup, reservation::Reservation, rpc::Result, stats, sys};

enum Watch {
    Priority(sys::Registered),
    Inotify(sys::Registered),
}

pub struct Group {
    pub path: PathBuf,
    pub private_pid: bool,
    pub isolated_delete: bool,
    pub reservation: Option<Reservation>,
    changes: Option<Watch>,
    oom_kills: u64,
}

impl Group {
    pub fn new(group: Cgroup, reservation: Option<Reservation>) -> Self {
        // Some older kernels lack notifications on memory.events. Always
        // check the counter again at exit so fast OOM kills are not missed.
        let changes = watch(&group.path).ok();
        Self {
            path: group.path,
            private_pid: group.private_pid,
            isolated_delete: group.isolated_delete,
            reservation,
            changes,
            oom_kills: 0,
        }
    }

    pub async fn changed(group: Option<&Self>) -> io::Result<()> {
        let Some(changes) = group.and_then(|group| group.changes.as_ref()) else {
            return future::pending().await;
        };
        match changes {
            Watch::Priority(fd) => {
                let mut ready = fd.ready(Interest::PRIORITY).await?;
                // Reading at offset zero acknowledges the kernfs change on
                // this descriptor. take_oom samples the latest counter.
                acknowledge(fd.get_ref())?;
                ready.clear_ready();
            }
            Watch::Inotify(fd) => {
                let mut buffer = [0; 4096];
                fd.async_io(Interest::READABLE, |fd| {
                    rustix::io::read(fd, &mut buffer[..]).map_err(io::Error::from)
                })
                .await?;
            }
        }
        Ok(())
    }

    pub fn stop_watching(&mut self) {
        self.changes = None;
    }

    pub fn take_oom(&mut self) -> bool {
        if let Ok(count) = stats::oom_kills(&self.path)
            && count > self.oom_kills
        {
            self.oom_kills = count;
            return true;
        }
        false
    }

    pub fn signal_all(&self, signal: u32) -> Result<()> {
        let path = match &self.reservation {
            Some(owner) => owner.live_path()?,
            None => self.path.clone(),
        };
        if signal == libc::SIGKILL as u32 {
            match fs::write(path.join("cgroup.kill"), "1") {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        // Pin before rechecking membership. A PID in the snapshot might
        // already have been recycled by the time we come to signal it.
        let group = self
            .path
            .strip_prefix("/sys/fs/cgroup")
            .map_err(|_| io::Error::other("invalid task cgroup"))?;
        let group = Path::new("/").join(group);
        for pid in stats::pids(&path)? {
            let Some(number) = Pid::from_raw(pid as i32) else {
                continue;
            };
            let handle = match process::pidfd_open(number, PidfdFlags::empty()) {
                Ok(handle) => handle,
                Err(rustix::io::Errno::SRCH) => continue,
                Err(error) => return Err(error.into()),
            };
            let current = fs::read_to_string(format!("/proc/{pid}/cgroup"))
                .ok()
                .and_then(|text| crate::cgroup::own_cgroup(&text));
            if !current
                .as_deref()
                .is_some_and(|path| Path::new(path).starts_with(&group))
            {
                continue;
            }
            if let Some(owner) = &self.reservation {
                owner.live_path()?;
            }
            if let Err(error) = sys::signal(&handle, signal)
                && error.raw_os_error() != Some(libc::ESRCH)
            {
                return Err(error.into());
            }
        }
        Ok(())
    }
}

fn acknowledge(file: &fs::File) -> io::Result<()> {
    if file.read_at(&mut [0; 4096], 0)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn priority_watch(events: &Path) -> io::Result<sys::Registered> {
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(events)?;
    acknowledge(&file)?;
    sys::Registered::with_interest(file, Interest::PRIORITY)
}

fn watch(path: &Path) -> io::Result<Watch> {
    // Closing an inotify instance can wait for an fsnotify grace period
    // during every Delete. Prefer kernfs priority notifications directly.
    let events = path.join("memory.events");
    if let Ok(fd) = priority_watch(&events) {
        return Ok(Watch::Priority(fd));
    }
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(&fd, events, WatchFlags::MODIFY)?;
    Ok(Watch::Inotify(sys::Registered::new(fd.into())?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn unsupported_polling_falls_back_and_exit_still_checks_the_counter() {
        let dir = tempfile::tempdir().unwrap();
        let events = dir.path().join("memory.events");
        fs::write(&events, "oom_kill 0\n").unwrap();
        let mut group = Group::new(
            Cgroup {
                path: dir.path().to_owned(),
                private_pid: true,
                isolated_delete: false,
            },
            None,
        );
        // epoll rejects ordinary files, so the fallback is deterministic.
        assert!(matches!(group.changes, Some(Watch::Inotify(_))));
        assert!(!group.take_oom());
        fs::write(&events, "oom_kill 1\n").unwrap();
        timeout(Duration::from_secs(2), Group::changed(Some(&group)))
            .await
            .unwrap()
            .unwrap();
        assert!(group.take_oom());
        assert!(!group.take_oom());
        group.stop_watching();
        fs::write(&events, "oom_kill 2\n").unwrap();
        assert!(group.take_oom());
        assert!(!group.take_oom());
    }
}
