//! Each overlay lives in a separate mount namespace. A dedicated thread can
//! prepare one in advance and exit. Only its namespace descriptor survives.
//! No changes propagate to the agent's threads or the original WSL namespace.
#![allow(unsafe_code)]

use std::{
    ffi::{CStr, CString},
    fs::File,
    io,
    os::fd::AsRawFd,
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr,
    thread::{self, JoinHandle},
};

use tokio::process::Command;

use super::cache::Job;

fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
}

fn check(status: libc::c_int) -> io::Result<()> {
    if status < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn mount(kind: &CStr, target: &CStr, flags: libc::c_ulong, options: &CStr) -> io::Result<()> {
    // SAFETY: all four strings are NUL-terminated and live throughout the syscall.
    check(unsafe {
        libc::mount(
            kind.as_ptr(),
            target.as_ptr(),
            kind.as_ptr(),
            flags,
            options.as_ptr().cast(),
        )
    })
}

struct Overlay {
    target: CString,
    scratch: CString,
    upper: CString,
    work: CString,
    data: CString,
}

impl Overlay {
    fn new(job: &Job) -> io::Result<Self> {
        let scratch = job.slot.path.join("scratch");
        let upper = scratch.join("upper");
        let work = scratch.join("work");
        let data = CString::new(format!(
            "lowerdir={},upperdir={},workdir={}",
            job.root.display(),
            upper.display(),
            work.display(),
        ))
        .map_err(io::Error::other)?;
        Ok(Self {
            target: cpath(&job.slot.path.join("rootfs"))?,
            scratch: cpath(&scratch)?,
            upper: cpath(&upper)?,
            work: cpath(&work)?,
            data,
        })
    }

    fn mount(&self) -> io::Result<()> {
        // SAFETY: strings are prepared before fork and remain valid throughout
        // these syscalls. This is used only on a fresh OS thread or in the
        // child before exec. Never mutate a mount until propagation is private.
        unsafe {
            check(libc::unshare(libc::CLONE_NEWNS))?;
            check(libc::mount(
                ptr::null(),
                c"/".as_ptr(),
                ptr::null(),
                libc::MS_PRIVATE | libc::MS_REC,
                ptr::null(),
            ))?;
            let flags = libc::MS_NOSUID | libc::MS_NODEV;
            mount(
                c"tmpfs",
                &self.scratch,
                flags,
                c"mode=0700,size=32m,nr_inodes=8192",
            )?;
            check(libc::mkdir(self.upper.as_ptr(), 0o755))?;
            check(libc::mkdir(self.work.as_ptr(), 0o700))?;
            mount(c"overlay", &self.target, flags, &self.data)
        }
    }
}

pub(super) struct Prepared {
    worker: Option<JoinHandle<io::Result<File>>>,
    namespace: Option<File>,
}

impl Prepared {
    pub fn start(job: &Job) -> io::Result<Self> {
        let overlay = Overlay::new(job)?;
        // Never unshare on a reusable thread from the async or blocking pool.
        let worker = thread::Builder::new()
            .name("wisp-prepare".into())
            .spawn(move || {
                overlay.mount()?;
                File::open("/proc/thread-self/ns/mnt")
            })?;
        Ok(Self {
            worker: Some(worker),
            namespace: None,
        })
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if let Some(worker) = self.worker.take() {
            let file = worker
                .join()
                .map_err(|_| io::Error::other("mount worker failed"))??;
            self.namespace = Some(file);
        }
        Ok(())
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        // Join before releasing either the lower lease or the mount points.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(super) fn configure(command: &mut Command, job: &Job) -> io::Result<()> {
    if let Some(prepared) = &job.slot.mounted {
        let ns = prepared
            .namespace
            .as_ref()
            .ok_or_else(|| io::Error::other("mount preparation incomplete"))?
            .try_clone()?;
        // SAFETY: the command holds the CLOEXEC descriptor until exec and
        // the child is single-threaded. This syscall cannot allocate or lock.
        unsafe {
            command.pre_exec(move || check(libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNS)));
        }
    } else {
        let overlay = Overlay::new(job)?;
        // SAFETY: the child performs only the syscalls described in mount().
        unsafe {
            command.pre_exec(move || overlay.mount());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::MetadataExt, sync::Arc};

    use super::*;
    use crate::linux::fast::cache::Slot;

    #[tokio::test]
    #[ignore = "requires root and overlayfs in a disposable fast WSL guest"]
    async fn a_finished_worker_leaves_only_a_single_use_namespace_descriptor() {
        let parent = fs::metadata("/proc/thread-self/ns/mnt").unwrap().ino();
        let temp = tempfile::tempdir().unwrap();
        let lower = Arc::new(temp.path().join("lower"));
        fs::create_dir(lower.as_path()).unwrap();
        fs::write(lower.join("source"), b"lower").unwrap();
        for warm in [true, false] {
            let mut job = Job {
                root: lower.clone(),
                slot: Slot::create(temp.path()).unwrap(),
            };
            if warm {
                let mut prepared = Prepared::start(&job).unwrap();
                prepared.finish().unwrap();
                let ready = prepared.namespace.as_ref().unwrap();
                assert_ne!(ready.metadata().unwrap().ino(), parent);
                job.slot.mounted = Some(prepared);
            }
            assert_eq!(
                fs::metadata("/proc/thread-self/ns/mnt").unwrap().ino(),
                parent,
            );
            let visible = job.slot.path.join("rootfs");
            assert!(!visible.join("source").exists());
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-ec",
                r#"
                cd "$1"
                test "$(cat source)" = lower
                test ! -e changed
                echo child >source
                echo child >changed
            "#,
                "fixture",
            ])
            .arg(&visible);
            configure(&mut cmd, &job).unwrap();
            assert!(cmd.status().await.unwrap().success());
            drop(cmd);
            assert_eq!(fs::read(lower.join("source")).unwrap(), b"lower");
            assert!(!lower.join("changed").exists());
            assert!(!visible.join("changed").exists());
            job.slot.discard().unwrap();
        }
    }
}
