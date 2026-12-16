//! Select a bundled Compose plugin for the resident shell. Compose still
//! interprets every argument, loads the project and controls the terminal.

use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
};

fn plugin_path(resources: &Path) -> PathBuf {
    resources.join("cli-plugins").join("docker-compose.exe")
}

/// The caller has already checked the private Docker configuration. Require
/// the same resource directory as Start-WispFast and both original binaries.
pub(super) fn plugin(
    home: &Path,
    resources: &Path,
    docker: &Path,
    args: &[String],
) -> Option<PathBuf> {
    if !supported(args) || !resources.is_absolute() {
        return None;
    }
    // Source builds use dist/bin. The MSI installs the Docker CLI alongside
    // the shell module, immediately above the same cli-plugins directory.
    let relative = docker.strip_prefix(resources).ok()?;
    if relative != Path::new("bin/docker.exe") && relative != Path::new("docker.exe") {
        return None;
    }

    #[derive(serde::Deserialize)]
    struct Profile {
        resources: PathBuf,
    }
    let file = File::open(home.join("fast-profile.json")).ok()?;
    if file.metadata().ok()?.len() > 64 * 1024 {
        return None;
    }
    let profile: Profile = serde_json::from_reader(BufReader::new(file)).ok()?;
    if profile.resources != resources {
        return None;
    }

    // Decline executables redirected outside the bundle, including through
    // a directory junction. Keep Docker's original path for the plugin.
    let plugin = plugin_path(resources);
    let root = resources.canonicalize().ok()?;
    (docker.is_file()
        && plugin.is_file()
        && docker.canonicalize().ok()? == root.join(relative)
        && plugin.canonicalize().ok()? == plugin_path(&root))
    .then_some(plugin)
}

fn name(value: &str, project: bool) -> bool {
    value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && value.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'-' | b'_')
                || (!project && (b == b'.' || b.is_ascii_uppercase()))
        })
}

fn local_file(value: &str) -> bool {
    let path = match value.as_bytes() {
        [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic() => &value[2..],
        _ => value,
    };
    // Let Compose resolve relative paths in the shell's working directory.
    !path.is_empty()
        && !path.starts_with('-')
        && !path.starts_with(r"\\")
        && !path.starts_with("//")
        && !path.contains(':')
}

pub(super) fn supported(args: &[String]) -> bool {
    let [kind, tail @ ..] = args else {
        return false;
    };
    if kind != "compose" || tail.iter().any(|arg| arg.contains('\0')) {
        return false;
    }
    let mut args = tail;
    let (mut project, mut file) = (false, false);
    while let [flag, value, rest @ ..] = args {
        match flag.as_str() {
            "-p" if !project && name(value, true) => project = true,
            "-f" if !file && local_file(value) => file = true,
            _ => break,
        }
        args = rest;
    }
    let mut words = args.iter().map(String::as_str);
    match words.next() {
        Some("up") => {
            let (mut detached, mut pull, mut wait) = (false, false, false);
            while let Some(flag) = words.next() {
                match flag {
                    "--detach" | "-d" if !detached => detached = true,
                    "--pull" if !pull && words.next() == Some("never") => pull = true,
                    "--wait" if !wait => wait = true,
                    _ => return false,
                }
            }
            detached
        }
        Some("down") => {
            let (mut volumes, mut timeout) = (false, false);
            while let Some(flag) = words.next() {
                match flag {
                    "--volumes" if !volumes => volumes = true,
                    "--timeout"
                        if !timeout && words.next().is_some_and(|s| s.parse::<u32>().is_ok()) =>
                    {
                        timeout = true
                    }
                    _ => return false,
                }
            }
            true
        }
        // exec stops parsing flags at SERVICE. Arguments after COMMAND are
        // guest input, including empty strings and flag-looking arguments.
        Some("exec") => {
            words.next() == Some("-T")
                && words.next().is_some_and(|s| name(s, false))
                && words
                    .next()
                    .is_some_and(|s| !s.is_empty() && !s.starts_with('-'))
        }
        Some("ps") => matches!(words.next(), None | Some("-q")) && words.next().is_none(),
        Some("config") => words.next().is_none(),
        _ => false,
    }
}
