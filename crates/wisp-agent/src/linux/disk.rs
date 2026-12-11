#![allow(unsafe_code)]

use std::{
    ffi::CString, fs::File, io, mem::MaybeUninit, os::fd::AsRawFd, os::unix::ffi::OsStrExt,
    path::Path, time::Instant,
};

use wisp_agent_proto::{FsUsage, TrimReport};

/// `_IOWR('X', 121, struct fstrim_range)` from `<linux/fs.h>`; the libc crate does not export it.
const FITRIM: u32 = 0xC018_5879;

#[repr(C)]
struct FstrimRange {
    start: u64,
    len: u64,
    minlen: u64,
}

/// Discards every free block of the filesystem holding `path`, like `fstrim`.
pub fn trim(path: &Path) -> io::Result<TrimReport> {
    let started = Instant::now();
    let dir = File::open(path)?;
    let mut range = FstrimRange {
        start: 0,
        len: u64::MAX,
        minlen: 0,
    };
    // SAFETY: FITRIM reads and writes one `struct fstrim_range`, which `range` is (repr(C),
    // three u64), and `dir` stays open for the call.
    let result = unsafe { libc::ioctl(dir.as_raw_fd(), FITRIM as libc::Ioctl, &raw mut range) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(TrimReport {
        path: path.display().to_string(),
        trimmed_bytes: range.len,
        elapsed: started.elapsed(),
    })
}

pub fn usage(path: &Path) -> io::Result<FsUsage> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut stat = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `path` is NUL-terminated and `stat` points to writable memory of the right type.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs(3) succeeded, so it filled the struct (and it started zeroed anyway).
    let stat = unsafe { stat.assume_init() };
    Ok(fs_usage(
        stat.f_blocks,
        stat.f_bfree,
        stat.f_bavail,
        stat.f_frsize,
    ))
}

/// `used` counts blocks reserved for root as free, like `df`.
fn fs_usage(blocks: u64, free: u64, available: u64, fragment: u64) -> FsUsage {
    FsUsage {
        total_bytes: blocks.saturating_mul(fragment),
        used_bytes: blocks.saturating_sub(free).saturating_mul(fragment),
        available_bytes: available.saturating_mul(fragment),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_is_in_bytes_like_df() {
        let usage = fs_usage(1000, 300, 250, 4096);
        assert_eq!(usage.total_bytes, 4_096_000);
        assert_eq!(usage.used_bytes, 700 * 4096);
        assert_eq!(usage.available_bytes, 250 * 4096);
    }

    #[test]
    fn statvfs_of_the_root_is_consistent() {
        let usage = usage(Path::new("/")).unwrap();
        assert!(usage.total_bytes >= usage.used_bytes);
        assert!(usage.total_bytes >= usage.available_bytes);
    }
}
