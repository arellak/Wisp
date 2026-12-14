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
use tokio::io::unix::AsyncFd;

pub struct Registered(AsyncFd<File>);

impl Registered {
    pub fn new(file: File) -> io::Result<Self> {
        // SAFETY: File owns an open descriptor. Only shared access is
        // exposed so the descriptor cannot be swapped while registered.
        Ok(Self(unsafe { AsyncFd::register(file)? }))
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
