use std::{
    env,
    path::{Path, PathBuf},
};

use crate::error::{ErrorCode, HasErrorCode};

pub const HOME_ENV: &str = "WISP_HOME";
pub const RESOURCES_ENV: &str = "WISP_RESOURCES";

/// Select the preformatted disk only for a matching, isolated Fast home.
pub fn fast_disk() -> bool {
    env::var_os("WISP_FAST_DISK").is_some_and(|s| s == "1")
}

/// Zero is the ordinary persistent Fast profile. Require an explicit size
/// from the owning shell before selecting the disposable engine store.
pub fn fast_ephemeral_mib() -> std::io::Result<u32> {
    let Some(value) = env::var_os("WISP_FAST_EPHEMERAL_MIB") else {
        return Ok(0);
    };
    value
        .to_str()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| n == 0 || (128..=65536).contains(&n))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected WISP_FAST_EPHEMERAL_MIB to be zero or 128–65536",
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub resources_dir: PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("cannot determine the {0} directory: environment variable {1} is not set")]
pub struct PathsError(&'static str, &'static str);

impl HasErrorCode for PathsError {
    fn code(&self) -> ErrorCode {
        ErrorCode::PathsUnavailable
    }
}

impl Paths {
    pub fn from_env() -> Result<Self, PathsError> {
        let resources_dir = match non_empty_env(RESOURCES_ENV) {
            Some(dir) => dir,
            None => env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from(".")),
        };
        if let Some(home) = non_empty_env(HOME_ENV) {
            return Ok(Self::under(home, resources_dir));
        }
        let (config_base, data_base) = platform_bases()?;
        Ok(Self {
            config_dir: config_base.join("Wisp"),
            data_dir: data_base.join("Wisp"),
            resources_dir,
        })
    }

    pub fn under(home: PathBuf, resources_dir: PathBuf) -> Self {
        Self {
            config_dir: home.join("config"),
            data_dir: home.join("data"),
            resources_dir,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Validate the profile before a daemon creates directories, resolves a
    /// disk location or starts WSL. Copying an old profile must not grant a
    /// second home control of the same distro.
    pub fn fast_home(&self, distro: &str, egress: bool) -> std::io::Result<&Path> {
        self.checked_fast_home(distro, egress, fast_ephemeral_mib()?, fast_disk())
    }

    fn checked_fast_home(
        &self,
        distro: &str,
        egress: bool,
        ephemeral_mib: u32,
        fast_disk: bool,
    ) -> std::io::Result<&Path> {
        #[derive(serde::Deserialize)]
        struct Marker {
            id: String,
            root: PathBuf,
            egress: bool,
            #[serde(default, rename = "ephemeralStorageMiB")]
            ephemeral_mib: u32,
            #[serde(default, rename = "fastDisk")]
            fast_disk: bool,
        }

        let invalid = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected the original Wisp Fast home, identity, network and storage settings",
            )
        };
        let home = self.config_dir.parent().ok_or_else(invalid)?;
        if !home.is_absolute() || self.data_dir != home.join("data") {
            return Err(invalid());
        }
        let file = std::fs::File::open(home.join("fast-profile.json"))?;
        if file.metadata()?.len() > 64 * 1024 {
            return Err(invalid());
        }
        let marker: Marker =
            serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_| invalid())?;
        if !marker.root.is_absolute()
            || marker.root.canonicalize()? != home.canonicalize()?
            || distro.strip_prefix("wisp-test-fast-") != Some(marker.id.as_str())
            || marker.id.len() != 32
            || !marker
                .id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || marker.egress != egress
            || marker.ephemeral_mib != ephemeral_mib
            || marker.fast_disk != fast_disk
            || (fast_disk && (egress || ephemeral_mib != 0))
            || !self.config_file().is_file()
        {
            return Err(invalid());
        }
        Ok(home)
    }

    pub fn distro_dir(&self) -> PathBuf {
        self.data_dir.join("distro")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.data_dir.join("cache")
    }

    pub fn state_dir(&self) -> PathBuf {
        self.data_dir.join("state")
    }

    pub fn diag_dir(&self) -> PathBuf {
        self.data_dir.join("diag")
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.data_dir.join("bin")
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        for dir in [
            self.config_dir.clone(),
            self.data_dir.clone(),
            self.logs_dir(),
            self.cache_dir(),
            self.state_dir(),
        ] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

fn non_empty_env(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(windows)]
fn platform_bases() -> Result<(PathBuf, PathBuf), PathsError> {
    let config = env::var_os("APPDATA").ok_or(PathsError("config", "APPDATA"))?;
    let data = env::var_os("LOCALAPPDATA").ok_or(PathsError("data", "LOCALAPPDATA"))?;
    Ok((PathBuf::from(config), PathBuf::from(data)))
}

#[cfg(not(windows))]
fn platform_bases() -> Result<(PathBuf, PathBuf), PathsError> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")))
        .ok_or(PathsError("config", "HOME"))?;
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".local/share")))
        .ok_or(PathsError("data", "HOME"))?;
    Ok((config, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_home_layout() {
        let p = Paths::under(PathBuf::from("/tmp/w"), PathBuf::from("/opt/wisp"));
        assert_eq!(p.config_file(), PathBuf::from("/tmp/w/config/config.toml"));
        assert_eq!(p.logs_dir(), PathBuf::from("/tmp/w/data/logs"));
        assert_eq!(p.distro_dir(), PathBuf::from("/tmp/w/data/distro"));
    }

    #[test]
    fn ensure_creates_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let p = Paths::under(tmp.path().to_path_buf(), tmp.path().to_path_buf());
        p.ensure().unwrap();
        assert!(p.logs_dir().is_dir());
        assert!(p.config_dir.is_dir());
    }

    #[test]
    fn ephemeral_storage_requires_a_matching_profile_and_explicit_size() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let paths = Paths::under(home.to_owned(), home.to_owned());
        paths.ensure().unwrap();
        std::fs::write(paths.config_file(), "").unwrap();
        let id = "0123456789abcdef0123456789abcdef";
        let distro = format!("wisp-test-fast-{id}");
        let path = home.join("fast-profile.json");
        let mut marker = serde_json::json!({"root": home, "id": id, "egress": false});
        std::fs::write(&path, marker.to_string()).unwrap();
        assert!(paths.checked_fast_home(&distro, false, 768, false).is_err());
        assert!(paths.checked_fast_home(&distro, false, 0, true).is_err());
        marker["ephemeralStorageMiB"] = 768.into();
        std::fs::write(&path, marker.to_string()).unwrap();
        assert!(paths.checked_fast_home(&distro, false, 0, false).is_err());
        assert!(
            paths
                .checked_fast_home(&distro, false, 1024, false)
                .is_err(),
        );
        assert_eq!(
            paths.checked_fast_home(&distro, false, 768, false).unwrap(),
            home,
        );
        marker["fastDisk"] = true.into();
        std::fs::write(&path, marker.to_string()).unwrap();
        assert!(paths.checked_fast_home(&distro, false, 768, true).is_err());
        marker["ephemeralStorageMiB"] = 0.into();
        std::fs::write(&path, marker.to_string()).unwrap();
        assert_eq!(
            paths.checked_fast_home(&distro, false, 0, true).unwrap(),
            home,
        );
        assert!(paths.checked_fast_home(&distro, false, 0, false).is_err());
        marker["egress"] = true.into();
        std::fs::write(&path, marker.to_string()).unwrap();
        assert!(paths.checked_fast_home(&distro, true, 0, true).is_err());
    }

    #[test]
    fn fast_home_is_bound_to_the_original_path_identity_and_network() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let paths = Paths::under(home.to_owned(), home.to_owned());
        let id = "0123456789abcdef0123456789abcdef";
        let distro = format!("wisp-test-fast-{id}");
        let marker = serde_json::json!({ "root": home, "id": id, "egress": false }).to_string();
        paths.ensure().unwrap();
        assert!(paths.fast_home(&distro, false).is_err());
        std::fs::write(home.join("fast-profile.json"), &marker).unwrap();
        assert!(paths.fast_home(&distro, false).is_err());
        std::fs::write(paths.config_file(), "").unwrap();
        assert_eq!(paths.fast_home(&distro, false).unwrap(), home);
        assert!(paths.fast_home("wisp", false).is_err());
        assert!(paths.fast_home(&distro, true).is_err());
        let copy = Paths::under(home.join("copy"), home.to_owned());
        copy.ensure().unwrap();
        std::fs::write(copy.config_file(), "").unwrap();
        std::fs::write(home.join("copy/fast-profile.json"), marker).unwrap();
        assert!(copy.fast_home(&distro, false).is_err());
    }
}
