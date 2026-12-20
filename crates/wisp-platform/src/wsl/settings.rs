//! Shared WSL VM settings. A preview owns the exact file snapshot the user reviewed.
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SETTINGS: &[(&str, &str)] = &[
    ("wsl2", "memory"),
    ("wsl2", "processors"),
    ("wsl2", "swap"),
    ("wsl2", "networkingMode"),
    ("wsl2", "vmIdleTimeout"),
    ("experimental", "autoMemoryReclaim"),
    ("experimental", "hostAddressLoopback"),
];

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn valid(key: &str, value: &str) -> bool {
    if !value.is_ascii() || value.len() > 32 {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    match key {
        "memory" | "swap" => {
            let size = lower
                .strip_suffix("gb")
                .or_else(|| lower.strip_suffix("mb"));
            let Some(size) = size else {
                return key == "swap" && value == "0";
            };
            size.bytes().all(|c| c.is_ascii_digit())
                && size.parse::<u32>().is_ok_and(|n| n > 0 || key == "swap")
        }
        "processors" => {
            value.bytes().all(|c| c.is_ascii_digit()) && value.parse::<u32>().is_ok_and(|n| n > 0)
        }
        "vmIdleTimeout" => {
            value == "-1"
                || (value.bytes().all(|c| c.is_ascii_digit()) && value.parse::<i32>().is_ok())
        }
        "networkingMode" => matches!(lower.as_str(), "nat" | "mirrored" | "none" | "virtioproxy"),
        "autoMemoryReclaim" => matches!(lower.as_str(), "disabled" | "gradual" | "dropcache"),
        "hostAddressLoopback" => matches!(lower.as_str(), "true" | "false"),
        _ => false,
    }
}

fn profile() -> io::Result<PathBuf> {
    let path = env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| invalid("USERPROFILE is unavailable"))?;
    Ok(path.join(".wslconfig"))
}

fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() || meta.len() > 1024 * 1024 => {
            Err(invalid("expected a regular .wslconfig of at most 1 MiB"))
        }
        Ok(_) => fs::read_to_string(path).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn content(line: &str) -> &str {
    line.split(['#', ';']).next().unwrap_or_default().trim()
}

fn section(line: &str) -> Option<&str> {
    content(line)
        .strip_prefix('[')?
        .strip_suffix(']')
        .map(str::trim)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    pub summary: String,
    /// The requested mode. WSL may fall back to another mode at runtime.
    pub networking_mode: Option<String>,
    pub host_address_loopback: Option<bool>,
}

pub fn inspect() -> io::Result<Settings> {
    let text = read(&profile()?)?.unwrap_or_default();
    Ok(describe(&text))
}

pub fn summary() -> io::Result<String> {
    inspect().map(|settings| settings.summary)
}

fn describe(text: &str) -> Settings {
    let text = text.trim_start_matches('\u{feff}');
    let mut networking_mode = None;
    let mut group = "";
    let mut settings = Vec::new();
    for line in text.lines() {
        if let Some(name) = section(line) {
            group = name;
        } else if let Some((key, raw)) = content(line).split_once('=')
            && let Some(&(_, name)) = SETTINGS
                .iter()
                .find(|(s, k)| group.eq_ignore_ascii_case(s) && key.trim().eq_ignore_ascii_case(k))
        {
            // Diagnostics may be shared. Never echo arbitrary values from the profile.
            let value = if valid(name, raw.trim()) {
                raw.trim()
            } else {
                "<unrecognized>"
            };
            if name == "networkingMode" {
                networking_mode = Some(value.to_ascii_lowercase());
            }
            settings.push(format!("{name}={value}"));
        }
    }
    let summary = if settings.is_empty() {
        "No shared VM overrides detected for Wisp".to_owned()
    } else {
        settings.join(", ")
    };
    Settings {
        summary,
        networking_mode,
        host_address_loopback: super::network::parse_host_address_loopback(text),
    }
}

pub struct Preview {
    path: PathBuf,
    original: Option<String>,
    updated: String,
    diff: String,
}

pub struct Confirmed(Preview);

impl Preview {
    pub fn new(key: &str, value: &str) -> io::Result<Self> {
        Self::at(profile()?, key, value)
    }

