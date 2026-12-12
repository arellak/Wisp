//! `cargo xtask uninstall-check` (GH-61): reports what Wisp left on this Windows account after
//! an uninstall. It only reads: the registry, the file system and the docker config.

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};
use clap::Args;
use wisp_engine::context::{self, ConfigFile, WISP_CONTEXT};
use wisp_platform::{
    autostart::{RunKey, RunValueName, UserRunKey},
    registry::{self, RegText},
    user_path::{PathKey, UserPathKey},
    wsl::{self, DistroName},
};

use crate::package::UPGRADE_CODE;

const WISP_KEY: &str = r"Software\Wisp";
const UPGRADE_CODES_KEY: &str = r"Software\Microsoft\Installer\UpgradeCodes";
const INSTALL_FILES: [&str; 4] = ["bin", "LICENSE.txt", "NOTICE.txt", "THIRD_PARTY_NOTICES.md"];

#[derive(Debug, Args)]
pub struct UninstallCheckArgs {
    /// Accept the engine distro and Wisp's data, as an uninstall that kept them leaves them
    #[arg(long)]
    keep_data: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leftover {
    Distro(PathBuf),
    RegistryKey(String),
    RunValue(String),
    PathEntry(String),
    File(PathBuf),
    DockerContext(PathBuf),
    CurrentContext,
    PluginDir(PathBuf),
    Unreadable { what: &'static str, error: String },
}

impl fmt::Display for Leftover {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Distro(base) => write!(f, "WSL distro `wisp` (disk in {})", base.display()),
            Self::RegistryKey(key) => write!(f, r"registry key HKCU\{key}"),
            Self::RunValue(command) => write!(f, "login entry `Wisp`: {command}"),
            Self::PathEntry(entry) => write!(f, "user PATH entry {entry}"),
            Self::File(path) => write!(f, "{}", path.display()),
            Self::DockerContext(path) => write!(f, "docker context `wisp` ({})", path.display()),
            Self::CurrentContext => f.write_str("config.json still selects the `wisp` context"),
            Self::PluginDir(dir) => write!(f, "cliPluginsExtraDirs entry {}", dir.display()),
            Self::Unreadable { what, error } => write!(f, "cannot check {what}: {error}"),
        }
    }
}

/// The parts of the machine the check reads; tests use a fake.
pub trait Machine {
    fn distro_base_path(&self) -> io::Result<Option<PathBuf>>;
    fn user_key_exists(&self, path: &str) -> io::Result<bool>;
    fn run_value(&self) -> io::Result<Option<String>>;
    fn user_path(&self) -> io::Result<Option<RegText>>;
    fn variable(&self, name: &str) -> Option<String>;
}

struct RealMachine;

impl Machine for RealMachine {
    fn distro_base_path(&self) -> io::Result<Option<PathBuf>> {
        wsl::base_path(&DistroName::default()).map_err(io::Error::other)
    }

    fn user_key_exists(&self, path: &str) -> io::Result<bool> {
        registry::user_key_exists(path)
    }

    fn run_value(&self) -> io::Result<Option<String>> {
        UserRunKey.command(&RunValueName::default())
    }

    fn user_path(&self) -> io::Result<Option<RegText>> {
        UserPathKey.read()
    }

