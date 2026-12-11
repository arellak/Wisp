//! The 8.3 short form of a path, such as `C:\Users\ALEXAN~1`, which Windows hands to programs
//! started through short paths and which ends up in their logs.

use std::path::{Path, PathBuf};

/// `None` when the volume keeps no short names or the path is already short.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn short_path(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    use windows::{Win32::Storage::FileSystem::GetShortPathNameW, core::HSTRING};

    let long = HSTRING::from(path);
    let needed = unsafe { GetShortPathNameW(&long, None) };
    if needed == 0 {
        return None;
    }
    let mut buffer = vec![0u16; usize::try_from(needed).ok()?];
    let written = usize::try_from(unsafe { GetShortPathNameW(&long, Some(&mut buffer)) }).ok()?;
    if written == 0 || written >= buffer.len() {
        return None;
    }
    buffer.truncate(written);
    let short = PathBuf::from(std::ffi::OsString::from_wide(&buffer));
    (short.as_os_str() != path.as_os_str()).then_some(short)
}

#[cfg(not(windows))]
pub fn short_path(_path: &Path) -> Option<PathBuf> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_missing_path_has_no_short_form() {
        assert_eq!(
            short_path(Path::new(r"C:\wisp-test-missing\no such dir")),
            None,
        );
    }

    #[test]
    fn a_short_form_names_the_same_directory() {
        let dir = tempfile::tempdir().unwrap();
        let long = dir.path().join("a rather long directory name");
        std::fs::create_dir(&long).unwrap();
        if let Some(short) = short_path(&long) {
            assert!(short.is_dir(), "{}", short.display());
            assert_ne!(short, long);
        }
    }
}
