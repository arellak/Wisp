use std::path::{Path, PathBuf};

use super::{DistroName, WslError};

/// Fails unless the registered distro's disk lives in `install_dir`, so a foreign distro that
/// happens to share the name is never upgraded or started.
pub fn ensure_managed(distro: &DistroName, install_dir: &Path) -> Result<(), WslError> {
    let found = base_path(distro)?;
    let install_dir =
        std::path::absolute(install_dir).unwrap_or_else(|_| install_dir.to_path_buf());
    match &found {
        Some(path) if same_dir(path, &install_dir) => Ok(()),
        _ => Err(WslError::NotManaged {
            distro: distro.clone(),
            found,
            expected: install_dir,
        }),
    }
}

/// Where WSL stores the registered distro (its Lxss `BasePath`), `None` when it is not registered.
#[cfg(windows)]
pub fn base_path(distro: &DistroName) -> Result<Option<PathBuf>, WslError> {
    super::win32::distro_base_path(distro.as_str())
        .map(|path| path.map(PathBuf::from))
        .map_err(|source| WslError::Registry {
            distro: distro.clone(),
            source,
        })
}

#[cfg(not(windows))]
pub fn base_path(_distro: &DistroName) -> Result<Option<PathBuf>, WslError> {
    Ok(None)
}

#[cfg(windows)]
pub fn vhd_file_name(distro: &DistroName) -> Result<Option<String>, WslError> {
    super::win32::distro_vhd_file_name(distro.as_str()).map_err(|source| WslError::Registry {
        distro: distro.clone(),
        source,
    })
}

#[cfg(not(windows))]
pub fn vhd_file_name(_distro: &DistroName) -> Result<Option<String>, WslError> {
    Ok(None)
}

/// The distro `wsl.exe` opens without `--distribution`; any distro, not only Wisp's.
pub fn default_distribution() -> std::io::Result<Option<String>> {
    super::win32::default_distribution()
}

/// Compares Windows directory paths the way the file system does: case-insensitive, with either
/// separator, without a trailing separator and without the `\\?\` prefix WSL sometimes stores.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    normalize(a) == normalize(b)
}

fn normalize(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let text = match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => text
            .strip_prefix(r"\\?\")
            .map_or(text.clone(), str::to_owned),
    };
    text.trim_end_matches('\\').to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_dir_ignores_case_prefix_and_separators() {
        let install = Path::new(r"C:\Users\me\AppData\Local\Wisp\distro");
        for stored in [
            r"C:\Users\me\AppData\Local\Wisp\distro",
            r"\\?\C:\Users\me\AppData\Local\Wisp\distro",
            r"c:\users\ME\appdata\local\wisp\distro\",
            "C:/Users/me/AppData/Local/Wisp/distro",
        ] {
            assert!(same_dir(Path::new(stored), install), "{stored}");
        }
        assert!(same_dir(
            Path::new(r"\\?\UNC\server\share\wisp"),
            Path::new(r"\\server\share\wisp"),
        ));
    }

    #[test]
    fn other_directories_differ() {
        let install = Path::new(r"C:\Users\me\AppData\Local\Wisp\distro");
        for stored in [
            r"C:\Users\me\AppData\Local\Wisp\distro2",
            r"C:\Users\me\AppData\Local\Docker\wsl\distro",
            r"D:\Users\me\AppData\Local\Wisp\distro",
        ] {
            assert!(!same_dir(Path::new(stored), install), "{stored}");
        }
    }

    #[test]
    fn not_managed_names_both_locations() {
        let err = WslError::NotManaged {
            distro: DistroName::new("wisp-test-foreign").unwrap(),
            found: Some(PathBuf::from(r"C:\elsewhere")),
            expected: PathBuf::from(r"C:\wisp\distro"),
        };
        let text = err.to_string();
        assert!(text.contains("not managed by Wisp"), "{text}");
        assert!(text.contains(r"C:\elsewhere") && text.contains(r"C:\wisp\distro"));
        assert_eq!(
            wisp_core::HasErrorCode::code(&err),
            wisp_core::ErrorCode::Conflict,
        );
    }
}
