use std::path::{Path, PathBuf};

use tracing::{info, warn};
use wisp_core::disk::{HostDrive, VhdxUsage};

use super::{DistroName, WslError, cli, lxss};
use crate::disk::{self as host_disk, DiskControl, DiskError, SparseOutcome};

const SHARING_VIOLATION: &str = "ERROR_SHARING_VIOLATION";
const SPARSE_REFUSED: &str = "ERROR_VIRTUAL_DISK_LIMITATION";
const INVALID_ARGUMENT: &str = "E_INVALIDARG";
const DEFAULT_VHD_FILE: &str = "ext4.vhdx";

/// `wsl --manage --set-sparse` needs the VHDX detached, and WSL only detaches it when the whole
/// VM shuts down, about a minute after the last distro stopped (GH-40). Setting the flag on the
/// file directly needs no exclusive access.
pub fn falls_back_to_direct(error: &WslError) -> bool {
    error.has_code(SHARING_VIOLATION)
}

fn compact_error(error: WslError) -> DiskError {
    if error.has_code(SPARSE_REFUSED) {
        DiskError::CompactSparse
    } else if error.has_code(INVALID_ARGUMENT) {
        DiskError::CompactUnsupported
    } else {
        DiskError::Wsl(error)
    }
}

/// The nearest existing directory, since free space can only be asked for one.
fn existing_ancestor(path: &Path) -> &Path {
    path.ancestors().find(|dir| dir.is_dir()).unwrap_or(path)
}

/// The `wisp` distro's `ext4.vhdx`.
#[derive(Debug, Clone)]
pub struct WslDisk {
    distro: DistroName,
    install_dir: PathBuf,
}

impl WslDisk {
    pub fn new(distro: DistroName, install_dir: PathBuf) -> Self {
        Self {
            distro,
            install_dir,
        }
    }

    /// Only the disk of a distro stored in `install_dir`, so a foreign one is never touched.
    pub fn path(&self) -> Result<Option<PathBuf>, DiskError> {
        if lxss::base_path(&self.distro)?.is_none() {
            return Ok(None);
        }
        lxss::ensure_managed(&self.distro, &self.install_dir)?;
        let file =
            lxss::vhd_file_name(&self.distro)?.unwrap_or_else(|| DEFAULT_VHD_FILE.to_owned());
        Ok(Some(self.install_dir.join(file)))
    }

    fn installed_path(&self) -> Result<PathBuf, DiskError> {
        self.path()?
            .ok_or_else(|| DiskError::NotInstalled(self.distro.to_string()))
    }
}

impl DiskControl for WslDisk {
    fn vhdx(&self) -> Result<Option<VhdxUsage>, DiskError> {
        let Some(path) = self.path()? else {
            return Ok(None);
        };
        let allocation = host_disk::file_allocation(&path).map_err(|source| DiskError::Io {
            action: "measure",
            path: path.clone(),
            source,
        })?;
        Ok(Some(VhdxUsage {
            path,
            logical_bytes: allocation.logical_bytes,
            allocated_bytes: allocation.allocated_bytes,
            sparse: allocation.sparse,
        }))
    }

    fn host_drive(&self) -> Result<HostDrive, DiskError> {
        let dir = existing_ancestor(&self.install_dir);
        let space = host_disk::drive_space(dir).map_err(|source| DiskError::Io {
            action: "read the free space of",
            path: dir.to_path_buf(),
            source,
        })?;
        Ok(HostDrive {
            path: dir.ancestors().last().unwrap_or(dir).to_path_buf(),
            free_bytes: space.free_bytes,
            total_bytes: space.total_bytes,
        })
    }

