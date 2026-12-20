#![allow(unsafe_code)]

//! The only native boundaries are the bundled libnftables ABI and a
//! single-threaded fork after the batch has finished.

use std::{
    ffi::{c_char, c_int, c_void},
    fs::{self, File},
    io::{self, PipeWriter},
    os::fd::{AsRawFd, RawFd},
    process::ExitCode,
    ptr::{self, NonNull},
};

use libloading::Library;

pub(super) fn root_parent() -> Option<u32> {
    // SAFETY: These calls take no pointers and query this process only.
    let (uid, euid, parent) = unsafe { (libc::getuid(), libc::geteuid(), libc::getppid()) };
    (uid == 0 && euid == 0 && parent > 1).then_some(parent as u32)
}

/// None permits exec of the real nft only while stdin is still untouched.
pub(super) fn submit() -> Option<ExitCode> {
    type New = unsafe extern "C" fn(u32) -> *mut c_void;
    type SetFlags = unsafe extern "C" fn(*mut c_void, u32);
    type Run = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
    type Free = unsafe extern "C" fn(*mut c_void);

    // SAFETY: This is the library shipped with the Fast distro's own nft.
    // Resolve every symbol with its libnftables.h signature before creating
    // the context. The library stays loaded through the final free.
    let lib = unsafe { Library::new("/usr/lib/libnftables.so.1").ok()? };
    let (new, set_flags, run, free) = unsafe {
        (
            lib.get::<New>(b"nft_ctx_new\0").ok()?,
            lib.get::<SetFlags>(b"nft_ctx_output_set_flags\0").ok()?,
            lib.get::<Run>(b"nft_run_cmd_from_filename\0").ok()?,
            lib.get::<Free>(b"nft_ctx_free\0").ok()?,
        )
    };
    let can_defer = only_stdio();
    // SAFETY: Default flags, one live context and a static NUL-terminated
    // filename. The library reads fd 0 and owns the entire batch and ACKs.
    let ctx = NonNull::new(unsafe { new(0) })?;
    let (status, flushed) = unsafe {
        set_flags(ctx.as_ptr(), 0);
        let status = run(ctx.as_ptr(), c"-".as_ptr());
        (status, libc::fflush(ptr::null_mut()))
    };

    // There is no fallback past submission. Never issue the batch twice.
    let success = status == 0 && flushed == 0;
    let hold = if success && can_defer {
        hold_socket()
    } else {
        None
    };
    // SAFETY: The only owner of the context frees it exactly once.
    unsafe { free(ctx.as_ptr()) };
    drop(hold);
    Some(if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn only_stdio() -> bool {
    // Three verified pipes and the directory iterator itself. An inherited
    // descriptor must never be mistaken for the library's new socket.
    let Ok(mut fds) = fs::read_dir("/proc/self/fd") else {
        return false;
    };
    (0..4).all(|_| matches!(fds.next(), Some(Ok(_)))) && fds.next().is_none()
}

fn socket_option(fd: RawFd, option: c_int, expected: c_int) -> bool {
    let mut value: c_int = 0;
    let size = size_of::<c_int>() as libc::socklen_t;
    let mut len = size;
    // SAFETY: Both supported SOL_SOCKET options return one int. The output
    // buffer and its length stay valid for the duration of the call.
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &mut len,
        )
    };
    result == 0 && len == size && value == expected
}

fn hold_socket() -> Option<(File, PipeWriter)> {
    // The pinned library opens its netfilter socket at the first free fd.
    // When the layout differs, let nft_ctx_free close it synchronously.
    let socket = 3;
    if !socket_option(socket, libc::SO_DOMAIN, libc::AF_NETLINK)
        || !socket_option(socket, libc::SO_PROTOCOL, libc::NETLINK_NETFILTER)
    {
        return None;
    }

    // The lock belongs to the open file description shared across fork.
    // A concurrent batch never waits for a slot or spawns a second holder.
    let guard = File::open("/proc/self/exe").ok()?;
    guard.try_lock().ok()?;
    let (reader, writer) = io::pipe().ok()?;
    let (read_fd, write_fd) = (reader.as_raw_fd(), writer.as_raw_fd());
    // SAFETY: This helper has one thread. The child never returns into Rust
    // cleanup or libnftables. It uses only async-signal-safe calls.
    match unsafe { libc::fork() } {
        -1 => None,
        0 => close_after_parent(socket, read_fd, write_fd),
        _ => Some((guard, writer)),
    }
}

fn close_after_parent(socket: RawFd, reader: RawFd, writer: RawFd) -> ! {
    // A netfilter socket's last close can wait for kernel reclamation of
    // old rules. Wait for EOF so that this process owns only the last close.
    // SAFETY: These are the child's inherited copies. The parent never writes
    // data. The lock remains held until _exit, after close has completed.
    unsafe {
        libc::close(0);
        libc::close(1);
        libc::close(2);
        libc::close(writer);
        let mut byte = 0u8;
        while libc::read(reader, (&raw mut byte).cast(), 1) < 0
            && *libc::__errno_location() == libc::EINTR
        {}
        libc::close(socket);
        libc::_exit(0);
    }
}
