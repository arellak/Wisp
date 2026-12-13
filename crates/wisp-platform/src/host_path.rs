use std::fmt;

use wisp_core::{ErrorCode, HasErrorCode};

struct MsysRoot {
    path: &'static [&'static str],
    /// Top-level directories below the root that hold user files rather than converted Linux
    /// paths. Git for Windows has none; MSYS2 and Cygwin keep their homes there (GH-27).
    user_dirs: &'static [&'static str],
}

const MSYS_ROOTS: &[MsysRoot] = &[
    MsysRoot {
        path: &["program files", "git"],
        user_dirs: &[],
    },
    MsysRoot {
        path: &["program files (x86)", "git"],
        user_dirs: &[],
    },
    MsysRoot {
        path: &["msys64"],
        user_dirs: &["home"],
    },
    MsysRoot {
        path: &["cygwin64"],
        user_dirs: &["home"],
    },
    MsysRoot {
        path: &["cygwin"],
        user_dirs: &["home"],
    },
];

const LINUX_TOP_LEVEL_DIRS: &[&str] = &[
    "bin", "boot", "dev", "etc", "home", "lib", "lib64", "media", "mnt", "opt", "proc", "root",
    "run", "sbin", "srv", "sys", "tmp", "usr", "var",
];

const WSL_SHARE_HOSTS: &[&str] = &["wsl.localhost", "wsl$"];

const DOCKER_DESKTOP_DRIVE_ALIASES: &[&str] = &["/run/desktop/mnt/host", "/host_mnt"];

pub trait HostPaths: Send + Sync {
    fn guest_path(&self, host: &HostPath<'_>) -> Result<String, PathError>;

    fn host_display(&self, guest: &str) -> Option<String>;

    fn translate_host_path(&self, raw: &str) -> Result<String, PathError> {
        self.guest_path(&HostPath::parse(raw)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DriveLetter(char);

impl DriveLetter {
    pub fn new(letter: char) -> Option<Self> {
        letter
            .is_ascii_alphabetic()
            .then(|| Self(letter.to_ascii_lowercase()))
    }

    pub fn lower(self) -> char {
        self.0
    }

    pub fn upper(self) -> char {
        self.0.to_ascii_uppercase()
    }
}

impl fmt::Display for DriveLetter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.upper())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPathKind<'a> {
    Drive {
        letter: DriveLetter,
        components: Vec<&'a str>,
    },
    WslDistro {
        distro: &'a str,
        components: Vec<&'a str>,
    },
    Linux(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPath<'a> {
    raw: &'a str,
    kind: HostPathKind<'a>,
}

impl<'a> HostPath<'a> {
    pub fn parse(raw: &'a str) -> Result<Self, PathError> {
        Ok(Self {
            raw,
            kind: parse_kind(raw)?,
        })
    }

    pub fn raw(&self) -> &'a str {
        self.raw
    }

    pub fn kind(&self) -> &HostPathKind<'a> {
        &self.kind
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("host path is empty")]
    Empty,
    #[error(
        r#"host path '{src}' is relative. Wisp cannot resolve it because it does not know your shell's working directory; use an absolute path such as "${{PWD}}\src" (PowerShell), "%cd%\src" (cmd) or "$(pwd -W)/src" (Git Bash). Upgrading the docker CLI also resolves './' paths client-side."#
    )]
    Relative { src: String },
    #[error(
        r#"host path '{src}' starts with '~', which only your shell can expand; use "$HOME\src" (PowerShell), "%USERPROFILE%\src" (cmd) or an absolute path"#
    )]
    Tilde { src: String },
    #[error(
        r"host path '{src}' is relative to the current directory of drive {letter}; use an absolute path such as {letter}\{rest}"
    )]
    DriveRelative {
        src: String,
        letter: DriveLetter,
        rest: String,
    },
    #[error(
        r#"the volume argument was rewritten by Git Bash/MSYS path conversion ('{spec}'). Run the command with MSYS_NO_PATHCONV=1, use "$(pwd -W)" for the host path, or prefix Linux paths with a double slash (//app, //var/run/docker.sock)"#
    )]
    MsysMangled { spec: String },
    #[error(
        r"host path '{src}' points into the Git for Windows/MSYS installation; Git Bash probably converted a Linux path such as /var/run/docker.sock. Use //var/run/docker.sock or set MSYS_NO_PATHCONV=1"
    )]
    MsysRootPath { src: String },
    #[error(
        r"host path '{src}' is a network share (UNC path); network shares cannot be bind-mounted. Copy the files to a local drive or use a cifs volume: docker volume create --driver local --opt type=cifs --opt device=//server/share --opt o=addr=server,username=... <name>"
    )]
    UncShare { src: String },
    #[error(
        r#"host path '{src}' is inside the WSL distro "{distro}"; bind mounts from other WSL distros are not supported yet. Move the files to a Windows drive or into the {own_distro} distro (\\wsl.localhost\{own_distro}\...)"#
    )]
    CrossDistro {
        src: String,
        distro: String,
        path: String,
        own_distro: String,
    },
    #[error(
        r"host path '{src}' is on drive {letter}, which does not exist on this computer. Check the drive letter, or connect the drive and run `wisp restart` so WSL mounts it"
    )]
    DriveMissing { src: String, letter: DriveLetter },
    #[error(
        r"host path '{src}' is on the network drive {letter}, which WSL does not mount. Copy the files to a local drive or use a cifs volume: docker volume create --driver local --opt type=cifs --opt device=//server/share --opt o=addr=server,username=... <name>"
    )]
    NetworkDrive { src: String, letter: DriveLetter },
    #[error(
        "named pipe mounts only work with Windows containers; Wisp runs Linux containers. To give a container access to the engine, mount /var/run/docker.sock:/var/run/docker.sock"
    )]
    NamedPipe,
    #[error(
        r"host path '{src}' is inside your WSL distro, which the Wisp engine cannot see. Keep the project on a Windows drive (/mnt/c/...) or use a named volume"
    )]
    WslPrivate { src: String },
}

