//! Whether WSL mounts a Windows drive under its automount root. WSL mounts local drives only;
//! a bind mount from any other drive letter would land in the distro's own disk.

use crate::host_path::DriveLetter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveState {
    Local,
    Network,
    Missing,
}

pub type DriveProbe = fn(DriveLetter) -> DriveState;

/// A junction can redirect a local path to another volume or a network location.
pub fn redirected(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

#[cfg(windows)]
#[allow(unsafe_code)]
pub fn drive_state(letter: DriveLetter) -> DriveState {
    use windows::{
        Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives},
        core::HSTRING,
    };

    const DRIVE_REMOTE: u32 = 4;
    let index = u32::from(letter.lower()) - u32::from('a');
    if unsafe { GetLogicalDrives() } & (1 << index) == 0 {
        return DriveState::Missing;
    }
    let root = HSTRING::from(format!("{}\\", letter));
    match unsafe { GetDriveTypeW(&root) } {
        DRIVE_REMOTE => DriveState::Network,
        _ => DriveState::Local,
    }
}

#[cfg(not(windows))]
pub fn drive_state(_letter: DriveLetter) -> DriveState {
    DriveState::Local
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn the_system_drive_is_local() {
        let system = std::env::var("SystemDrive").unwrap();
        let letter = DriveLetter::new(system.chars().next().unwrap()).unwrap();
        assert_eq!(drive_state(letter), DriveState::Local);
    }

    #[test]
    fn an_unassigned_letter_is_missing() {
        let used = existing_drives();
        let free = ('a'..='z')
            .rev()
            .find(|c| used & (1 << (u32::from(*c) - u32::from('a'))) == 0);
        if let Some(free) = free {
            let letter = DriveLetter::new(free).unwrap();
            assert_eq!(drive_state(letter), DriveState::Missing);
        }
    }

    fn existing_drives() -> u32 {
        ('a'..='z')
            .filter(|c| std::path::Path::new(&format!("{c}:\\")).exists())
            .fold(0, |mask, c| mask | (1 << (u32::from(c) - u32::from('a'))))
    }
}
