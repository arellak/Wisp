//! Starting wispd at login (#59) through the per-user `Run` key, which needs no admin rights
//! and shows up under Settings > Apps > Startup and in Task Manager. Windows records the
//! user's choice there in `Explorer\StartupApproved\Run`; Wisp reads it and never writes it.

#[cfg(windows)]
mod win32;

use std::{
    collections::HashMap,
    fmt, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde::Serialize;
use wisp_core::{ErrorCode, HasErrorCode};

pub const BACKGROUND_ARG: &str = "--background";
pub const NAME_ENV: &str = "WISP_AUTOSTART_NAME";
const DEFAULT_NAME: &str = "Wisp";
const TEST_PREFIX: &str = "WispTest-";

/// The name of Wisp's value under the `Run` key: `Wisp`, or a `WispTest-*` value for tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunValueName(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("refusing to use the Run value {0:?}: Wisp only owns \"Wisp\" and \"WispTest-*\"")]
pub struct ForeignRunValue(String);

impl HasErrorCode for ForeignRunValue {
    fn code(&self) -> ErrorCode {
        ErrorCode::InvalidArgument
    }
}

impl RunValueName {
    pub fn new(name: &str) -> Result<Self, ForeignRunValue> {
        let allowed = name == DEFAULT_NAME
            || name.strip_prefix(TEST_PREFIX).is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            });
        if allowed {
            Ok(Self(name.to_owned()))
        } else {
            Err(ForeignRunValue(name.to_owned()))
        }
    }

    /// `Wisp`, unless `WISP_AUTOSTART_NAME` names a test value.
    pub fn from_env() -> Result<Self, ForeignRunValue> {
        match std::env::var(NAME_ENV) {
            Ok(name) => Self::new(&name),
            Err(_) => Ok(Self::default()),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_test(&self) -> bool {
        self.0.starts_with(TEST_PREFIX)
    }
}

impl Default for RunValueName {
    fn default() -> Self {
        Self(DEFAULT_NAME.to_owned())
    }
}

impl fmt::Display for RunValueName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What Settings > Apps > Startup and Task Manager's Startup apps say about a `Run` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    /// The user never toggled it, so Windows runs it.
    Unset,
    Enabled,
    Disabled,
}

impl Approval {
    /// The first byte of the `StartupApproved` binary value: odd means turned off.
    pub fn from_flags(data: &[u8]) -> Self {
        match data.first() {
            Some(flags) if flags & 1 == 1 => Self::Disabled,
            Some(_) => Self::Enabled,
            None => Self::Unset,
        }
    }

    pub fn allows_start(self) -> bool {
        self != Self::Disabled
    }
}

/// A `Run` value as the registry holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunCommand {
    /// `REG_SZ`, which Wisp writes.
    Plain(String),
    /// `REG_EXPAND_SZ`, as installers and hand edits write it, with `%NAME%` for environment
    /// variables.
    Expandable(String),
}

impl RunCommand {
    pub fn raw(&self) -> &str {
        match self {
            Self::Plain(text) | Self::Expandable(text) => text,
        }
    }

    /// The command Windows runs: `%NAME%` of an expandable value replaced as
    /// `ExpandEnvironmentStrings` does, unknown names kept as they are.
    pub fn expand(&self, lookup: impl Fn(&str) -> Option<String>) -> String {
        match self {
            Self::Plain(text) => text.clone(),
            Self::Expandable(text) => expand_variables(text, lookup),
        }
    }
}