impl HasErrorCode for PathError {
    fn code(&self) -> ErrorCode {
        ErrorCode::PathUnsupported
    }
}

pub fn is_msys_path_list(value: &str) -> bool {
    let b = value.as_bytes();
    b.windows(4)
        .any(|w| w[0] == b';' && w[1].is_ascii_alphabetic() && w[2] == b':' && is_sep(w[3]))
}

pub fn join_guest_path(prefix: &str, components: &[&str]) -> String {
    let mut out = prefix.to_owned();
    for component in components {
        if !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(component);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn is_sep(b: u8) -> bool {
    b == b'\\' || b == b'/'
}

fn drive_letter_prefix(s: &str) -> Option<DriveLetter> {
    match s.as_bytes() {
        [letter, b':', ..] => DriveLetter::new(char::from(*letter)),
        _ => None,
    }
}

fn single_letter_segment(s: &str) -> Option<(DriveLetter, &str)> {
    match s.as_bytes() {
        [letter] => DriveLetter::new(char::from(*letter)).map(|l| (l, "")),
        [letter, sep, ..] if is_sep(*sep) => {
            DriveLetter::new(char::from(*letter)).map(|l| (l, &s[1..]))
        }
        _ => None,
    }
}

fn split_segment(s: &str) -> (&str, &str) {
    match s.find(['\\', '/']) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    }
}

fn normalize(rest: &str) -> Vec<&str> {
    let mut components = Vec::new();
    for segment in rest.split(['\\', '/']) {
        match segment {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            other => components.push(other),
        }
    }
    components
}

fn parse_kind(raw: &str) -> Result<HostPathKind<'_>, PathError> {
    let b = raw.as_bytes();
    if b.is_empty() {
        return Err(PathError::Empty);
    }
    if is_msys_path_list(raw) {
        return Err(PathError::MsysMangled {
            spec: raw.to_owned(),
        });
    }
    if let [s1, s2, b'?' | b'.', s3, ..] = b
        && is_sep(*s1)
        && is_sep(*s2)
        && is_sep(*s3)
    {
        return parse_device_path(raw, &raw[4..]);
    }
    if let Some(letter) = drive_letter_prefix(raw) {
        return parse_drive(raw, letter, &raw[2..]);
    }
    if let [s1, s2, ..] = b
        && is_sep(*s1)
        && is_sep(*s2)
    {
        return parse_unc(raw, &raw[2..], raw.starts_with("//"));
    }
    if raw.starts_with('/') {
        return Ok(parse_rooted(raw));
    }
    if raw == "~" || matches!(b, [b'~', sep, ..] if is_sep(*sep)) {
        return Err(PathError::Tilde {
            src: raw.to_owned(),
        });
    }
    Err(PathError::Relative {
        src: raw.to_owned(),
    })
}

