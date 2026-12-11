use std::{
    fmt,
    sync::{Arc, PoisonError, RwLock},
};

use wisp_core::{ErrorCode, HasErrorCode};

use crate::{
    drives::{DriveProbe, DriveState},
    host_path::{HostPath, HostPathKind, HostPaths, PathError, join_guest_path},
};

pub const DEFAULT_DISTRO: &str = "wisp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountRoot(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("automount root '{0}' must be an absolute Linux path")]
pub struct InvalidMountRoot(String);

impl HasErrorCode for InvalidMountRoot {
    fn code(&self) -> ErrorCode {
        ErrorCode::ConfigInvalid
    }
}

impl MountRoot {
    pub fn new(root: &str) -> Result<Self, InvalidMountRoot> {
        let trimmed = root.trim();
        if !trimmed.starts_with('/') || trimmed.contains('\\') {
            return Err(InvalidMountRoot(root.to_owned()));
        }
        let mut normalized = trimmed.to_owned();
        if !normalized.ends_with('/') {
            normalized.push('/');
        }
        Ok(Self(normalized))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `[automount] root` from a distro's `/etc/wsl.conf`; WSL's default `/mnt/` when unset.
    pub fn from_wsl_conf(text: &str) -> Result<Self, InvalidMountRoot> {
        let mut section = String::new();
        let mut root = None;
        for line in text.lines() {
            let line = line.split(['#', ';']).next().unwrap_or_default().trim();
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.trim().to_ascii_lowercase();
            } else if section == "automount"
                && let Some((key, value)) = line.split_once('=')
                && key.trim().eq_ignore_ascii_case("root")
            {
                root = Some(value.trim().trim_matches('"').to_owned());
            }
        }
        root.map_or_else(|| Ok(Self::default()), |root| Self::new(&root))
    }
}

impl Default for MountRoot {
    fn default() -> Self {
        Self("/mnt/".to_owned())
    }
}

impl fmt::Display for MountRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone)]
pub struct WslHostPaths {
    root: MountRoot,
    distro: String,
    drives: Option<DriveProbe>,
}

impl WslHostPaths {
    pub fn new(root: MountRoot, distro: impl Into<String>) -> Self {
        Self {
            root,
            distro: distro.into(),
            drives: None,
        }
    }

    /// Refuse drives that WSL does not mount instead of creating the path in the distro (GH-27).
    pub fn with_drive_probe(mut self, probe: DriveProbe) -> Self {
        self.drives = Some(probe);
        self
    }

    pub fn root(&self) -> &MountRoot {
        &self.root
    }

    pub fn distro(&self) -> &str {
        &self.distro
    }
}

impl Default for WslHostPaths {
    fn default() -> Self {
        Self::new(MountRoot::default(), DEFAULT_DISTRO)
    }
}

/// Host path translation whose automount root is updated once it was read from the distro.
#[derive(Debug, Clone, Default)]
pub struct SharedHostPaths(Arc<RwLock<WslHostPaths>>);

impl SharedHostPaths {
    pub fn new(paths: WslHostPaths) -> Self {
        Self(Arc::new(RwLock::new(paths)))
    }

    pub fn get(&self) -> WslHostPaths {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_root(&self, root: MountRoot) {
        self.0.write().unwrap_or_else(PoisonError::into_inner).root = root;
    }
}

impl HostPaths for SharedHostPaths {
    fn guest_path(&self, host: &HostPath<'_>) -> Result<String, PathError> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .guest_path(host)
    }

    fn host_display(&self, guest: &str) -> Option<String> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .host_display(guest)
    }
}

impl HostPaths for WslHostPaths {
    fn guest_path(&self, host: &HostPath<'_>) -> Result<String, PathError> {
        match host.kind() {
            HostPathKind::Drive { letter, components } => {
                match self.drives.map(|probe| probe(*letter)) {
                    Some(DriveState::Missing) => {
                        return Err(PathError::DriveMissing {
                            src: host.raw().to_owned(),
                            letter: *letter,
                        });
                    }
                    Some(DriveState::Network) => {
                        return Err(PathError::NetworkDrive {
                            src: host.raw().to_owned(),
                            letter: *letter,
                        });
                    }
                    Some(DriveState::Local) | None => {}
                }
                Ok(join_guest_path(
                    &format!("{}{}", self.root, letter.lower()),
                    components,
                ))
            }
            HostPathKind::WslDistro { distro, components }
                if distro.eq_ignore_ascii_case(&self.distro) =>
            {
                Ok(join_guest_path("", components))
            }
            // GH-72: other distros need a shared bind mount under /mnt/wsl first.
            HostPathKind::WslDistro { distro, components } => Err(PathError::CrossDistro {
                src: host.raw().to_owned(),
                distro: (*distro).to_owned(),
                path: join_guest_path("", components),
                own_distro: self.distro.clone(),
            }),
            HostPathKind::Linux(path) => Ok((*path).to_owned()),
        }
    }

