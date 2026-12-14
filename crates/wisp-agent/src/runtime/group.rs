//! Operations confined to the validated leaf of one Wisp task.

use std::{
    fs, future, io,
    path::{Path, PathBuf},
};

use rustix::{
    fs::inotify::{self, CreateFlags, WatchFlags},
    process::{self, Pid, PidfdFlags},
};
use tokio::io::Interest;

use super::{rpc::Result, stats, sys};

pub struct Group {
    pub path: PathBuf,
    changes: Option<sys::Registered>,
    oom_kills: u64,
}

impl Group {
    pub fn new(path: PathBuf) -> Self {
        // Some older kernels lack notifications on memory.events. Always
        // check the counter again at exit so fast OOM kills are not missed.
        let changes = watch(&path).ok();
        Self {
            path,
            changes,
            oom_kills: 0,
        }
    }

    pub async fn changed(group: Option<&Self>) -> io::Result<()> {
        let Some(changes) = group.and_then(|group| group.changes.as_ref()) else {
            return future::pending().await;
        };
        let mut buffer = [0; 4096];
        changes
            .async_io(Interest::READABLE, |fd| {
                rustix::io::read(fd, &mut buffer[..]).map_err(io::Error::from)
            })
            .await?;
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
        if signal == libc::SIGKILL as u32 {
            match fs::write(self.path.join("cgroup.kill"), "1") {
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
        for pid in stats::pids(&self.path)? {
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
            if current
                .as_deref()
                .is_some_and(|path| Path::new(path).starts_with(&group))
                && let Err(error) = sys::signal(&handle, signal)
                && error.raw_os_error() != Some(libc::ESRCH)
            {
                return Err(error.into());
            }
        }
        Ok(())
    }
}

fn watch(path: &Path) -> io::Result<sys::Registered> {
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(&fd, path.join("memory.events"), WatchFlags::MODIFY)?;
    sys::Registered::new(fd.into())
}
