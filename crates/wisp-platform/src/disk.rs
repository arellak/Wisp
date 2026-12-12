//! The engine's virtual disk on the host (GH-40): its file, the drive it is on, sparse mode
//! and compaction.

#[cfg(not(windows))]
use std::io;
use std::{
    future::Future,
    path::{Path, PathBuf},
};

use wisp_core::{
    ErrorCode, HasErrorCode,
    disk::{HostDrive, VhdxUsage},
};

use crate::wsl::WslError;

const HINT_ADMIN_COMPACT: &str = "Update WSL with `wsl --update`, or stop the engine and run `Optimize-VHD -Mode Full` (Hyper-V module) or `diskpart` → `compact vdisk` on the file as administrator.";

/// The engine's virtual disk on the host (ADR-007): how big it is, sparse mode and compaction.
pub trait DiskControl: Send + Sync + 'static {
    /// `None` when the engine is not installed.
    fn vhdx(&self) -> Result<Option<VhdxUsage>, DiskError>;

    fn host_drive(&self) -> Result<HostDrive, DiskError>;

    fn ensure_sparse(&self) -> impl Future<Output = Result<SparseOutcome, DiskError>> + Send;

    /// Shrinks a disk that is not sparse yet, then makes it sparse. The engine must be stopped.
    fn compact(&self) -> impl Future<Output = Result<SparseOutcome, DiskError>> + Send;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SparseOutcome {
    AlreadySparse,
    /// `wsl --manage --set-sparse true`.
    SetByWsl,
    /// The VM still held the disk, so `FSCTL_SET_SPARSE` was set on the file directly.
    SetDirectly,
}

#[derive(Debug, thiserror::Error)]
pub enum DiskError {
    #[error(transparent)]
    Wsl(#[from] WslError),
    #[error("the engine distro {0} is not installed")]
    NotInstalled(String),
    #[error("cannot {action} {}: {source}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("wsl.exe refuses to compact a sparse VHDX; trimming already returns its free space")]
    CompactSparse,
    #[error("this WSL cannot compact a distro disk. {HINT_ADMIN_COMPACT}")]
    CompactUnsupported,
}

impl HasErrorCode for DiskError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Wsl(e) => e.code(),
            Self::NotInstalled(_) => ErrorCode::DistroMissing,
            Self::Io { .. } => ErrorCode::Io,
            Self::CompactSparse => ErrorCode::Conflict,
            Self::CompactUnsupported => ErrorCode::NotImplemented,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileAllocation {
    pub logical_bytes: u64,
    /// Smaller than `logical_bytes` once the file is sparse and has holes.
    pub allocated_bytes: u64,
    pub sparse: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveSpace {
    /// Free for the current user, which honors quotas.
    pub free_bytes: u64,
    pub total_bytes: u64,
}

#[cfg(windows)]
pub use win32::{drive_space, file_allocation, mark_sparse};

/// Free bytes for the current user on the drive of `path`, or of its closest ancestor that
/// exists.
pub fn free_bytes(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|dir| dir.exists())?;
    drive_space(existing).ok().map(|space| space.free_bytes)
}

#[cfg(not(windows))]
pub fn file_allocation(path: &Path) -> io::Result<FileAllocation> {
    let logical_bytes = std::fs::metadata(path)?.len();
    Ok(FileAllocation {
        logical_bytes,
        allocated_bytes: logical_bytes,
        sparse: false,
    })
}

#[cfg(not(windows))]
pub fn mark_sparse(_path: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(windows))]
pub fn drive_space(_path: &Path) -> io::Result<DriveSpace> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32 {
    use std::{io, os::windows::fs::MetadataExt, path::Path};

    use windows::{
        Win32::{
            Foundation::{CloseHandle, GetLastError, HANDLE, NO_ERROR},
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_SPARSE_FILE, FILE_FLAGS_AND_ATTRIBUTES,
                FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
                FILE_WRITE_ATTRIBUTES, GetCompressedFileSizeW, GetDiskFreeSpaceExW,
                INVALID_FILE_SIZE, OPEN_EXISTING,
            },
            System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE},
        },
        core::HSTRING,
    };

    use super::{DriveSpace, FileAllocation};

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    pub fn file_allocation(path: &Path) -> io::Result<FileAllocation> {
        let metadata = std::fs::metadata(path)?;
        let name = HSTRING::from(path);
        let mut high = 0u32;
        let low = unsafe { GetCompressedFileSizeW(&name, Some(&raw mut high)) };
        if low == INVALID_FILE_SIZE {
            let error = unsafe { GetLastError() };
            if error != NO_ERROR {
                return Err(io::Error::from_raw_os_error(error.0.cast_signed()));
            }
        }
        Ok(FileAllocation {
            logical_bytes: metadata.len(),
            allocated_bytes: (u64::from(high) << 32) | u64::from(low),
            sparse: metadata.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE.0 != 0,
        })
    }

    /// `FSCTL_SET_SPARSE` through a handle that only asks for attribute access. Share modes do
    /// not cover attribute access, so this works while the WSL VM keeps the VHDX open, where
    /// `wsl --manage --set-sparse` fails with a sharing violation (GH-40).
    pub fn mark_sparse(path: &Path) -> io::Result<()> {
        let name = HSTRING::from(path);
        let handle = OwnedHandle(unsafe {
            CreateFileW(
                &name,
                FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }?);
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                handle.0,
                FSCTL_SET_SPARSE,
                None,
                0,
                None,
                0,
                Some(&raw mut returned),
                None,
            )
        }?;
        Ok(())
    }

    pub fn drive_space(path: &Path) -> io::Result<DriveSpace> {
        let name = HSTRING::from(path);
        let mut free_bytes = 0u64;
        let mut total_bytes = 0u64;
        unsafe {
            GetDiskFreeSpaceExW(
                &name,
                Some(&raw mut free_bytes),
                Some(&raw mut total_bytes),
                None,
            )
        }?;
        Ok(DriveSpace {
            free_bytes,
            total_bytes,
        })
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn a_marked_file_reports_sparse_and_keeps_its_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.vhdx");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&[7; 64 * 1024]).unwrap();
        let before = file_allocation(&path).unwrap();
        assert!(!before.sparse);
        assert_eq!(before.logical_bytes, 64 * 1024);
        assert!(before.allocated_bytes >= before.logical_bytes);

        mark_sparse(&path).unwrap();
        let after = file_allocation(&path).unwrap();
        assert!(after.sparse);
        assert_eq!(after.logical_bytes, before.logical_bytes);
        drop(file);
    }

    #[test]
    fn marking_works_while_another_handle_denies_sharing() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attached.vhdx");
        std::fs::write(&path, [1; 4096]).unwrap();
        let exclusive = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        mark_sparse(&path).unwrap();
        assert!(file_allocation(&path).unwrap().sparse);
        drop(exclusive);
    }

    #[test]
    fn the_temp_drive_has_space() {
        let dir = tempfile::tempdir().unwrap();
        let space = drive_space(dir.path()).unwrap();
        assert!(space.total_bytes > 0);
        assert!(space.free_bytes <= space.total_bytes);
    }
}
