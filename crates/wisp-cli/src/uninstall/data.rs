use std::{
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
};

use wisp_core::Paths;

/// What the MSI installs next to Wisp's data; the MSI removes these itself.
const INSTALL_FILES: [&str; 3] = ["LICENSE.txt", "NOTICE.txt", "THIRD_PARTY_NOTICES.md"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataRemoval {
    pub removed: Vec<PathBuf>,
    /// The installed program files, which the installer owns.
    pub kept: Vec<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
#[error("cannot delete {}", list(.failed))]
pub struct DataError {
    pub failed: Vec<(PathBuf, io::Error)>,
}

fn list(failed: &[(PathBuf, io::Error)]) -> String {
    failed
        .iter()
        .map(|(path, error)| format!("{} ({error})", path.display()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The entries of the data directory that belong to the installed programs: the folder that
/// holds the running `wisp.exe` and `bin`, with the license texts beside them.
fn install_entries(paths: &Paths) -> Vec<OsString> {
    let mut names = Vec::new();
    if let Ok(relative) = paths.resources_dir.strip_prefix(&paths.data_dir)
        && let Some(Component::Normal(first)) = relative.components().next()
    {
        names.push(first.to_os_string());
    }
    if paths.bin_dir().is_dir() {
        names.push(OsString::from("bin"));
    }
    if !names.is_empty() {
        names.extend(INSTALL_FILES.map(OsString::from));
    }
    names
}

fn remove_entry(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Deletes Wisp's data directory and settings directory, except the installed program files.
/// Every entry is tried; the failures are returned together.
pub fn remove(paths: &Paths) -> Result<DataRemoval, DataError> {
    let mut removal = DataRemoval::default();
    let mut failed = Vec::new();
    if paths.resources_dir == paths.data_dir {
        removal.kept.push(paths.data_dir.clone());
    } else {
        let keep = install_entries(paths);
        match fs::read_dir(&paths.data_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            failed.push((paths.data_dir.clone(), error));
                            continue;
                        }
                    };
                    let path = entry.path();
                    if keep.contains(&entry.file_name()) {
                        removal.kept.push(path);
                        continue;
                    }
                    match remove_entry(&path) {
                        Ok(()) => removal.removed.push(path),
                        Err(error) => failed.push((path, error)),
                    }
                }
                if removal.kept.is_empty() && failed.is_empty() {
                    fs::remove_dir(&paths.data_dir).ok();
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => failed.push((paths.data_dir.clone(), error)),
        }
    }
    if paths.config_dir != paths.data_dir {
        match fs::remove_dir_all(&paths.config_dir) {
            Ok(()) => removal.removed.push(paths.config_dir.clone()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => failed.push((paths.config_dir.clone(), error)),
        }
    }
    if failed.is_empty() {
        Ok(removal)
    } else {
        Err(DataError { failed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"x").unwrap();
    }

    /// `%LOCALAPPDATA%\Wisp` after an MSI install that ran: programs in `bin`, license texts,
    /// and the data wispd wrote.
    fn msi_layout() -> (tempfile::TempDir, Paths) {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("Local").join("Wisp");
        let paths = Paths {
            config_dir: root.path().join("Roaming").join("Wisp"),
            resources_dir: data.join("bin"),
            data_dir: data.clone(),
        };
        touch(&data.join("bin").join("wisp.exe"));
        touch(
            &data
                .join("bin")
                .join("cli-plugins")
                .join("docker-compose.exe"),
        );
        touch(&data.join("LICENSE.txt"));
        touch(&data.join("NOTICE.txt"));
        touch(&paths.distro_dir().join("ext4.vhdx"));
        touch(&paths.logs_dir().join("wispd.log"));
        touch(&paths.state_dir().join("cli-plugins.json"));
        touch(&paths.config_file());
        (root, paths)
    }

    #[test]
    fn deletes_the_data_and_settings_but_not_the_installed_programs() {
        let (_root, paths) = msi_layout();
        let removal = remove(&paths).unwrap();
        assert!(!paths.distro_dir().exists());
        assert!(!paths.logs_dir().exists());
        assert!(!paths.state_dir().exists());
        assert!(!paths.config_dir.exists());
        assert!(paths.resources_dir.join("wisp.exe").is_file());
        assert!(paths.data_dir.join("LICENSE.txt").is_file());
        assert_eq!(removal.removed.len(), 4);
        assert_eq!(removal.kept.len(), 3);
    }

    #[test]
    fn a_data_dir_without_an_install_goes_entirely() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path().join("home"), root.path().join("target"));
        touch(&paths.logs_dir().join("wispd.log"));
        touch(&paths.data_dir.join("LICENSE.txt"));
        touch(&paths.config_file());
        let removal = remove(&paths).unwrap();
        assert!(removal.kept.is_empty());
        assert!(!paths.data_dir.exists());
        assert!(!paths.config_dir.exists());
        assert!(root.path().join("home").is_dir());
    }

    #[test]
    fn missing_directories_are_nothing_to_do() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path().join("home"), root.path().join("target"));
        assert_eq!(remove(&paths).unwrap(), DataRemoval::default());
    }

    #[test]
    fn programs_in_the_data_dir_itself_keep_it() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("Wisp");
        touch(&data.join("wisp.exe"));
        let paths = Paths {
            config_dir: root.path().join("config"),
            resources_dir: data.clone(),
            data_dir: data.clone(),
        };
        let removal = remove(&paths).unwrap();
        assert_eq!(removal.kept, std::slice::from_ref(&data));
        assert!(data.join("wisp.exe").is_file());
    }
}