    fn host_display(&self, guest: &str) -> Option<String> {
        if !guest.starts_with('/') {
            return None;
        }
        if let Some(after) = guest.strip_prefix(self.root.as_str())
            && let Some(display) = drive_display(after)
        {
            return Some(display);
        }
        Some(format!(
            r"\\wsl.localhost\{}{}",
            self.distro,
            guest.replace('/', r"\"),
        ))
    }
}

fn drive_display(after_root: &str) -> Option<String> {
    let (letter, rest) = after_root.split_at_checked(1)?;
    let letter = letter.chars().next().filter(char::is_ascii_alphabetic)?;
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    let components: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    Some(format!(
        r"{}:\{}",
        letter.to_ascii_uppercase(),
        components.join(r"\"),
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn mount_root_comes_from_wsl_conf() {
        let image = "[boot]\nsystemd = false\n\n[automount]\nenabled = true\nroot = /mnt/\noptions = \"metadata\"\n";
        assert_eq!(MountRoot::from_wsl_conf(image).unwrap().as_str(), "/mnt/");
        let custom = "[Automount]\n  Root = \"/\"  # drives at /c\n[network]\nroot = /ignored\n";
        assert_eq!(MountRoot::from_wsl_conf(custom).unwrap().as_str(), "/");
        assert_eq!(MountRoot::from_wsl_conf("").unwrap(), MountRoot::default());
        assert!(MountRoot::from_wsl_conf("[automount]\nroot = mnt\n").is_err());
    }

    #[test]
    fn shared_paths_follow_the_root() {
        let shared = SharedHostPaths::default();
        assert_eq!(shared.translate_host_path(r"C:\src").unwrap(), "/mnt/c/src");
        shared.set_root(MountRoot::new("/host").unwrap());
        assert_eq!(
            shared.translate_host_path(r"C:\src").unwrap(),
            "/host/c/src",
        );
    }

    use super::*;

    #[derive(Debug)]
    enum Expect {
        Path(&'static str),
        Empty,
        Relative,
        Tilde,
        DriveRelative,
        MsysMangled,
        MsysRootPath,
        UncShare,
        NamedPipe,
        CrossDistro(&'static str, &'static str),
    }

    fn assert_row(id: &str, actual: Result<String, PathError>, expected: &Expect) {
        let ok = match (&actual, expected) {
            (Ok(path), Expect::Path(want)) => path == want,
            (Err(PathError::Empty), Expect::Empty)
            | (Err(PathError::Relative { .. }), Expect::Relative)
            | (Err(PathError::Tilde { .. }), Expect::Tilde)
            | (Err(PathError::DriveRelative { .. }), Expect::DriveRelative)
            | (Err(PathError::MsysMangled { .. }), Expect::MsysMangled)
            | (Err(PathError::MsysRootPath { .. }), Expect::MsysRootPath)
            | (Err(PathError::UncShare { .. }), Expect::UncShare)
            | (Err(PathError::NamedPipe), Expect::NamedPipe) => true,
            (
                Err(PathError::CrossDistro { distro, path, .. }),
                Expect::CrossDistro(want_distro, want_path),
            ) => distro == want_distro && path == want_path,
            _ => false,
        };
        assert!(ok, "{id}: expected {expected:?}, got {actual:?}");
    }

    #[test]
    fn translate_host_path_matrix() {
        use Expect::*;
        let rows: &[(&str, &str, Expect)] = &[
            ("T01", r"C:\src", Path("/mnt/c/src")),
            ("T02", r"c:/src", Path("/mnt/c/src")),
            ("T03", r"c:\src", Path("/mnt/c/src")),
            (
                "T04",
                r"C:\Users\SomeOne\SRC",
                Path("/mnt/c/Users/SomeOne/SRC"),
            ),
            ("T05", r"C:\src\", Path("/mnt/c/src")),
            ("T06", r"C:/src\sub", Path("/mnt/c/src/sub")),
            ("T07", r"D:\data", Path("/mnt/d/data")),
            ("T08", r"C:\", Path("/mnt/c")),
            ("T09", r"C:/", Path("/mnt/c")),
            ("T10", r"C:", DriveRelative),
            ("T11", r"C:src", DriveRelative),
            (
                "T12",
                r"G:\dev\workspaces\arellak\Wisp\.cache\research-paths\proj",
                Path("/mnt/g/dev/workspaces/arellak/Wisp/.cache/research-paths/proj"),
            ),
            ("T13", r"G:\x\Proj Ü space", Path("/mnt/g/x/Proj Ü space")),
            (
                "T14",
                r"C:\Users\Jürgen\Projekt ü 日本",
                Path("/mnt/c/Users/Jürgen/Projekt ü 日本"),
            ),
            ("T15", r"C:\Users\me/src", Path("/mnt/c/Users/me/src")),
            ("T16", r"C:\a\..\b", Path("/mnt/c/b")),
            ("T17", r"C:\..\..\etc", Path("/mnt/c/etc")),
            ("T18", r"C:\a\.\b", Path("/mnt/c/a/b")),
            ("T19", r"C:\\a\\\\b", Path("/mnt/c/a/b")),
            ("T20", r"C:\a;b", Path("/mnt/c/a;b")),
            ("T21", r"Z:\share", Path("/mnt/z/share")),
            ("T22", r"\\?\C:\src", Path("/mnt/c/src")),
            ("T23", r"\\.\C:\src", Path("/mnt/c/src")),
            ("T24", r"/c/src", Path("/mnt/c/src")),
            ("T25", r"/C/src", Path("/mnt/c/src")),
            ("T26", r"/g/dev/proj", Path("/mnt/g/dev/proj")),
            ("T27", r"/c", Path("/mnt/c")),
            ("T28", r"//c/src", Path("/mnt/c/src")),
            ("T29", r"/run/desktop/mnt/host/c/src", Path("/mnt/c/src")),
            ("T30", r"/host_mnt/c/src", Path("/mnt/c/src")),
            ("T31", r"/mnt/c/src", Path("/mnt/c/src")),
            ("T32", r"/var/run/docker.sock", Path("/var/run/docker.sock")),
            (
                "T33",
                r"//var/run/docker.sock",
                Path("/var/run/docker.sock"),
            ),
            ("T34", r"//tmp/x", Path("/tmp/x")),
            ("T35", r"/home/user/src", Path("/home/user/src")),
            ("T36", r"/mnt/wsl/shared", Path("/mnt/wsl/shared")),
            ("T37", r"/cc/src", Path("/cc/src")),
            ("T38", r"\\wsl.localhost\wisp\home\x", Path("/home/x")),
            ("T39", r"//wsl.localhost/wisp/var/lib", Path("/var/lib")),
            ("T40", r"\\wsl$\wisp\tmp", Path("/tmp")),
            ("T41", r"\\WSL.LOCALHOST\WISP", Path("/")),
            (
                "T42",
                r"\\wsl.localhost\Ubuntu\home\x",
                CrossDistro("Ubuntu", "/home/x"),
            ),
            (
                "T43",
                r"\\wsl$\Ubuntu\home\x",
                CrossDistro("Ubuntu", "/home/x"),
            ),
            (
                "T44",
                r"//wsl.localhost/Ubuntu/home/x",
                CrossDistro("Ubuntu", "/home/x"),
            ),
            ("T45", r"\\wsl.localhost\Ubuntu", CrossDistro("Ubuntu", "/")),
            ("T46", r"\\server\share\dir", UncShare),
            ("T47", r"//server/share/dir", UncShare),
            ("T48", r"\\?\UNC\server\share", UncShare),
            ("T49", r"\\c\src", UncShare),
            ("T50", r"\\.\pipe\docker_engine", NamedPipe),
            ("T51", r"//./pipe/docker_engine", NamedPipe),
            ("T52", r".", Relative),
            ("T53", r"./src", Relative),
            ("T54", r".\src", Relative),
            ("T55", r"..\proj", Relative),
            ("T56", r"../proj", Relative),
            ("T57", r"src", Relative),
            ("T58", r"~/src", Tilde),
            ("T59", r"~", Tilde),
            ("T60", r"G:\x\proj;C:\Program Files\Git\app", MsysMangled),
            (
                "T61",
                r"C:\Program Files\Git\var\run\docker.sock",
                MsysRootPath,
            ),
            (
                "T62",
                r"C:/Program Files/Git/var/run/docker.sock",
                MsysRootPath,
            ),
            ("T63", r"c:\program files\git\app", MsysRootPath),
            ("T64", r"C:\msys64\home\me", Path("/mnt/c/msys64/home/me")),
            (
                "T65",
                r"C:\Program Files\Gitea\data",
                Path("/mnt/c/Program Files/Gitea/data"),
            ),
            ("T66", r"", Empty),
        ];
        assert_eq!(rows.len(), 66);
        let paths = WslHostPaths::default();
        for (id, input, expected) in rows {
            assert_row(id, paths.translate_host_path(input), expected);
        }
    }

    #[test]
    fn translation_is_idempotent() {
        let paths = WslHostPaths::default();
        for input in [r"C:\src", r"\\wsl$\wisp\tmp", "//var/run/docker.sock", "/c"] {
            let once = paths.translate_host_path(input).unwrap();
            assert_eq!(paths.translate_host_path(&once).unwrap(), once);
        }
    }

    #[test]
    fn custom_mount_root_and_distro() {
        let paths = WslHostPaths::new(MountRoot::new("/").unwrap(), "wisp-dev");
        assert_eq!(paths.translate_host_path(r"C:\src").unwrap(), "/c/src");
        assert_eq!(paths.translate_host_path(r"C:\").unwrap(), "/c");
        assert_eq!(
            paths
                .translate_host_path(r"\\wsl.localhost\WISP-DEV\home")
                .unwrap(),
            "/home",
        );
        let err = paths
            .translate_host_path(r"\\wsl.localhost\wisp\home")
            .unwrap_err();
        assert!(err.to_string().contains(r"(\\wsl.localhost\wisp-dev\...)"));
    }

    #[test]
    fn mount_root_is_normalized_and_validated() {
        assert_eq!(MountRoot::new("/mnt").unwrap().as_str(), "/mnt/");
        assert_eq!(MountRoot::new("/mnt/").unwrap().as_str(), "/mnt/");
        assert_eq!(MountRoot::new(" /drives/ ").unwrap().as_str(), "/drives/");
        assert!(MountRoot::new("mnt").is_err());
        assert!(MountRoot::new(r"\mnt").is_err());
        assert_eq!(MountRoot::default(), MountRoot::new("/mnt/").unwrap());
    }

    #[test]
    fn cross_distro_message_names_the_distro() {
        let err = WslHostPaths::default()
            .translate_host_path(r"\\wsl.localhost\Ubuntu\home\x")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"host path '\\wsl.localhost\Ubuntu\home\x' is inside the WSL distro "Ubuntu"; bind mounts from other WSL distros are not supported yet. Move the files to a Windows drive or into the wisp distro (\\wsl.localhost\wisp\...)"#,
        );
    }

    #[test]
    fn host_display_reverses_drive_and_distro_paths() {
        let paths = WslHostPaths::default();
        let rows = [
            ("/mnt/c/src", Some(r"C:\src")),
            ("/mnt/c", Some(r"C:\")),
            ("/mnt/c/", Some(r"C:\")),
            ("/mnt/g/w/Proj Ü space/src", Some(r"G:\w\Proj Ü space\src")),
            (
                "/mnt/wsl/shared",
                Some(r"\\wsl.localhost\wisp\mnt\wsl\shared"),
            ),
            ("/home/x", Some(r"\\wsl.localhost\wisp\home\x")),
            ("/", Some(r"\\wsl.localhost\wisp\")),
            ("myvolume", None),
        ];
        for (guest, expected) in rows {
            assert_eq!(paths.host_display(guest).as_deref(), expected, "{guest}");
        }
    }

    #[test]
    fn host_display_round_trips_drive_paths() {
        let paths = WslHostPaths::default();
        for input in [r"C:\src", r"D:\a\b c\ü", r"Z:\"] {
            let guest = paths.translate_host_path(input).unwrap();
            assert_eq!(paths.host_display(&guest).as_deref(), Some(input));
        }
    }

    #[test]
    fn host_display_with_root_mount() {
        let paths = WslHostPaths::new(MountRoot::new("/").unwrap(), "wisp");
        assert_eq!(paths.host_display("/c/src").as_deref(), Some(r"C:\src"));
        assert_eq!(
            paths.host_display("/home").as_deref(),
            Some(r"\\wsl.localhost\wisp\home"),
        );
    }

    #[test]
    fn drives_wsl_does_not_mount_are_refused() {
        use crate::host_path::DriveLetter;
        fn probe(letter: DriveLetter) -> DriveState {
            match letter.upper() {
                'Q' => DriveState::Missing,
                'Z' => DriveState::Network,
                _ => DriveState::Local,
            }
        }
        let paths = WslHostPaths::default().with_drive_probe(probe);
        assert_eq!(paths.translate_host_path(r"C:\src").unwrap(), "/mnt/c/src");
        assert!(matches!(
            paths.translate_host_path(r"Q:\nope"),
            Err(PathError::DriveMissing { .. }),
        ));
        let network = paths.translate_host_path("z:/share").unwrap_err();
        assert!(matches!(network, PathError::NetworkDrive { .. }));
        assert!(network.to_string().contains("network drive Z:"));
        assert_eq!(
            WslHostPaths::default()
                .translate_host_path(r"Q:\nope")
                .unwrap(),
            "/mnt/q/nope",
        );
    }
}