    async fn ensure_sparse(&self) -> Result<SparseOutcome, DiskError> {
        let path = self.installed_path()?;
        let measured = |path: &Path| {
            host_disk::file_allocation(path).map_err(|source| DiskError::Io {
                action: "measure",
                path: path.to_path_buf(),
                source,
            })
        };
        if measured(&path)?.sparse {
            return Ok(SparseOutcome::AlreadySparse);
        }
        let outcome = match cli::set_sparse(&self.distro).await {
            Ok(()) => SparseOutcome::SetByWsl,
            Err(e) if falls_back_to_direct(&e) => {
                info!(
                    distro = %self.distro,
                    "the WSL VM still holds the disk; marking the VHDX sparse directly",
                );
                host_disk::mark_sparse(&path).map_err(|source| DiskError::Io {
                    action: "mark sparse",
                    path: path.clone(),
                    source,
                })?;
                SparseOutcome::SetDirectly
            }
            Err(e) => return Err(e.into()),
        };
        if !measured(&path)?.sparse {
            warn!(path = %path.display(), "the VHDX is still not sparse");
        }
        Ok(outcome)
    }

    /// `wsl --manage --compact` only takes disks that are not sparse, and it detaches the disk
    /// from the VM, so sparse mode can then be set the supported way.
    async fn compact(&self) -> Result<SparseOutcome, DiskError> {
        self.installed_path()?;
        cli::compact(&self.distro).await.map_err(compact_error)?;
        self.ensure_sparse().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(text: &str) -> WslError {
        WslError::from_output(
            super::super::WslAction::SetSparse,
            Some(&DistroName::new("wisp-test-disk").unwrap()),
            "exit code: 4294967295".to_owned(),
            text,
        )
    }

    /// Captured from WSL 3.0.5 right after `wsl --import` and after `wsl --terminate` while
    /// another distro kept the VM running.
    const SHARING: &str = "The operation could not be completed because the VHD is currently in use. To force WSL to stop use: wsl.exe --shutdown\r\nError code: Wsl/Service/ERROR_SHARING_VIOLATION\r\n";
    /// Captured from WSL 3.0.5: `wsl --manage <distro> --compact` on a sparse disk.
    const SPARSE: &str = "The requested operation could not be completed due to a virtual disk system limitation.  Virtual hard disk files must be uncompressed and unencrypted and must not be sparse. \r\nError code: Wsl/Service/ERROR_VIRTUAL_DISK_LIMITATION\r\n";

    #[test]
    fn a_sharing_violation_falls_back_to_the_direct_flag() {
        assert!(falls_back_to_direct(&failed(SHARING)));
    }

    #[test]
    fn other_failures_do_not_fall_back() {
        assert!(!falls_back_to_direct(&failed(
            "There is no distribution with the supplied name.\r\nError code: Wsl/Service/WSL_E_DISTRO_NOT_FOUND\r\n",
        )));
        assert!(!falls_back_to_direct(&failed(
            "Catastrophic failure\r\nError code: Wsl/Service/E_UNEXPECTED\r\n",
        )));
    }

    #[test]
    fn compact_errors_are_typed() {
        assert!(matches!(
            compact_error(failed(SPARSE)),
            DiskError::CompactSparse,
        ));
        let old = compact_error(failed(
            "Invalid command line argument: --compact\r\nError code: Wsl/E_INVALIDARG\r\n",
        ));
        assert!(matches!(old, DiskError::CompactUnsupported));
        assert!(old.to_string().contains("Optimize-VHD"));
        assert!(matches!(compact_error(failed(SHARING)), DiskError::Wsl(_),));
    }

    #[test]
    fn free_space_is_read_from_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("Wisp").join("distro");
        assert_eq!(existing_ancestor(&missing), dir.path());
        assert_eq!(existing_ancestor(dir.path()), dir.path());
    }

    #[cfg(windows)]
    #[test]
    fn an_unregistered_distro_has_no_disk() {
        let dir = tempfile::tempdir().unwrap();
        let disk = WslDisk::new(
            DistroName::new("wisp-test-disk-never-registered").unwrap(),
            dir.path().to_path_buf(),
        );
        assert!(disk.vhdx().unwrap().is_none());
        assert!(disk.host_drive().unwrap().total_bytes > 0);
    }
}
