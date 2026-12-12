//! Docker Desktop on disk: its install, settings and data disk, found from files alone
//! (GH-55, section 3). Nothing here talks to Docker Desktop or changes its files.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde_json::{Map, Value};

use crate::{
    error::MigrateError,
    settings::{SettingsPlan, parse_object},
};

/// `settings-store.json` replaced `settings.json` in Docker Desktop 4.35.
const SETTINGS_FILES: [&str; 2] = ["settings-store.json", "settings.json"];
const DESKTOP_EXE: &str = "Docker Desktop.exe";

/// The folders Docker Desktop's files are found under; `from_env` reads the usual variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesktopDirs {
    pub app_data: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub program_data: Option<PathBuf>,
    pub program_files: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

/// How Docker Desktop keeps its engine data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskLayout {
    /// `docker-desktop-data`, up to 4.29 and on installs never converted.
    DualDistro,
    /// One distro with `docker_data.vhdx`, from 4.30 on.
    MonoDistro,
    HyperV,
    DockerVmm,
}

impl DiskLayout {
    pub fn label(self) -> &'static str {
        match self {
            Self::DualDistro => "WSL 2 (docker-desktop-data)",
            Self::MonoDistro => "WSL 2",
            Self::HyperV => "Hyper-V",
            Self::DockerVmm => "Docker VMM",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDisk {
    pub layout: DiskLayout,
    pub path: PathBuf,
    /// The disk file's size: an upper bound for the data in it, since it never shrinks itself.
    pub bytes: u64,
}

/// Docker Desktop's settings file and what it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct DesktopSettings {
    pub path: PathBuf,
    pub settings: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Installation {
    pub app_dir: Option<PathBuf>,
    pub settings_file: Option<PathBuf>,
    pub data_disk: Option<DataDisk>,
}

impl DesktopDirs {
    pub fn from_env() -> Self {
        let var = |name| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            app_data: var("APPDATA"),
            local_app_data: var("LOCALAPPDATA"),
            program_data: var("ProgramData"),
            program_files: var("ProgramFiles"),
            home: std::env::home_dir().filter(|home| !home.as_os_str().is_empty()),
        }
    }

    pub fn settings_files(&self) -> Vec<PathBuf> {
        self.app_data
            .iter()
            .flat_map(|dir| SETTINGS_FILES.map(|name| dir.join("Docker").join(name)))
            .collect()
    }

    /// Docker Desktop's Linux engine reads `daemon.json` from `.docker` in the profile,
    /// whatever `DOCKER_CONFIG` says.
    pub fn daemon_json(&self) -> Option<PathBuf> {
        self.home
            .as_ref()
            .map(|home| home.join(".docker").join("daemon.json"))
    }

    /// The first settings file that exists, parsed.
    pub fn desktop_settings(&self) -> Result<Option<DesktopSettings>, MigrateError> {
        for path in self.settings_files() {
            if let Some(settings) = read_object(&path)? {
                return Ok(Some(DesktopSettings { path, settings }));
            }
        }
        Ok(None)
    }

    /// The settings plan from the default locations of both files.
    pub fn settings_plan(&self) -> Result<SettingsPlan, MigrateError> {
        let desktop = self.desktop_settings()?.map(|found| found.settings);
        let daemon_json = match self.daemon_json() {
            Some(path) => read_object(&path)?,
            None => None,
        };
        Ok(SettingsPlan::compute(
            desktop.as_ref(),
            daemon_json.as_ref(),
        ))
    }

    fn app_dir(&self) -> Option<PathBuf> {
        let installs = [
            self.program_files
                .as_ref()
                .map(|dir| dir.join("Docker").join("Docker")),
            self.local_app_data
                .as_ref()
                .map(|dir| dir.join("Programs").join("Docker").join("Docker")),
        ];
        installs
            .into_iter()
            .flatten()
            .find(|dir| dir.join(DESKTOP_EXE).is_file())
    }

    fn disk_candidates(&self, settings: Option<&Map<String, Value>>) -> Vec<(DiskLayout, PathBuf)> {
        let setting = |key: &str| {
            settings
                .and_then(|map| {
                    map.iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case(key))
                        .map(|(_, value)| value)
                })
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
        };
        let local = self.local_app_data.as_ref().map(|dir| dir.join("Docker"));
        let wsl_root =
            setting("customWslDistroDir").or_else(|| local.as_ref().map(|d| d.join("wsl")));
        let hyperv_root = setting("dataFolder").or_else(|| {
            self.program_data
                .as_ref()
                .map(|dir| dir.join("DockerDesktop").join("vm-data"))
        });
        let mut candidates = Vec::new();
        if let Some(root) = wsl_root {
            candidates.push((DiskLayout::DualDistro, root.join("data").join("ext4.vhdx")));
            candidates.push((
                DiskLayout::MonoDistro,
                root.join("disk").join("docker_data.vhdx"),
            ));
            candidates.push((
                DiskLayout::MonoDistro,
                root.join("DockerDesktopWSL")
                    .join("disk")
                    .join("docker_data.vhdx"),
            ));
        }
        if let Some(root) = hyperv_root {
            candidates.push((DiskLayout::HyperV, root.join("DockerDesktop.vhdx")));
        }
        if let Some(local) = local {
            let vm_data = local.join("vm-data");
            candidates.push((DiskLayout::DockerVmm, vm_data.join("DockerDesktop.vhdx")));
            candidates.push((DiskLayout::DockerVmm, vm_data.join("DockerDesktop.raw")));
        }
        candidates
    }
}