    fn at(path: PathBuf, key: &str, value: &str) -> io::Result<Self> {
        let &(group, name) = SETTINGS
            .iter()
            .find(|(_, k)| key.eq_ignore_ascii_case(k))
            .ok_or_else(|| invalid("unsupported WSL setting"))?;
        if !valid(name, value) {
            return Err(invalid("invalid WSL setting value"));
        }
        let original = read(&path)?;
        let text = original.as_deref().unwrap_or_default();
        if text.contains('\0') {
            return Err(invalid("expected UTF-8 .wslconfig"));
        }
        let mut updated = text.to_owned();
        let body = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut offset = text.len() - body.len();
        let mut inside = false;
        let mut insert = None;
        let mut replace = None;
        for line in body.split_inclusive('\n') {
            if let Some(s) = section(line) {
                inside = group.eq_ignore_ascii_case(s);
                if inside {
                    if insert.is_some() {
                        return Err(invalid("duplicate WSL section, edit manually"));
                    }
                    insert = Some(offset + line.len());
                }
            } else if inside
                && let Some((k, raw)) = line.split_once('=')
                && k.trim().eq_ignore_ascii_case(name)
            {
                if replace.is_some() {
                    return Err(invalid("duplicate WSL setting, edit manually"));
                }
                let old = content(raw);
                let start =
                    offset + k.len() + 1 + (raw.len() - raw.trim_start_matches([' ', '\t']).len());
                replace = Some((start, old));
            }
            offset += line.len();
        }
        let mut diff = format!("[{group}]\n");
        if let Some((start, old)) = replace {
            if old.is_empty() || old.chars().any(char::is_control) || !raw_matches(text, start, old)
            {
                return Err(invalid("malformed WSL setting, edit manually"));
            }
            updated.replace_range(start..start + old.len(), value);
            diff.push_str(&format!("- {name}={old}\n"));
        } else {
            let at = insert.unwrap_or(text.len());
            let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
            let mut add = String::new();
            if !body.is_empty() && !text[..at].ends_with('\n') {
                add.push_str(nl);
            }
            if insert.is_none() {
                add.push_str(&format!("[{group}]{nl}"));
            }
            add.push_str(&format!("{name}={value}{nl}"));
            updated.insert_str(at, &add);
        }
        diff.push_str(&format!("+ {name}={value}"));
        Ok(Self {
            path,
            original,
            updated,
            diff,
        })
    }

    pub fn diff(&self) -> &str {
        &self.diff
    }

    pub fn confirm(self, answer: &str) -> Option<Confirmed> {
        (answer.trim_end_matches(['\r', '\n']) == "APPLY"
            && self.original.as_deref() != Some(self.updated.as_str()))
        .then_some(Confirmed(self))
    }
}

fn raw_matches(text: &str, start: usize, old: &str) -> bool {
    text.get(start..).is_some_and(|s| s.starts_with(old))
}

pub fn apply(change: Confirmed) -> io::Result<Option<PathBuf>> {
    apply_with_pause(change, std::thread::sleep)
}

#[derive(Debug, thiserror::Error)]
#[error("could not {operation} ({source})")]
struct EditError {
    operation: String,
    source: io::Error,
}

fn context(operation: impl Into<String>) -> impl FnOnce(io::Error) -> io::Error {
    move |source| {
        io::Error::new(
            source.kind(),
            EditError {
                operation: operation.into(),
                source,
            },
        )
    }
}

fn apply_with_pause(
    Confirmed(edit): Confirmed,
    mut pause: impl FnMut(Duration),
) -> io::Result<Option<PathBuf>> {
    // A Windows reader can permit reads but block a rename. Share one wait
    // budget across both snapshot checks and every replacement attempt.
    let mut delays = [10, 20, 40, 80, 160].into_iter();
    let mut retry = |error: &io::Error| {
        // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
        if cfg!(windows)
            && matches!(error.raw_os_error(), Some(5 | 32 | 33))
            && let Some(ms) = delays.next()
        {
            pause(Duration::from_millis(ms));
            return true;
        }
        false
    };
    let mut verify_and_replace = |staged: Option<&Path>| loop {
        let current = match read(&edit.path) {
            Err(error) if retry(&error) => continue,
            result => result.map_err(context("read .wslconfig"))?,
        };
        if current != edit.original {
            return Err(invalid(".wslconfig changed since preview, review again"));
        }
        let Some(staged) = staged else {
            return Ok(());
        };
        match fs::rename(staged, &edit.path) {
            Err(error) if retry(&error) => continue,
            result => return result.map_err(context("replace .wslconfig")),
        }
    };
    verify_and_replace(None)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let sibling = |kind: &str| {
        edit.path
            .with_file_name(format!(".wslconfig.wisp-{kind}-{stamp}"))
    };
    let backup = if let Some(original) = &edit.original {
        let path = sibling("backup");
        write_new(&path, original).map_err(context("write .wslconfig backup"))?;
        Some(path)
    } else {
        None
    };
    let temp = sibling("tmp");
    write_new(&temp, &edit.updated).map_err(context("stage .wslconfig"))?;
    let result = if edit.original.is_none() {
        fs::hard_link(&temp, &edit.path).map_err(context("create .wslconfig"))
    } else {
        verify_and_replace(Some(&temp))
    };
    if result.is_err() || edit.original.is_none() {
        remove_staged(&temp, result)?;
    }
    Ok(backup)
}