    fn variable(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locations {
    pub local_app_data: PathBuf,
    pub app_data: PathBuf,
    pub docker_config: PathBuf,
}

/// The registry form of a GUID: each of the first three groups reversed, then each byte's two
/// hex digits swapped, as Windows Installer stores product and upgrade codes.
pub fn packed_guid(guid: &str) -> Option<String> {
    let groups: Vec<&str> = guid.trim_matches(['{', '}']).split('-').collect();
    let [a, b, c, d, e] = groups.as_slice() else {
        return None;
    };
    let mut packed: String = [a, b, c]
        .iter()
        .flat_map(|group| group.chars().rev())
        .collect();
    let tail: Vec<char> = d.chars().chain(e.chars()).collect();
    if tail.len() != 16 {
        return None;
    }
    for pair in tail.chunks(2) {
        packed.push(pair[1]);
        packed.push(pair[0]);
    }
    Some(packed.to_uppercase())
}

fn wisp_bin(entry: &str) -> bool {
    entry
        .trim()
        .trim_matches('"')
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
        .ends_with(r"\wisp\bin")
}

fn unreadable(what: &'static str, error: impl fmt::Display) -> Leftover {
    Leftover::Unreadable {
        what,
        error: error.to_string(),
    }
}

fn check_registry(machine: &impl Machine, keep_data: bool, found: &mut Vec<Leftover>) {
    if !keep_data {
        match machine.distro_base_path() {
            Ok(Some(base)) => found.push(Leftover::Distro(base)),
            Ok(None) => {}
            Err(e) => found.push(unreadable("the WSL distro list", e)),
        }
    }
    let mut keys = vec![WISP_KEY.to_owned()];
    if let Some(packed) = packed_guid(UPGRADE_CODE) {
        keys.push(format!(r"{UPGRADE_CODES_KEY}\{packed}"));
    }
    for key in keys {
        match machine.user_key_exists(&key) {
            Ok(true) => found.push(Leftover::RegistryKey(key)),
            Ok(false) => {}
            Err(e) => found.push(unreadable("the registry", e)),
        }
    }
    match machine.run_value() {
        Ok(Some(command)) => found.push(Leftover::RunValue(command)),
        Ok(None) => {}
        Err(e) => found.push(unreadable("the Run key", e)),
    }
    match machine.user_path() {
        Ok(Some(value)) => found.extend(
            value
                .raw()
                .split(';')
                .filter(|entry| {
                    wisp_bin(
                        &value
                            .with_raw((*entry).to_owned())
                            .expand(|name| machine.variable(name)),
                    )
                })
                .map(|entry| Leftover::PathEntry(entry.to_owned())),
        ),
        Ok(None) => {}
        Err(e) => found.push(unreadable("the user PATH", e)),
    }
}

fn exists(path: &Path, found: &mut Vec<Leftover>) {
    match path.try_exists() {
        Ok(true) => found.push(Leftover::File(path.to_path_buf())),
        Ok(false) => {}
        Err(e) => found.push(unreadable("a file", e)),
    }
}

fn check_files(locations: &Locations, keep_data: bool, found: &mut Vec<Leftover>) {
    let data = locations.local_app_data.join("Wisp");
    if keep_data {
        for name in INSTALL_FILES {
            exists(&data.join(name), found);
        }
    } else {
        exists(&data, found);
        exists(&locations.app_data.join("Wisp"), found);
    }
    exists(
        &locations
            .app_data
            .join(r"Microsoft\Windows\Start Menu\Programs\Wisp.lnk"),
        found,
    );
}

fn check_docker(locations: &Locations, found: &mut Vec<Leftover>) {
    let meta = context::meta_path(&locations.docker_config, WISP_CONTEXT);
    if meta.exists() {
        found.push(Leftover::DockerContext(meta));
    }
    match ConfigFile::load(&locations.docker_config) {
        Ok(file) => {
            if file.config.current_context() == Some(WISP_CONTEXT) {
                found.push(Leftover::CurrentContext);
            }
            found.extend(
                file.config
                    .extra_plugin_dirs()
                    .iter()
                    .filter(|dir| {
                        dir.parent()
                            .is_some_and(|bin| wisp_bin(&bin.to_string_lossy()))
                    })
                    .map(|dir| Leftover::PluginDir(dir.clone())),
            );
        }
        Err(e) => found.push(unreadable("config.json", e)),
    }
}

pub fn check(machine: &impl Machine, locations: &Locations, keep_data: bool) -> Vec<Leftover> {
    let mut found = Vec::new();
    check_registry(machine, keep_data, &mut found);
    check_files(locations, keep_data, &mut found);
    check_docker(locations, &mut found);
    found
}

fn locations() -> anyhow::Result<Locations> {
    let folder = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .with_context(|| format!("{name} is not set"))
    };
    Ok(Locations {
        local_app_data: folder("LOCALAPPDATA")?,
        app_data: folder("APPDATA")?,
        docker_config: context::docker_config_dir()?,
    })
}

pub fn run(args: UninstallCheckArgs) -> anyhow::Result<()> {
    let found = check(&RealMachine, &locations()?, args.keep_data);
    if found.is_empty() {
        println!("No Wisp distro, registry entries, PATH entries or files remain.");
        return Ok(());
    }
    for leftover in &found {
        println!("left behind: {leftover}");
    }
    bail!("{} Wisp leftovers found", found.len())
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, fs};

    use super::*;

    #[derive(Default)]
    struct FakeMachine {
        distro: Option<PathBuf>,
        keys: HashSet<String>,
        run: Option<String>,
        path: Option<RegText>,
    }

    impl Machine for FakeMachine {
        fn distro_base_path(&self) -> io::Result<Option<PathBuf>> {
            Ok(self.distro.clone())
        }

        fn user_key_exists(&self, path: &str) -> io::Result<bool> {
            Ok(self.keys.contains(path))
        }

