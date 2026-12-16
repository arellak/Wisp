#![allow(unsafe_code)]

//! Linux handle ownership, signal delivery and mount namespace boundaries.

use std::{
    fs::File,
    io,
    ops::Deref,
    os::fd::{AsRawFd, OwnedFd},
};

use rustix::{
    mount::{self, MountPropagationFlags},
    thread::{self, UnshareFlags},
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    process::Command,
};

pub struct Registered(AsyncFd<File>);

impl Registered {
    pub fn new(file: File) -> io::Result<Self> {
        Self::with_interest(file, Interest::READABLE | Interest::WRITABLE)
    }

    pub fn with_interest(file: File, interest: Interest) -> io::Result<Self> {
        // SAFETY: File owns an open descriptor. Only shared access is
        // exposed so the descriptor cannot be swapped while registered.
        Ok(Self(unsafe {
            AsyncFd::register_with_interest(file, interest)?
        }))
    }
}

impl Deref for Registered {
    type Target = AsyncFd<File>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub fn signal(fd: &OwnedFd, signal: u32) -> io::Result<()> {
    // SAFETY: fd is borrowed during the call. A null siginfo and zero flags
    // request the kernel's default signal information, including for signal 0.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn private_mounts() -> io::Result<()> {
    // SAFETY: only the mount namespace changes, never the descriptor table.
    // Called on the task thread before starting any OCI processes.
    unsafe { thread::unshare_unsafe(UnshareFlags::NEWNS) }?;
    mount::mount_change(
        "/",
        MountPropagationFlags::REC | MountPropagationFlags::PRIVATE,
    )?;
    Ok(())
}

/// Only the hook-free delete helper sees this empty subtree. The supervisor
/// keeps the original cgroup visible and pinned for the final rmdir.
pub(super) fn isolate_crun_delete(command: &mut Command) {
    let target = c"/sys/fs/cgroup/wisp/containers";
    // SAFETY: the single-threaded child only issues Linux syscalls with
    // static arguments. Abort the exec unless both isolation steps succeed.
    unsafe {
        command.pre_exec(move || {
            if libc::unshare(libc::CLONE_NEWNS) != 0
                || libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_PRIVATE | libc::MS_REC,
                    std::ptr::null(),
                ) != 0
                || libc::mount(
                    c"tmpfs".as_ptr(),
                    target.as_ptr(),
                    c"tmpfs".as_ptr(),
                    libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                    c"mode=0500,size=4k,nr_inodes=1".as_ptr().cast(),
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires root and a running engine in a disposable Fast guest"]
    async fn only_the_delete_child_gets_an_empty_private_read_only_mount() {
        let parent = std::fs::read_link("/proc/thread-self/ns/mnt").unwrap();
        let path = "/sys/fs/cgroup/wisp/containers";
        assert!(std::path::Path::new(path).join("cgroup.events").exists());
        let mut command = Command::new("/bin/sh");
        command.args([
            "-ec",
            r#"
                test -z "$(ls -A "$1")"
                readlink /proc/self/ns/mnt
                cat /proc/self/mountinfo
            "#,
            "fixture",
            path,
        ]);
        isolate_crun_delete(&mut command);
        let output = command.output().await.unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let (namespace, mounts) = stdout.split_once('\n').unwrap();
        assert_ne!(std::path::Path::new(namespace), parent);
        let mount = mounts
            .lines()
            .find(|line| line.split_whitespace().nth(4) == Some(path))
            .unwrap();
        assert!(mount.contains(" - tmpfs "));
        let flags = mount.split_whitespace().nth(5).unwrap();
        for flag in ["ro", "nodev", "noexec", "nosuid"] {
            assert!(flags.split(',').any(|value| value == flag));
        }
        assert!(!mount.contains("shared:"));
        assert_eq!(
            std::fs::read_link("/proc/thread-self/ns/mnt").unwrap(),
            parent,
        );
        assert!(std::path::Path::new(path).join("cgroup.events").exists());
    }
}