#[derive(Debug, thiserror::Error)]
#[error("{source}. Could not remove {name} ({cleanup})")]
struct CleanupError {
    source: io::Error,
    name: String,
    cleanup: io::Error,
}

fn remove_staged(path: &Path, result: io::Result<()>) -> io::Result<()> {
    let Err(cleanup) = fs::remove_file(path) else {
        return result;
    };
    if cleanup.kind() == io::ErrorKind::NotFound {
        return result;
    }
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Err(match result {
        Err(source) => io::Error::new(
            source.kind(),
            CleanupError {
                source,
                name,
                cleanup,
            },
        ),
        // A successful create-only hard link already published the new settings.
        Ok(()) => context(format!("remove {name} after saving .wslconfig"))(cleanup),
    })
}

fn write_new(path: &Path, text: &str) -> io::Result<()> {
    let mut file = fs::File::create_new(path)?;
    if let Err(error) = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        return remove_staged(path, Err(error));
    }
    Ok(())
}

#[cfg(test)]
mod sharing_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_snapshot_can_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.ini");
        let preview = || Preview::at(path.clone(), "memory", "4GB").unwrap();
        for answer in ["", "yes", "apply", "APPLY later"] {
            assert!(preview().confirm(answer).is_none());
        }
        assert!(!path.exists());
        let stale = preview().confirm("APPLY").unwrap();
        let text = "\u{feff}# notes\r\n[wsl2]\r\n Memory = 2GB  ; keep\r\nunknown=5\r\n[else]\r\nmemory=1GB";
        fs::write(&path, text).unwrap();
        assert!(apply(stale).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        let edit = preview();
        assert_eq!(edit.diff(), "[wsl2]\n- memory=2GB\n+ memory=4GB");
        let backup = apply(edit.confirm("APPLY\r\n").unwrap()).unwrap().unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), text);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            text.replace("2GB", "4GB"),
        );
    }

    #[test]
    fn new_settings_stay_in_the_right_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.ini");
        let edit = |key, value| Preview::at(path.clone(), key, value);
        assert!(edit("processors", "2\nother=secret").is_err());
        assert!(edit("kernel", "other").is_err());
        apply(edit("swap", "0").unwrap().confirm("APPLY").unwrap()).unwrap();
        apply(
            edit("autoMemoryReclaim", "gradual")
                .unwrap()
                .confirm("APPLY")
                .unwrap(),
        )
        .unwrap();
        apply(edit("processors", "2").unwrap().confirm("APPLY").unwrap()).unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "[wsl2]\nprocessors=2\nswap=0\n[experimental]\nautoMemoryReclaim=gradual\n",
        );
    }

    #[test]
    fn host_network_settings_are_read_from_the_same_snapshot() {
        let values = describe(
            "\u{feff}[WSL2]\nnetworkingMode=NAT\nnetworkingMode=Mirrored # test\n[experimental]\nhostAddressLoopback=true",
        );
        assert_eq!(values.networking_mode.as_deref(), Some("mirrored"));
        assert_eq!(values.host_address_loopback, Some(true));
        let unknown = describe("[wsl2]\nnetworkingMode=secret");
        assert!(!format!("{unknown:?}").contains("secret"));
    }

    #[test]
    fn summary_does_not_disclose_other_keys_or_free_text() {
        assert_eq!(
            describe("[wsl2]\nprocessors=4\nswapFile=private\nmemory=secret\n[other]\nswap=1GB")
                .summary,
            "processors=4, memory=<unrecognized>",
        );
    }
}
