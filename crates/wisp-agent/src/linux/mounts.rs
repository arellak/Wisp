#![allow(unsafe_code)]

use std::{
    ffi::CString,
    fs, io,
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use crate::mounts::{PinFs, Touched};

pub struct DriveFs;

fn open_path(path: &str, directory: bool) -> io::Result<OwnedFd> {
    let path = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut flags = libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    if directory {
        flags |= libc::O_DIRECTORY;
    }
    // SAFETY: open_how is three integers, for which all zeroes is valid.
    let mut how: libc::open_how = unsafe { MaybeUninit::zeroed().assume_init() };
    how.flags = u64::try_from(flags).unwrap_or_default();
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: `path` is NUL-terminated, `how` is a valid open_how of the size passed, and the
    // returned descriptor is owned by nothing else.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            &raw const how,
            size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = i32::try_from(fd).map_err(|_| io::Error::other("descriptor out of range"))?;
    // SAFETY: openat2 just returned this descriptor and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat(fd: &OwnedFd) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is open and `stat` points to writable memory of the right type.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstat succeeded, so it filled the struct.
    Ok(unsafe { stat.assume_init() })
}

impl PinFs for DriveFs {
    type Handle = OwnedFd;

    fn pin(&self, dir: &str) -> io::Result<OwnedFd> {
        open_path(dir, true)
    }

    fn subdirs(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && let Some(name) = entry.file_name().to_str()
            {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    fn touch(&self, path: &str) -> io::Result<Touched> {
        let fd = open_path(path, false)?;
        let stat = fstat(&fd)?;
        let kind = match stat.st_mode & libc::S_IFMT {
            libc::S_IFREG => Touched::File,
            libc::S_IFDIR => Touched::Dir,
            _ => return Ok(Touched::Skipped),
        };
        // chmod through the O_PATH descriptor's magic link reaches exactly the opened inode.
        let link = CString::new(format!("/proc/self/fd/{}", fd.as_raw_fd()))
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: `link` is NUL-terminated; chmod has no other memory effects.
        if unsafe { libc::chmod(link.as_ptr(), stat.st_mode & 0o7777) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(kind)
    }
}
