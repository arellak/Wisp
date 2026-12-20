#![allow(unsafe_code)]

use std::{
    ffi::CString,
    fs, io,
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use rustix::process::{Resource, getrlimit};

use crate::mounts::{PinFs, Touched};

pub struct DriveFs {
    ceiling: usize,
}

// GH-311: The agent also owns both sockets of each relayed Docker connection.
// Check the allocated descriptor, not just the number of pins. Other users
// of the descriptor table can already occupy much of a small inherited limit.
fn pin_ceiling(soft: Option<u64>) -> usize {
    let limit = soft
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(usize::MAX);
    limit.saturating_sub((limit / 4).max(128))
}

impl DriveFs {
    pub fn new() -> Self {
        Self {
            ceiling: pin_ceiling(getrlimit(Resource::Nofile).current),
        }
    }
}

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
        let fd = open_path(dir, true)?;
        if usize::try_from(fd.as_raw_fd()).unwrap_or(usize::MAX) >= self.ceiling {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        Ok(fd)
    }

    fn exhausted(&self, error: &io::Error) -> bool {
        matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
    }

    fn pin_budget(&self) -> usize {
        self.ceiling.min(crate::mounts::MAX_PINNED)
    }

    fn subdirs(
        &self,
        _: &str,
        handle: &OwnedFd,
        cancelled: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(&str) -> bool,
    ) -> io::Result<()> {
        // Avoid resolving a long 9P path a second time and enumerating a
        // replacement if the directory was moved while it was being pinned.
        for entry in fs::read_dir(format!("/proc/self/fd/{}", handle.as_raw_fd()))? {
            if cancelled() {
                break;
            }
            let entry = entry?;
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) if self.exhausted(&e) => return Err(e),
                Err(_) => continue,
            };
            if kind.is_dir()
                && let Some(name) = entry.file_name().to_str()
                && !visit(name)
            {
                break;
            }
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limited_agent_keeps_descriptors_for_the_relay_and_stats() {
        assert_eq!(pin_ceiling(Some(10_240)), 7_680);
        assert_eq!(pin_ceiling(Some(256)), 128);
        assert_eq!(pin_ceiling(Some(64)), 0);
        assert!(pin_ceiling(None) > crate::mounts::MAX_PINNED);
        let fs = DriveFs { ceiling: 0 };
        assert!(fs.exhausted(&fs.pin("/tmp").unwrap_err()));
        for error in [libc::EMFILE, libc::ENFILE] {
            assert!(fs.exhausted(&io::Error::from_raw_os_error(error)));
        }
        assert!(!fs.exhausted(&io::ErrorKind::NotFound.into()));
    }

    #[test]
    fn enumeration_uses_the_same_directory_that_was_pinned() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(src.join("original")).unwrap();
        let fs = DriveFs::new();
        let path = src.to_str().unwrap();
        let fd = fs.pin(path).unwrap();
        fs::rename(&src, temp.path().join("moved")).unwrap();
        fs::create_dir_all(src.join("replacement")).unwrap();
        let mut entries = Vec::new();
        fs.subdirs(path, &fd, &|| false, &mut |name| {
            entries.push(name.to_owned());
            true
        })
        .unwrap();
        assert_eq!(entries, ["original"]);
    }
}
