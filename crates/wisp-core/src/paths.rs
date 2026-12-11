use std::{
    env,
    path::{Path, PathBuf},
};

use crate::error::{ErrorCode, HasErrorCode};

pub const HOME_ENV: &str = "WISP_HOME";
pub const RESOURCES_ENV: &str = "WISP_RESOURCES";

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
}