fn parse_device_path<'a>(raw: &'a str, rest: &'a str) -> Result<HostPathKind<'a>, PathError> {
    if let Some(letter) = drive_letter_prefix(rest)
        && rest.as_bytes().get(2).is_some_and(|b| is_sep(*b))
    {
        return parse_drive(raw, letter, &rest[2..]);
    }
    let (first, after) = split_segment(rest);
    if first.eq_ignore_ascii_case("UNC") && !after.is_empty() {
        return parse_unc(raw, &after[1..], false);
    }
    if first.eq_ignore_ascii_case("pipe") {
        return Err(PathError::NamedPipe);
    }
    Err(PathError::UncShare {
        src: raw.to_owned(),
    })
}

fn parse_drive<'a>(
    raw: &'a str,
    letter: DriveLetter,
    rest: &'a str,
) -> Result<HostPathKind<'a>, PathError> {
    if !rest.as_bytes().first().is_some_and(|b| is_sep(*b)) {
        return Err(PathError::DriveRelative {
            src: raw.to_owned(),
            letter,
            rest: rest.to_owned(),
        });
    }
    drive_components(raw, letter, rest)
}

fn drive_components<'a>(
    raw: &'a str,
    letter: DriveLetter,
    rest: &'a str,
) -> Result<HostPathKind<'a>, PathError> {
    let components = normalize(rest);
    if letter.lower() == 'c' && is_under_msys_root(&components) {
        return Err(PathError::MsysRootPath {
            src: raw.to_owned(),
        });
    }
    Ok(HostPathKind::Drive { letter, components })
}

fn is_under_msys_root(components: &[&str]) -> bool {
    MSYS_ROOTS.iter().any(|root| {
        let under_root = root.path.len() <= components.len()
            && root
                .path
                .iter()
                .zip(components)
                .all(|(r, c)| r.eq_ignore_ascii_case(c));
        under_root
            && !components.get(root.path.len()).is_some_and(|top| {
                root.user_dirs
                    .iter()
                    .any(|dir| dir.eq_ignore_ascii_case(top))
            })
    })
}

fn parse_unc<'a>(
    raw: &'a str,
    after: &'a str,
    forward: bool,
) -> Result<HostPathKind<'a>, PathError> {
    let (host, rest) = split_segment(after);
    if WSL_SHARE_HOSTS.iter().any(|h| h.eq_ignore_ascii_case(host)) {
        let (distro, inner) = split_segment(rest.trim_start_matches(['\\', '/']));
        if !distro.is_empty() {
            return Ok(HostPathKind::WslDistro {
                distro,
                components: normalize(inner),
            });
        }
    }
    if host == "."
        && split_segment(rest.trim_start_matches(['\\', '/']))
            .0
            .eq_ignore_ascii_case("pipe")
    {
        return Err(PathError::NamedPipe);
    }
    if forward {
        if let Some((letter, "")) = single_letter_segment(host) {
            return drive_components(raw, letter, rest);
        }
        if LINUX_TOP_LEVEL_DIRS.contains(&host) {
            return Ok(parse_rooted(&raw[1..]));
        }
    }
    Err(PathError::UncShare {
        src: raw.to_owned(),
    })
}

