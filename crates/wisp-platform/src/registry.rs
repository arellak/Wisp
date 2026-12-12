//! Reading and writing string values under `HKEY_CURRENT_USER`. Wisp never writes `HKLM`.

use std::io;

/// A string value as the registry holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegText {
    /// `REG_SZ`.
    Plain(String),
    /// `REG_EXPAND_SZ`, with `%NAME%` for environment variables.
    Expandable(String),
}

impl RegText {
    pub fn raw(&self) -> &str {
        match self {
            Self::Plain(text) | Self::Expandable(text) => text,
        }
    }

    /// The same type with other text.
    pub fn with_raw(&self, text: String) -> Self {
        match self {
            Self::Plain(_) => Self::Plain(text),
            Self::Expandable(_) => Self::Expandable(text),
        }
    }

    /// What Windows reads: `%NAME%` of an expandable value replaced as
    /// `ExpandEnvironmentStrings` does, unknown names kept as they are.
    pub fn expand(&self, lookup: impl Fn(&str) -> Option<String>) -> String {
        match self {
            Self::Plain(text) => text.clone(),
            Self::Expandable(text) => expand_variables(text, lookup),
        }
    }
}

pub(crate) fn expand_variables(text: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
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

/// Whether `HKCU\<path>` exists. Read-only.
pub fn user_key_exists(path: &str) -> io::Result<bool> {
    #[cfg(windows)]
    {
        win32::key_exists(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(false)
    }
}

/// A string value under `HKCU\<path>`; `None` when the key or the value is missing.
pub fn read_user_text(path: &str, name: &str) -> io::Result<Option<RegText>> {
    #[cfg(windows)]
    {
        win32::read_text(path, name)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, name);
        Ok(None)
    }
}

#[cfg(windows)]
pub(crate) mod win32 {
    #![allow(unsafe_code)]

    use std::io;

    use windows::{
        Win32::{
            Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR},
            System::Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_ROUTINE_FLAGS, REG_SZ,
                REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegCloseKey,
                RegDeleteKeyValueW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW,
            },
        },
        core::HSTRING,
    };

    use super::RegText;

    pub fn os_error(status: WIN32_ERROR) -> io::Error {
        io::Error::from_raw_os_error(status.0.cast_signed())
    }

    /// The raw bytes and the type of an HKCU value of the given types; `None` when the key or
    /// value is missing.
    pub fn read(
        path: &str,
        name: &str,
        kind: REG_ROUTINE_FLAGS,
    ) -> io::Result<Option<(REG_VALUE_TYPE, Vec<u8>)>> {
        let path = HSTRING::from(path);
        let name = HSTRING::from(name);
        loop {
            let mut size = 0u32;
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    &path,
                    &name,
                    kind,
                    None,
                    None,
                    Some(&raw mut size),
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if status != ERROR_SUCCESS {
                return Err(os_error(status));
            }
            let mut buffer = vec![0u8; size as usize];
            let mut value_type = REG_VALUE_TYPE::default();
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    &path,
                    &name,
                    kind,
                    Some(&raw mut value_type),
                    Some(buffer.as_mut_ptr().cast()),
                    Some(&raw mut size),
                )
            };
            match status {
                ERROR_SUCCESS => {
                    buffer.truncate(size as usize);
                    return Ok(Some((value_type, buffer)));
                }
                ERROR_FILE_NOT_FOUND => return Ok(None),
                ERROR_MORE_DATA => {}
                status => return Err(os_error(status)),
            }
        }
    }

    /// `REG_SZ` or, unexpanded, `REG_EXPAND_SZ`; GH-101.
    pub fn read_text(path: &str, name: &str) -> io::Result<Option<RegText>> {
        let kinds = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        let Some((value_type, bytes)) = read(path, name, kinds)? else {
            return Ok(None);
        };
        let wide: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .take_while(|&c| c != 0)
            .collect();
        let text = String::from_utf16_lossy(&wide);
        Ok(Some(if value_type == REG_EXPAND_SZ {
            RegText::Expandable(text)
        } else {
            RegText::Plain(text)
        }))
    }

    pub fn write_text(path: &str, name: &str, value: &RegText) -> io::Result<()> {
        let value_type = match value {
            RegText::Plain(_) => REG_SZ,
            RegText::Expandable(_) => REG_EXPAND_SZ,
        };
        let data: Vec<u8> = value
            .raw()
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(path),
                &HSTRING::from(name),
                value_type.0,
                Some(data.as_ptr().cast()),
                u32::try_from(data.len()).map_err(io::Error::other)?,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(os_error(status));
        }
        Ok(())
    }

    /// `false` when there was no value.
    pub fn delete_value(path: &str, name: &str) -> io::Result<bool> {
        let status = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(path),
                &HSTRING::from(name),
            )
        };
        match status {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            status => Err(os_error(status)),
        }
    }

    pub fn key_exists(path: &str) -> io::Result<bool> {
        let mut key = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(path),
                None,
                KEY_READ,
                &raw mut key,
            )
        };
        match status {
            ERROR_SUCCESS => {
                let _ = unsafe { RegCloseKey(key) };
                Ok(true)
            }
            ERROR_FILE_NOT_FOUND => Ok(false),
            status => Err(os_error(status)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_raw_keeps_the_type() {
        assert_eq!(
            RegText::Expandable("a".to_owned()).with_raw("b".to_owned()),
            RegText::Expandable("b".to_owned()),
        );
        assert_eq!(
            RegText::Plain("a".to_owned()).with_raw("b".to_owned()),
            RegText::Plain("b".to_owned()),
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_missing_key_does_not_exist() {
        let path = format!(r"Software\WispTest-absent-{}", std::process::id());
        assert!(!user_key_exists(&path).unwrap());
        assert_eq!(read_user_text(&path, "value").unwrap(), None);
        assert!(user_key_exists("Software").unwrap());
    }
}
