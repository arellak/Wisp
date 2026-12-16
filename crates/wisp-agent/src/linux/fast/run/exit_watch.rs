//! Optional early bridge teardown. Observe only the init process reported by
//! crun and the cgroup pinned for this launch. Never signal a PID, consume its
//! wait status or infer exit from a closed pipe.

use std::{
    fs::{self, File},
    future::pending,
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    time::Duration,
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    process::{self, Pid, PidfdFlags},
};
use tokio::{io::Interest, time::sleep};

use crate::runtime::{Registered, Reservation};

pub(super) struct ExitWatch {
    pub(super) work: PathBuf,
    pub(super) events: File,
}

impl ExitWatch {
    pub(super) fn new(work: &Path, reservation: &Reservation) -> io::Result<Self> {
        Ok(Self {
            work: work.to_owned(),
            events: reservation.events()?,
        })
    }

    pub(super) async fn wait(mut self) {
        // Any ambiguous observation falls back to the foreground crun wait.
        // The caller cancels this future as soon as normal cleanup finishes.
        if !matches!(self.retired().await, Ok(true)) {
            pending::<()>().await;
        }
    }

    async fn retired(&mut self) -> io::Result<bool> {
        let pid = init_pid(&self.work).await?;
        match process::pidfd_open(pid, PidfdFlags::empty()) {
            Ok(fd) => {
                let handle = Registered::with_interest(fd.into(), Interest::READABLE)?;
                let _exit = handle.readable().await?;
                if !exited(handle.get_ref())? {
                    return Ok(false);
                }
            }
            // Very short commands may already have been reaped by crun.
            Err(rustix::io::Errno::SRCH) => {}
            Err(error) => return Err(error.into()),
        }
        // On exit the kernel may still be removing descendants. The pinned
        // file can only refer to the original leaf, even if its name changes.
        for attempt in 0..3 {
            if attempt != 0 {
                sleep(Duration::from_millis(1)).await;
                self.events.rewind()?;
            }
            let mut events = String::new();
            self.events.read_to_string(&mut events)?;
            if empty(&events) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn exited(handle: &File) -> io::Result<bool> {
    // Reactor readiness is a hint. Require the kernel's actual exit event
    // without waiting for or consuming a status owned by crun.
    let mut fds = [PollFd::new(handle, PollFlags::IN)];
    let count = poll(&mut fds, Some(&Timespec::default()))?;
    let flags = fds[0].revents();
    Ok(count == 1
        && flags.contains(PollFlags::IN)
        && !flags.intersects(PollFlags::ERR | PollFlags::NVAL))
}

fn empty(events: &str) -> bool {
    let mut entries = events.lines().filter_map(|s| s.strip_prefix("populated "));
    matches!((entries.next(), entries.next()), (Some("0"), None))
}

async fn init_pid(work: &Path) -> io::Result<Pid> {
    let path = work.join("init.pid");
    // An inotify instance per launch adds an fsnotify grace period to
    // cleanup. Look only during startup, then rely on the foreground wait.
    for _ in 0..24 {
        match fs::read_to_string(&path) {
            Ok(contents) => {
                return contents
                    .trim()
                    .parse::<i32>()
                    .ok()
                    .filter(|&raw| raw > 1)
                    .and_then(Pid::from_raw)
                    .ok_or_else(|| io::Error::other("invalid task init PID"));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                sleep(Duration::from_millis(1)).await
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

#[cfg(test)]
mod tests {
    use std::{io::Write, process::Command};

    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn pid_publication_can_precede_or_follow_the_first_check() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("init.pid");
        let pid = std::process::id();
        let publish = async {
            tokio::task::yield_now().await;
            fs::write(&file, pid.to_string()).unwrap();
        };
        let (parsed, ()) = tokio::join!(
            timeout(Duration::from_secs(2), init_pid(dir.path())),
            publish,
        );
        assert_eq!(parsed.unwrap().unwrap().as_raw_nonzero().get(), pid as i32);
        assert!(init_pid(dir.path()).await.is_ok());
        fs::write(file, "1").unwrap();
        assert!(init_pid(dir.path()).await.is_err());
    }

    #[tokio::test]
    async fn readiness_requires_kernel_exit_without_consuming_the_wait_status() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read token; exit 23"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = Pid::from_raw(child.id() as i32).unwrap();
        let fd: File = process::pidfd_open(pid, PidfdFlags::empty())
            .unwrap()
            .into();
        assert!(!exited(&fd).unwrap());
        drop(child.stdin.take());
        timeout(Duration::from_secs(2), async {
            while !exited(&fd).unwrap() {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(23));
    }

    #[tokio::test]
    async fn exit_alone_is_insufficient_without_a_verified_empty_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 23"])
            .spawn()
            .unwrap();
        fs::write(dir.path().join("init.pid"), child.id().to_string()).unwrap();
        for (contents, expected) in [
            ("populated 1\nfrozen 0\n", false),
            ("populated 0\npopulated 1\n", false),
            ("frozen 0\n", false),
            ("populated 0\nfrozen 0\n", true),
        ] {
            let mut events = tempfile::tempfile().unwrap();
            events.write_all(contents.as_bytes()).unwrap();
            events.rewind().unwrap();
            let mut watcher = ExitWatch {
                work: dir.path().to_owned(),
                events,
            };
            let result = timeout(Duration::from_secs(2), watcher.retired())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result, expected);
        }
        assert_eq!(child.wait().unwrap().code(), Some(23));
    }
}
