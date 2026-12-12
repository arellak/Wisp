//! The user `PATH` in `HKCU\Environment`, where the MSI puts Wisp's `bin` folder (GH-58).

use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde::Serialize;
use wisp_core::{ErrorCode, HasErrorCode};

use crate::registry::RegText;

pub const ENVIRONMENT_KEY: &str = "Environment";
pub const PATH_VALUE: &str = "Path";

/// The user `PATH` value.
pub trait PathKey: Send + Sync {
    fn read(&self) -> io::Result<Option<RegText>>;
    fn write(&self, value: &RegText) -> io::Result<()>;
    /// `false` when there was no value.
    fn remove(&self) -> io::Result<bool>;
}

/// `HKCU\Environment\Path`. Changes are announced to running programs, as the System
/// Properties dialog does, so new terminals see them.
#[derive(Debug, Clone, Copy, Default)]
pub struct UserPathKey;

impl PathKey for UserPathKey {
    fn read(&self) -> io::Result<Option<RegText>> {
        crate::registry::read_user_text(ENVIRONMENT_KEY, PATH_VALUE)
    }

    fn write(&self, value: &RegText) -> io::Result<()> {
        #[cfg(windows)]
        {
            crate::registry::win32::write_text(ENVIRONMENT_KEY, PATH_VALUE, value)?;
            win32::announce_change();
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = value;
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    fn remove(&self) -> io::Result<bool> {
        #[cfg(windows)]
        {
            let removed = crate::registry::win32::delete_value(ENVIRONMENT_KEY, PATH_VALUE)?;
            win32::announce_change();
            Ok(removed)
        }
        #[cfg(not(windows))]
        {
            Ok(false)
        }
    }
}

/// A user `PATH` in memory, for tests. Clones share the value.
#[derive(Debug, Clone, Default)]
pub struct MemoryPathKey(Arc<Mutex<Option<RegText>>>);

impl MemoryPathKey {
    pub fn with_value(value: RegText) -> Self {
        Self(Arc::new(Mutex::new(Some(value))))
    }

    pub fn value(&self) -> Option<RegText> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<RegText>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PathKey for MemoryPathKey {
    fn read(&self) -> io::Result<Option<RegText>> {
        Ok(self.value())
    }

    fn write(&self, value: &RegText) -> io::Result<()> {
        *self.lock() = Some(value.clone());
        Ok(())
    }

    fn remove(&self) -> io::Result<bool> {
        Ok(self.lock().take().is_some())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("cannot {action} the user PATH in HKCU\\Environment: {source}")]
pub struct PathKeyError {
    action: &'static str,
    #[source]
    source: io::Error,
}

impl HasErrorCode for PathKeyError {
    fn code(&self) -> ErrorCode {
        ErrorCode::Io
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum PathRemoval {
    Unchanged,
    Removed { entries: Vec<String> },
}

/// Compares directories the way Windows does: case-insensitive, with either separator,
/// without quotes and without a trailing separator.
fn normalize(dir: &str) -> String {
    dir.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// The entries of `value` that name one of `dirs`. `%NAME%` in an expandable value is
/// expanded with `lookup` first.
pub fn matching_entries(
    value: &RegText,
    dirs: &[PathBuf],
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let wanted: Vec<String> = dirs
        .iter()
        .map(|dir| normalize(&dir.to_string_lossy()))
        .collect();
    value
        .raw()
        .split(';')
        .filter(|entry| {
            let expanded = value.with_raw((*entry).to_owned()).expand(&lookup);
            let entry = normalize(&expanded);
            !entry.is_empty() && wanted.contains(&entry)
        })
        .map(str::to_owned)
        .collect()
}

/// Takes the entries that name one of `dirs` out of the user `PATH` and keeps every other
/// entry, its order and the value's type. A value left without entries is deleted.
pub fn remove_dirs(
    key: &impl PathKey,
    dirs: &[PathBuf],
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<PathRemoval, PathKeyError> {
    let error = |action| move |source| PathKeyError { action, source };
    let Some(value) = key.read().map_err(error("read"))? else {
        return Ok(PathRemoval::Unchanged);
    };
    let entries = matching_entries(&value, dirs, &lookup);
    if entries.is_empty() {
        return Ok(PathRemoval::Unchanged);
    }
    let kept: Vec<&str> = value
        .raw()
        .split(';')
        .filter(|entry| !entries.iter().any(|removed| removed == entry))
        .collect();
    if kept.iter().all(|entry| entry.trim().is_empty()) {
        key.remove().map_err(error("remove"))?;
    } else {
        key.write(&value.with_raw(kept.join(";")))
            .map_err(error("write"))?;
    }
    Ok(PathRemoval::Removed { entries })
}

#[cfg(windows)]
mod win32 {
    #![allow(unsafe_code)]

    use windows::{
        Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::WindowsAndMessaging::{
                HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
            },
        },
        core::HSTRING,
    };

    use super::ENVIRONMENT_KEY;

    /// Best effort: a program that does not answer within the timeout picks the change up later.
    pub fn announce_change() {
        let area = HSTRING::from(ENVIRONMENT_KEY);
        let _ = unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                WPARAM(0),
                LPARAM(area.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                5000,
                None,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIN: &str = r"C:\Users\me\AppData\Local\Wisp\bin";

    fn lookup(name: &str) -> Option<String> {
        (name.eq_ignore_ascii_case("LOCALAPPDATA")).then(|| r"C:\Users\me\AppData\Local".to_owned())
    }

    fn dirs() -> Vec<PathBuf> {
        vec![PathBuf::from(BIN)]
    }

    #[test]
    fn only_wisps_entries_go_and_the_rest_keeps_its_order_and_type() {
        let key = MemoryPathKey::with_value(RegText::Expandable(format!(
            r"{BIN}\;%USERPROFILE%\bin;C:\Tools;c:/users/me/appdata/local/wisp/bin;C:\Program Files\Docker\Docker\resources\bin",
        )));
        let removed = remove_dirs(&key, &dirs(), lookup).unwrap();
        assert_eq!(
            removed,
            PathRemoval::Removed {
                entries: vec![
                    format!(r"{BIN}\"),
                    "c:/users/me/appdata/local/wisp/bin".to_owned(),
                ],
            },
        );
        assert_eq!(
            key.value(),
            Some(RegText::Expandable(
                r"%USERPROFILE%\bin;C:\Tools;C:\Program Files\Docker\Docker\resources\bin"
                    .to_owned(),
            )),
        );
    }

    #[test]
    fn expandable_entries_match_after_expansion_and_plain_ones_do_not() {
        let entry = r"%LOCALAPPDATA%\Wisp\bin";
        let expandable = RegText::Expandable(format!(r"{entry};C:\Tools"));
        assert_eq!(matching_entries(&expandable, &dirs(), lookup), [entry]);
        let plain = RegText::Plain(format!(r"{entry};C:\Tools"));
        assert!(matching_entries(&plain, &dirs(), lookup).is_empty());
    }

    #[test]
    fn a_path_of_only_wisp_is_deleted() {
        let key = MemoryPathKey::with_value(RegText::Plain(format!("{BIN};")));
        assert!(matches!(
            remove_dirs(&key, &dirs(), lookup).unwrap(),
            PathRemoval::Removed { .. },
        ));
        assert_eq!(key.value(), None);
    }

    #[test]
    fn a_path_without_wisp_is_left_alone() {
        let original =
            RegText::Plain(r"C:\Wisp\binaries;C:\Users\me\AppData\Local\Wisp".to_owned());
        let key = MemoryPathKey::with_value(original.clone());
        assert_eq!(
            remove_dirs(&key, &dirs(), lookup).unwrap(),
            PathRemoval::Unchanged,
        );
        assert_eq!(key.value(), Some(original));
        let empty = MemoryPathKey::default();
        assert_eq!(
            remove_dirs(&empty, &dirs(), lookup).unwrap(),
            PathRemoval::Unchanged,
        );
        assert_eq!(normalize(r#""C:\A\B\""#), normalize("c:/a/b"));
    }
}
