mod anchor;
mod backend;
mod bundle;
pub mod cli;
mod detect;
mod disk;
mod distro_name;
mod error;
mod fast_disk;
mod host_paths;
mod lxss;
pub mod network;
mod output;
mod park;
mod relocation;
pub mod settings;
#[cfg(windows)]
mod win32;
#[cfg(not(windows))]
mod win32 {
    pub fn default_distribution() -> std::io::Result<Option<String>> {
        Ok(None)
    }

    pub fn default_version() -> Option<u32> {
        None
    }

    pub fn virtualization_available() -> Option<bool> {
        None
    }
}

pub use anchor::WslAnchor;
pub use backend::{AGENT_PROGRAM, BUNDLE_FILE, UPGRADE_EXTRACT, WslBackend, WslBackendConfig};
pub use bundle::read_release;
pub use detect::{
    MIN_WSL_VERSION, VersionReport, WslInfo, WslVersion, detect, parse_version_output,
};
pub use disk::{WslDisk, falls_back_to_direct};
pub use distro_name::{DistroName, ForeignDistro};
pub use error::{WslAction, WslError};
pub use fast_disk::verify_fast_disk_bundle;
pub use host_paths::{DEFAULT_DISTRO, InvalidMountRoot, MountRoot, SharedHostPaths, WslHostPaths};
pub use lxss::{base_path, default_distribution, ensure_managed, same_dir};
pub use output::{decode_output, error_code, parse_distro_list};
pub use relocation::{MoveError, disk_dir, install_dir, move_disk};
#[cfg(windows)]
pub use win32::{KillOnCloseJob, install_wsl, spawn_in_job};
