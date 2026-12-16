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

/// Open a regular input without following a final Windows reparse point.
/// The caller checks the parent directories before opening the input.
pub fn open_regular(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    open_input(path, false)
}

/// Keep each ancestor open while reading local inputs. On Windows this denies
/// renaming a checked directory and substituting a junction in its place.
pub fn open_directory(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    open_input(path, true)
}

fn open_input(path: &std::path::Path, directory: bool) -> std::io::Result<std::fs::File> {
    let check = |metadata: &std::fs::Metadata| {
        let expected = if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        };
        if expected && !redirected(metadata) {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unexpected input type or redirection",
            ))
        }
    };
    check(&path.symlink_metadata()?)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
        if directory {
            flags |= FILE_FLAG_BACKUP_SEMANTICS;
        }
        options.custom_flags(flags.0).share_mode(FILE_SHARE_READ.0);
    }
    let file = options.open(path)?;
    check(&file.metadata()?)?;
    Ok(file)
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
    fn checked_input_handles_prevent_replacement_until_the_snapshot_finishes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("context");
        let moved = temp.path().join("moved");
        std::fs::create_dir(&root).unwrap();
        let directory = open_directory(&root).unwrap();
        assert!(std::fs::rename(&root, &moved).is_err());
        let path = root.join("payload");
        std::fs::write(&path, "original").unwrap();
        let input = open_regular(&path).unwrap();
        assert!(std::fs::write(&path, "replacement").is_err());
        assert!(std::fs::remove_file(&path).is_err());
        drop(input);
        std::fs::write(&path, "replacement").unwrap();
        drop(directory);
        std::fs::rename(&root, &moved).unwrap();
    }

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