/// Docker Desktop's install, settings and data disk; `None` when none of them is there.
/// Several data disks after a layout change: the one written last.
pub fn detect(dirs: &DesktopDirs) -> Option<Installation> {
    let settings = dirs.desktop_settings().ok().flatten();
    let data_disk = dirs
        .disk_candidates(settings.as_ref().map(|found| &found.settings))
        .into_iter()
        .filter_map(|(layout, path)| {
            let meta = fs::metadata(&path).ok().filter(fs::Metadata::is_file)?;
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some((
                modified,
                DataDisk {
                    layout,
                    path,
                    bytes: meta.len(),
                },
            ))
        })
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, disk)| disk);
    let installation = Installation {
        app_dir: dirs.app_dir(),
        settings_file: settings.map(|found| found.path),
        data_disk,
    };
    (installation != Installation::default()).then_some(installation)
}

/// A JSON object file, with or without the UTF-8 BOM Docker Desktop writes; `None` when the
/// file does not exist.
pub fn read_object(path: &Path) -> Result<Option<Map<String, Value>>, MigrateError> {
    let fail = |reason: String| MigrateError::SettingsFile {
        path: path.to_owned(),
        reason,
    };
    match fs::read_to_string(path) {
        Ok(text) => parse_object(&text)
            .map(Some)
            .map_err(|e| fail(format!("not a JSON object: {e}"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(fail(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(root: &Path) -> DesktopDirs {
        DesktopDirs {
            app_data: Some(root.join("Roaming")),
            local_app_data: Some(root.join("Local")),
            program_data: Some(root.join("ProgramData")),
            program_files: Some(root.join("Program Files")),
            home: Some(root.join("home")),
        }
    }

    fn touch(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn nothing_on_disk_is_no_installation() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(detect(&dirs(root.path())), None);
        assert_eq!(detect(&DesktopDirs::default()), None);
    }

    #[test]
    fn the_owners_dual_distro_layout_is_found() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs(root.path());
        let settings = root.path().join("Roaming/Docker/settings.json");
        touch(&settings, b"\xef\xbb\xbf{\"customWslDistroDir\": \"\"}");
        let disk = root.path().join("Local/Docker/wsl/data/ext4.vhdx");
        touch(&disk, &[0; 4096]);
        touch(
            &root
                .path()
                .join("Program Files/Docker/Docker/Docker Desktop.exe"),
            b"MZ",
        );
        let found = detect(&dirs).unwrap();
        assert_eq!(found.settings_file, Some(settings));
        assert_eq!(
            found.app_dir,
            Some(root.path().join("Program Files/Docker/Docker")),
        );
        let data = found.data_disk.unwrap();
        assert_eq!(data.layout, DiskLayout::DualDistro);
        assert_eq!((data.path, data.bytes), (disk, 4096));
    }

    #[test]
    fn a_custom_disk_location_and_the_newer_settings_file_win() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs(root.path());
        let custom = root.path().join("D/docker");
        let store = root.path().join("Roaming/Docker/settings-store.json");
        let text = format!(
            "{{\"CustomWslDistroDir\": {}}}",
            Value::String(custom.display().to_string()),
        );
        touch(&store, text.as_bytes());
        touch(&root.path().join("Roaming/Docker/settings.json"), b"{}");
        touch(&custom.join("disk/docker_data.vhdx"), &[0; 10]);
        let found = detect(&dirs).unwrap();
        assert_eq!(found.settings_file, Some(store));
        let data = found.data_disk.unwrap();
        assert_eq!(data.layout, DiskLayout::MonoDistro);
        assert_eq!(data.path, custom.join("disk/docker_data.vhdx"));
    }

    #[test]
    fn settings_files_are_read_with_a_bom_and_missing_files_are_none() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("daemon.json");
        fs::write(&path, "\u{feff}{\"Cpus\": 2}").unwrap();
        assert_eq!(read_object(&path).unwrap().unwrap()["Cpus"], 2);
        assert!(
            read_object(&root.path().join("missing.json"))
                .unwrap()
                .is_none(),
        );
        fs::write(&path, "[]").unwrap();
        assert!(matches!(
            read_object(&path),
            Err(MigrateError::SettingsFile { .. }),
        ));
    }

    #[test]
    fn the_settings_plan_reads_daemon_json_from_the_profile() {
        let root = tempfile::tempdir().unwrap();
        let dirs = dirs(root.path());
        touch(
            &root.path().join("home/.docker/daemon.json"),
            br#"{"registry-mirrors": ["https://mirror.example"]}"#,
        );
        let plan = dirs.settings_plan().unwrap();
        assert!(!plan.daemon.is_empty());
        assert!(plan.entries.iter().any(|e| e.key == "registry-mirrors"));
    }
}