fn parse_rooted(path: &str) -> HostPathKind<'_> {
    if let Some((letter, rest)) = single_letter_segment(&path[1..]) {
        return HostPathKind::Drive {
            letter,
            components: normalize(rest),
        };
    }
    for alias in DOCKER_DESKTOP_DRIVE_ALIASES {
        if let Some(after) = path.strip_prefix(alias)
            && let Some(after) = after.strip_prefix('/')
            && let Some((letter, rest)) = single_letter_segment(after)
        {
            return HostPathKind::Drive {
                letter,
                components: normalize(rest),
            };
        }
    }
    HostPathKind::Linux(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_letter_is_case_insensitive() {
        assert_eq!(DriveLetter::new('C'), DriveLetter::new('c'));
        assert_eq!(DriveLetter::new('1'), None);
        assert_eq!(DriveLetter::new('é'), None);
    }

    #[test]
    fn parse_keeps_linux_paths_verbatim() {
        let path = HostPath::parse("/var//run/docker.sock").unwrap();
        assert_eq!(path.kind(), &HostPathKind::Linux("/var//run/docker.sock"));
    }

    #[test]
    fn parse_collapses_only_the_leading_double_slash() {
        let path = HostPath::parse("//var/run//docker.sock").unwrap();
        assert_eq!(path.kind(), &HostPathKind::Linux("/var/run//docker.sock"));
    }

    #[test]
    fn parse_yields_typed_drive_components() {
        let path = HostPath::parse(r"\\?\D:\a\..\b\.\c\").unwrap();
        assert_eq!(
            path.kind(),
            &HostPathKind::Drive {
                letter: DriveLetter::new('d').unwrap(),
                components: vec!["b", "c"],
            },
        );
        assert_eq!(path.raw(), r"\\?\D:\a\..\b\.\c\");
    }

    #[test]
    fn parse_yields_wsl_distro_paths() {
        let path = HostPath::parse(r"\\wsl$\Ubuntu\home\..\..\..\etc").unwrap();
        assert_eq!(
            path.kind(),
            &HostPathKind::WslDistro {
                distro: "Ubuntu",
                components: vec!["etc"],
            },
        );
    }

    #[test]
    fn device_unc_prefix_reaches_wsl_share() {
        let path = HostPath::parse(r"\\?\UNC\wsl.localhost\wisp\tmp").unwrap();
        assert_eq!(
            path.kind(),
            &HostPathKind::WslDistro {
                distro: "wisp",
                components: vec!["tmp"],
            },
        );
    }

    #[test]
    fn wsl_share_without_distro_is_a_share() {
        assert!(matches!(
            HostPath::parse(r"\\wsl.localhost\"),
            Err(PathError::UncShare { .. }),
        ));
    }

    #[test]
    fn msys_root_check_only_applies_to_windows_syntax() {
        assert!(matches!(
            HostPath::parse("//c/Program Files/Git/app"),
            Err(PathError::MsysRootPath { .. }),
        ));
        assert!(matches!(
            HostPath::parse(r"\\?\C:\cygwin\bin"),
            Err(PathError::MsysRootPath { .. }),
        ));
        assert!(matches!(
            HostPath::parse(r"D:\msys64\usr\bin"),
            Ok(HostPath {
                kind: HostPathKind::Drive { .. },
                ..
            }),
        ));
        assert!(matches!(
            HostPath::parse(r"D:\Program Files\Git\app"),
            Ok(HostPath {
                kind: HostPathKind::Drive { .. },
                ..
            }),
        ));
    }

    #[test]
    fn msys2_and_cygwin_homes_are_drive_paths() {
        for raw in [
            "C:/msys64/home/me/proj",
            r"C:\msys64\HOME\me",
            "c:/cygwin64/home/me/proj",
            r"C:\cygwin\home",
        ] {
            assert!(
                matches!(
                    HostPath::parse(raw),
                    Ok(HostPath {
                        kind: HostPathKind::Drive { .. },
                        ..
                    }),
                ),
                "{raw}",
            );
        }
        for raw in [
            "C:/msys64",
            "C:/msys64/usr/bin",
            "C:/msys64/var/run/docker.sock",
            r"C:\cygwin64\tmp\x",
            "C:/msys64/app",
            "C:/Program Files/Git/home/me",
        ] {
            assert!(
                matches!(HostPath::parse(raw), Err(PathError::MsysRootPath { .. }),),
                "{raw}",
            );
        }
    }

    #[test]
    fn error_messages_follow_the_research() {
        let err = HostPath::parse("C:src").unwrap_err();
        assert_eq!(
            err.to_string(),
            r"host path 'C:src' is relative to the current directory of drive C:; use an absolute path such as C:\src",
        );
        let err = HostPath::parse("./src").unwrap_err();
        assert!(
            err.to_string()
                .contains(r#"use an absolute path such as "${PWD}\src" (PowerShell)"#),
        );
        let err = HostPath::parse("~").unwrap_err();
        assert!(err.to_string().starts_with("host path '~' starts with '~'"));
        assert_eq!(err.code(), ErrorCode::PathUnsupported);
    }

    #[test]
    fn join_guest_path_handles_roots() {
        assert_eq!(join_guest_path("", &[]), "/");
        assert_eq!(join_guest_path("", &["home", "x"]), "/home/x");
        assert_eq!(join_guest_path("/mnt/c", &[]), "/mnt/c");
        assert_eq!(join_guest_path("/mnt/c", &["src"]), "/mnt/c/src");
        assert_eq!(join_guest_path("/", &["src"]), "/src");
    }
}