        fn run_value(&self) -> io::Result<Option<String>> {
            Ok(self.run.clone())
        }

        fn user_path(&self) -> io::Result<Option<RegText>> {
            Ok(self.path.clone())
        }

        fn variable(&self, name: &str) -> Option<String> {
            (name == "LOCALAPPDATA").then(|| r"C:\Users\me\AppData\Local".to_owned())
        }
    }

    fn locations(root: &Path) -> Locations {
        Locations {
            local_app_data: root.join("Local"),
            app_data: root.join("Roaming"),
            docker_config: root.join(".docker"),
        }
    }

    #[test]
    fn the_upgrade_code_is_packed_like_windows_installer() {
        assert_eq!(
            packed_guid("{F6014E95-4B76-4B52-B9A5-13D17EDCAE39}").as_deref(),
            Some("59E4106F67B425B49B5A311DE7CDEA93"),
        );
        assert_eq!(packed_guid("not-a-guid"), None);
    }

    #[test]
    fn a_clean_machine_has_no_leftovers() {
        let root = tempfile::tempdir().unwrap();
        let locations = locations(root.path());
        fs::create_dir_all(&locations.docker_config).unwrap();
        fs::write(
            locations.docker_config.join("config.json"),
            r#"{"currentContext":"desktop-linux","cliPluginsExtraDirs":["C:\\Tools\\cli-plugins"]}"#,
        )
        .unwrap();
        let machine = FakeMachine {
            path: Some(RegText::Plain(r"C:\Tools;C:\Wisp\binaries".to_owned())),
            ..FakeMachine::default()
        };
        assert_eq!(check(&machine, &locations, false), []);
    }

    #[test]
    fn reports_every_kind_of_leftover() {
        let root = tempfile::tempdir().unwrap();
        let locations = locations(root.path());
        let data = locations.local_app_data.join("Wisp");
        fs::create_dir_all(data.join("logs")).unwrap();
        let meta = context::meta_path(&locations.docker_config, WISP_CONTEXT);
        fs::create_dir_all(meta.parent().unwrap()).unwrap();
        fs::write(&meta, "{}").unwrap();
        let plugins = data.join("bin").join("cli-plugins");
        fs::write(
            locations.docker_config.join("config.json"),
            serde_json::json!({ "currentContext": "wisp", "cliPluginsExtraDirs": [&plugins] })
                .to_string(),
        )
        .unwrap();
        let machine = FakeMachine {
            distro: Some(data.join("distro")),
            keys: HashSet::from([WISP_KEY.to_owned()]),
            run: Some(r#""C:\Wisp\wispd.exe" --background"#.to_owned()),
            path: Some(RegText::Expandable(
                r"%LOCALAPPDATA%\Wisp\bin;C:\Tools".to_owned(),
            )),
        };
        let found = check(&machine, &locations, false);
        assert_eq!(
            found,
            [
                Leftover::Distro(data.join("distro")),
                Leftover::RegistryKey(WISP_KEY.to_owned()),
                Leftover::RunValue(r#""C:\Wisp\wispd.exe" --background"#.to_owned()),
                Leftover::PathEntry(r"%LOCALAPPDATA%\Wisp\bin".to_owned()),
                Leftover::File(data.clone()),
                Leftover::DockerContext(meta),
                Leftover::CurrentContext,
                Leftover::PluginDir(plugins),
            ],
        );
    }

    #[test]
    fn keep_data_accepts_the_distro_and_data_but_not_the_programs() {
        let root = tempfile::tempdir().unwrap();
        let locations = locations(root.path());
        let data = locations.local_app_data.join("Wisp");
        fs::create_dir_all(data.join("distro")).unwrap();
        fs::create_dir_all(locations.app_data.join("Wisp")).unwrap();
        let machine = FakeMachine {
            distro: Some(data.join("distro")),
            ..FakeMachine::default()
        };
        assert_eq!(check(&machine, &locations, true), []);
        fs::create_dir_all(data.join("bin")).unwrap();
        assert_eq!(
            check(&machine, &locations, true),
            [Leftover::File(data.join("bin"))],
        );
    }

    #[test]
    fn the_msi_registration_counts_as_a_leftover() {
        let root = tempfile::tempdir().unwrap();
        let key = format!(
            r"{UPGRADE_CODES_KEY}\{}",
            packed_guid(UPGRADE_CODE).unwrap(),
        );
        let machine = FakeMachine {
            keys: HashSet::from([key.clone()]),
            ..FakeMachine::default()
        };
        assert_eq!(
            check(&machine, &locations(root.path()), false),
            [Leftover::RegistryKey(key)],
        );
    }
}