fn expand_variables(text: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            rest = &rest[start..];
            break;
        };
        match (end > 0).then(|| lookup(&after[..end])).flatten() {
            Some(value) => {
                out.push_str(&value);
                rest = &after[end + 1..];
            }
            None => {
                out.push('%');
                out.push_str(&after[..end]);
                rest = &after[end..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The per-user `Run` key and its `StartupApproved` state.
pub trait RunKey: Send + Sync {
    /// The command of the value, expanded when it is a `REG_EXPAND_SZ`.
    fn command(&self, name: &RunValueName) -> io::Result<Option<String>>;
    fn set_command(&self, name: &RunValueName, command: &str) -> io::Result<()>;
    /// `false` when there was no value.
    fn remove(&self, name: &RunValueName) -> io::Result<bool>;
    fn approval(&self, name: &RunValueName) -> io::Result<Approval>;
}

/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
#[derive(Debug, Clone, Copy, Default)]
pub struct UserRunKey;

impl RunKey for UserRunKey {
    fn command(&self, name: &RunValueName) -> io::Result<Option<String>> {
        #[cfg(windows)]
        {
            Ok(win32::run_command(name.as_str())?
                .map(|command| command.expand(|var| std::env::var(var).ok())))
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Ok(None)
        }
    }

    fn set_command(&self, name: &RunValueName, command: &str) -> io::Result<()> {
        #[cfg(windows)]
        {
            win32::set_run_command(name.as_str(), command)
        }
        #[cfg(not(windows))]
        {
            let _ = (name, command);
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    fn remove(&self, name: &RunValueName) -> io::Result<bool> {
        #[cfg(windows)]
        {
            win32::remove_run_command(name.as_str())
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Ok(false)
        }
    }

    fn approval(&self, name: &RunValueName) -> io::Result<Approval> {
        #[cfg(windows)]
        {
            win32::startup_approved(name.as_str()).map(|data| match data {
                Some(data) => Approval::from_flags(&data),
                None => Approval::Unset,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Ok(Approval::Unset)
        }
    }
}

#[derive(Debug, Default)]
struct MemoryValues {
    commands: HashMap<String, RunCommand>,
    approval: HashMap<String, Vec<u8>>,
    environment: HashMap<String, String>,
}

/// A `Run` key in memory, with an environment of its own to expand values in, for tests.
/// Clones share their values.
#[derive(Debug, Clone, Default)]
pub struct MemoryRunKey(Arc<Mutex<MemoryValues>>);

impl MemoryRunKey {
    fn values(&self) -> MutexGuard<'_, MemoryValues> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn with_command(name: &str, command: &str) -> Self {
        Self::with_value(name, RunCommand::Plain(command.to_owned()))
    }

    pub fn with_value(name: &str, command: RunCommand) -> Self {
        let key = Self::default();
        key.values().commands.insert(name.to_owned(), command);
        key
    }

    /// An environment variable for expanding `REG_EXPAND_SZ` values; names ignore case.
    pub fn set_variable(&self, name: &str, value: &str) {
        self.values()
            .environment
            .insert(name.to_ascii_uppercase(), value.to_owned());
    }

    /// The stored text, not expanded.
    pub fn command_of(&self, name: &str) -> Option<String> {
        self.value_of(name).map(|command| command.raw().to_owned())
    }

    pub fn value_of(&self, name: &str) -> Option<RunCommand> {
        self.values().commands.get(name).cloned()
    }

    /// Stores `StartupApproved` bytes as Settings > Apps > Startup writes them.
    pub fn set_approval_flags(&self, name: &str, data: &[u8]) {
        self.values()
            .approval
            .insert(name.to_owned(), data.to_vec());
    }

    pub fn approval_flags(&self, name: &str) -> Option<Vec<u8>> {
        self.values().approval.get(name).cloned()
    }
}

impl RunKey for MemoryRunKey {
    fn command(&self, name: &RunValueName) -> io::Result<Option<String>> {
        let values = self.values();
        Ok(values.commands.get(name.as_str()).map(|command| {
            command.expand(|var| values.environment.get(&var.to_ascii_uppercase()).cloned())
        }))
    }

    fn set_command(&self, name: &RunValueName, command: &str) -> io::Result<()> {
        self.values().commands.insert(
            name.as_str().to_owned(),
            RunCommand::Plain(command.to_owned()),
        );
        Ok(())
    }

    fn remove(&self, name: &RunValueName) -> io::Result<bool> {
        Ok(self.values().commands.remove(name.as_str()).is_some())
    }

    fn approval(&self, name: &RunValueName) -> io::Result<Approval> {
        Ok(match self.values().approval.get(name.as_str()) {
            Some(data) => Approval::from_flags(data),
            None => Approval::Unset,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AutostartError {
    #[error("cannot {action} the login entry {name} under HKCU\\…\\Run: {source}")]
    Registry {
        action: &'static str,
        name: RunValueName,
        #[source]
        source: io::Error,
    },
    #[error("cannot register {}: the file does not exist", .0.display())]
    MissingExe(PathBuf),
}

impl HasErrorCode for AutostartError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Registry { .. } => ErrorCode::Io,
            Self::MissingExe(_) => ErrorCode::NotFound,
        }
    }
}

/// Whom an existing `Run` value starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// This wispd, with the current arguments.
    This,
    /// This wispd, with other arguments (an older Wisp wrote it).
    ThisOutdated,
    /// Another wispd that exists, e.g. a second install.
    Other,
    /// A program that no longer exists: Wisp was moved or removed.
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Registered {
    pub command: String,
    pub exe: PathBuf,
    pub target: Target,
    pub approval: Approval,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutostartStatus {
    pub name: String,
    pub registered: Option<Registered>,
}

impl AutostartStatus {
    /// Windows will start this wispd at the next login.
    pub fn starts_this(&self) -> bool {
        self.registered
            .as_ref()
            .is_some_and(|r| r.target == Target::This && r.approval.allows_start())
    }

    pub fn disabled_by_user(&self) -> bool {
        self.registered
            .as_ref()
            .is_some_and(|r| r.approval == Approval::Disabled)
    }
}

/// What [`Autostart::repair`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repair {
    Unchanged,
    Updated { previous: String },
    Removed { previous: String },
}

/// Wisp's `Run` value for one wispd executable.
#[derive(Debug, Clone)]
pub struct Autostart<K> {
    key: K,
    name: RunValueName,
    exe: PathBuf,
}

impl<K: RunKey> Autostart<K> {
    pub fn new(key: K, name: RunValueName, exe: PathBuf) -> Self {
        Self { key, name, exe }
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// The command line Windows runs at login: the quoted path and `--background`.
    pub fn command(&self) -> String {
        format!("\"{}\" {BACKGROUND_ARG}", self.exe.display())
    }

    fn registry(&self, action: &'static str) -> impl FnOnce(io::Error) -> AutostartError + '_ {
        move |source| AutostartError::Registry {
            action,
            name: self.name.clone(),
            source,
        }
    }

    pub fn status(&self) -> Result<AutostartStatus, AutostartError> {
        let registered = match self
            .key
            .command(&self.name)
            .map_err(self.registry("read"))?
        {
            Some(command) => {
                let exe = program_of(&command);
                let target = if !exe.is_file() {
                    Target::Missing
                } else if !same_path(&exe, &self.exe) {
                    Target::Other
                } else if command == self.command() {
                    Target::This
                } else {
                    Target::ThisOutdated
                };
                let approval = self
                    .key
                    .approval(&self.name)
                    .map_err(self.registry("read the startup state of"))?;
                Some(Registered {
                    command,
                    exe,
                    target,
                    approval,
                })
            }
            None => None,
        };
        Ok(AutostartStatus {
            name: self.name.to_string(),
            registered,
        })
    }

    /// Registers this wispd. A value the user turned off in Settings stays off.
    pub fn enable(&self) -> Result<AutostartStatus, AutostartError> {
        if !self.exe.is_file() {
            return Err(AutostartError::MissingExe(self.exe.clone()));
        }
        self.key
            .set_command(&self.name, &self.command())
            .map_err(self.registry("write"))?;
        self.status()
    }

    /// `false` when nothing was registered.
    pub fn disable(&self) -> Result<bool, AutostartError> {
        self.key.remove(&self.name).map_err(self.registry("remove"))
    }

    /// At wispd's start: points a value whose program is gone, or that this wispd wrote with
    /// other arguments, at this wispd, or removes it when `wanted` is off. Never creates a
    /// value and never touches one that starts another existing wispd.
    pub fn repair(&self, wanted: bool) -> Result<Repair, AutostartError> {
        let Some(registered) = self.status()?.registered else {
            return Ok(Repair::Unchanged);
        };
        let previous = registered.command;
        match (registered.target, wanted) {
            (Target::Other, _) | (Target::This, true) => Ok(Repair::Unchanged),
            (Target::Missing | Target::ThisOutdated, true) => {
                if !self.exe.is_file() {
                    return Ok(Repair::Unchanged);
                }
                self.key
                    .set_command(&self.name, &self.command())
                    .map_err(self.registry("update"))?;
                Ok(Repair::Updated { previous })
            }
            (Target::This | Target::ThisOutdated | Target::Missing, false) => {
                self.disable()?;
                Ok(Repair::Removed { previous })
            }
        }
    }
}

/// The program a `Run` command starts: the quoted first token, or, unquoted, everything up to
/// `.exe` as `CreateProcess` would try it, or up to the first space.
pub fn program_of(command: &str) -> PathBuf {
    let command = command.trim_start();
    if let Some(rest) = command.strip_prefix('"') {
        let end = rest.find('"').unwrap_or(rest.len());
        return PathBuf::from(&rest[..end]);
    }
    let lower = command.to_ascii_lowercase();
    let end = lower
        .find(".exe")
        .map(|i| i + ".exe".len())
        .or_else(|| command.find(char::is_whitespace))
        .unwrap_or(command.len());
    PathBuf::from(&command[..end])
}

fn same_path(a: &Path, b: &Path) -> bool {
    let normalize = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
    normalize(a) == normalize(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Install {
        _dir: tempfile::TempDir,
        exe: PathBuf,
    }

    fn install(dir_name: &str) -> Install {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(dir_name);
        std::fs::create_dir_all(&folder).unwrap();
        let exe = folder.join("wispd.exe");
        std::fs::write(&exe, b"").unwrap();
        Install { _dir: dir, exe }
    }

    fn autostart(key: &MemoryRunKey, exe: &Path) -> Autostart<MemoryRunKey> {
        Autostart::new(key.clone(), RunValueName::default(), exe.to_path_buf())
    }

    #[test]
    fn only_wisp_and_test_values_are_accepted() {
        assert_eq!(RunValueName::default().as_str(), "Wisp");
        assert!(RunValueName::new("Wisp").is_ok());
        assert!(RunValueName::new("WispTest-autostart_1").is_ok());
        for foreign in ["", "WispTest-", "Docker Desktop", "WispTest-a b", "wisp"] {
            assert!(RunValueName::new(foreign).is_err(), "{foreign:?}");
        }
    }

    #[test]
    fn the_command_quotes_the_path_and_starts_in_the_background() {
        let key = MemoryRunKey::default();
        let start = autostart(&key, Path::new(r"C:\Program Files\Wisp\wispd.exe"));
        assert_eq!(
            start.command(),
            r#""C:\Program Files\Wisp\wispd.exe" --background"#,
        );
    }

    #[test]
    fn the_program_is_read_back_from_quoted_and_unquoted_commands() {
        for (command, program) in [
            (
                r#""C:\Program Files\Wisp\wispd.exe" --background"#,
                r"C:\Program Files\Wisp\wispd.exe",
            ),
            (r#"  "C:\a b\wispd.exe""#, r"C:\a b\wispd.exe"),
            (
                r"C:\Program Files\Wisp\WISPD.EXE --background",
                r"C:\Program Files\Wisp\WISPD.EXE",
            ),
            (r"C:\tools\wispd --background", r"C:\tools\wispd"),
            (r"C:\tools\wispd", r"C:\tools\wispd"),
        ] {
            assert_eq!(program_of(command), PathBuf::from(program), "{command}");
        }
    }

    #[test]
    fn approval_follows_the_low_bit_of_the_first_byte() {
        assert_eq!(Approval::from_flags(&[]), Approval::Unset);
        assert_eq!(Approval::from_flags(&[2, 0, 0, 0]), Approval::Enabled);
        assert_eq!(Approval::from_flags(&[6]), Approval::Enabled);
        assert_eq!(
            Approval::from_flags(&[3, 0, 0, 0, 1, 2]),
            Approval::Disabled,
        );
        assert_eq!(Approval::from_flags(&[7]), Approval::Disabled);
        assert!(Approval::Unset.allows_start());
        assert!(!Approval::Disabled.allows_start());
    }

    #[test]
    fn enable_status_and_disable_round_trip() {
        let wisp = install("Wisp Apps");
        let key = MemoryRunKey::default();
        let start = autostart(&key, &wisp.exe);
        assert_eq!(start.status().unwrap().registered, None);

        let status = start.enable().unwrap();
        assert!(status.starts_this(), "{status:?}");
        assert_eq!(key.command_of("Wisp"), Some(start.command()));

        assert!(start.disable().unwrap());
        assert!(!start.disable().unwrap());
        assert_eq!(key.command_of("Wisp"), None);
    }

    #[test]
    fn enabling_a_missing_exe_is_refused() {
        let key = MemoryRunKey::default();
        let start = autostart(&key, Path::new(r"C:\nowhere\wispd.exe"));
        assert!(matches!(start.enable(), Err(AutostartError::MissingExe(_)),));
        assert_eq!(key.command_of("Wisp"), None);
    }

    #[test]
    fn a_value_the_user_turned_off_is_reported_and_left_alone() {
        let wisp = install("Wisp");
        let key = MemoryRunKey::default();
        key.set_approval_flags("Wisp", &[3, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9]);
        let start = autostart(&key, &wisp.exe);
        let status = start.enable().unwrap();
        assert!(status.disabled_by_user());
        assert!(!status.starts_this());
        assert_eq!(
            key.approval_flags("Wisp"),
            Some(vec![3, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9]),
        );
    }

    #[test]
    fn a_moved_exe_is_reregistered_at_the_new_place() {
        let wisp = install("new");
        let key = MemoryRunKey::with_command("Wisp", r#""C:\old place\wispd.exe" --background"#);
        let start = autostart(&key, &wisp.exe);
        let status = start.status().unwrap();
        assert_eq!(status.registered.unwrap().target, Target::Missing);

        assert_eq!(
            start.repair(true).unwrap(),
            Repair::Updated {
                previous: r#""C:\old place\wispd.exe" --background"#.to_owned(),
            },
        );
        assert_eq!(key.command_of("Wisp"), Some(start.command()));
        assert_eq!(start.repair(true).unwrap(), Repair::Unchanged);
    }

    #[test]
    fn a_stale_value_is_removed_when_autostart_is_off() {
        let wisp = install("new");
        let key = MemoryRunKey::with_command("Wisp", r"C:\gone\wispd.exe --background");
        let start = autostart(&key, &wisp.exe);
        assert!(matches!(
            start.repair(false).unwrap(),
            Repair::Removed { .. },
        ));
        assert_eq!(key.command_of("Wisp"), None);
    }

    #[test]
    fn an_outdated_command_of_this_exe_is_rewritten() {
        let wisp = install("Wisp");
        let key = MemoryRunKey::with_command("Wisp", &format!("\"{}\"", wisp.exe.display()));
        let start = autostart(&key, &wisp.exe);
        assert_eq!(
            start.status().unwrap().registered.unwrap().target,
            Target::ThisOutdated,
        );
        assert!(matches!(
            start.repair(true).unwrap(),
            Repair::Updated { .. },
        ));
        assert_eq!(key.command_of("Wisp"), Some(start.command()));
    }

    #[test]
    fn another_existing_wispd_is_never_touched() {
        let other = install("installed");
        let this = install("dev build");
        let command = format!("\"{}\" --background", other.exe.display());
        let key = MemoryRunKey::with_command("Wisp", &command);
        let start = autostart(&key, &this.exe);
        assert_eq!(
            start.status().unwrap().registered.unwrap().target,
            Target::Other,
        );
        for wanted in [true, false] {
            assert_eq!(start.repair(wanted).unwrap(), Repair::Unchanged);
        }
        assert_eq!(key.command_of("Wisp"), Some(command));
    }

    #[test]
    fn repair_never_creates_a_value() {
        let wisp = install("Wisp");
        let key = MemoryRunKey::default();
        let start = autostart(&key, &wisp.exe);
        assert_eq!(start.repair(true).unwrap(), Repair::Unchanged);
        assert_eq!(key.command_of("Wisp"), None);
    }

    #[test]
    fn variables_expand_as_expand_environment_strings_does() {
        let lookup = |name: &str| match name {
            "LOCALAPPDATA" => Some(r"C:\Users\alice\AppData\Local".to_owned()),
            "X" => Some("x".to_owned()),
            _ => None,
        };
        for (raw, expanded) in [
            (
                r#""%LOCALAPPDATA%\Wisp\wispd.exe" --background"#,
                r#""C:\Users\alice\AppData\Local\Wisp\wispd.exe" --background"#,
            ),
            ("%X%%X%", "xx"),
            ("100% %X%", "100% x"),
            (r"%MISSING%\%X%", r"%MISSING%\x"),
            ("%% %X", "%% %X"),
            ("no variables", "no variables"),
        ] {
            assert_eq!(
                RunCommand::Expandable(raw.to_owned()).expand(lookup),
                expanded,
                "{raw}",
            );
        }
        assert_eq!(RunCommand::Plain("%X%".to_owned()).expand(lookup), "%X%");
    }

    /// GH-101 TC-3: a `REG_EXPAND_SZ` value, as an installer writes it, is read and expanded.
    #[test]
    fn tc3_an_expandable_value_is_read_and_expanded() {
        let wisp = install("Wisp");
        let folder = wisp.exe.parent().unwrap();
        let key = MemoryRunKey::with_value(
            "Wisp",
            RunCommand::Expandable(r#""%WISP_TEST_DIR%\wispd.exe" --background"#.to_owned()),
        );
        key.set_variable("wisp_test_dir", &folder.display().to_string());
        let start = autostart(&key, &wisp.exe);
        let registered = start.status().unwrap().registered.unwrap();
        assert_eq!(registered.command, start.command());
        assert_eq!(registered.exe, wisp.exe);
        assert_eq!(registered.target, Target::This);
        assert_eq!(start.repair(true).unwrap(), Repair::Unchanged);
        assert!(matches!(
            key.value_of("Wisp"),
            Some(RunCommand::Expandable(_)),
        ));

        let moved = MemoryRunKey::with_value(
            "Wisp",
            RunCommand::Expandable(r"%WISP_TEST_DIR%\gone\wispd.exe --background".to_owned()),
        );
        moved.set_variable("WISP_TEST_DIR", &folder.display().to_string());
        let start = autostart(&moved, &wisp.exe);
        assert!(matches!(
            start.repair(true).unwrap(),
            Repair::Updated { .. },
        ));
        assert_eq!(
            moved.value_of("Wisp"),
            Some(RunCommand::Plain(start.command())),
        );
    }

    #[test]
    fn the_registered_exe_matches_regardless_of_case() {
        let wisp = install("Wisp");
        let upper = wisp.exe.to_string_lossy().to_uppercase();
        let key = MemoryRunKey::with_command("Wisp", &format!("\"{upper}\" --background"));
        let start = autostart(&key, &wisp.exe);
        assert_eq!(
            start.status().unwrap().registered.unwrap().target,
            Target::ThisOutdated,
        );
    }
}
