#![allow(unsafe_code)]

use std::io;

use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR},
        System::Registry::{
            HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_ROUTINE_FLAGS, REG_SZ, REG_VALUE_TYPE,
            RRF_NOEXPAND, RRF_RT_REG_BINARY, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
            RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
        },
    },
    core::HSTRING,
};

use super::RunCommand;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

fn os_error(status: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(status.0.cast_signed())
}

/// The raw bytes and the type of an HKCU value of the given types; `None` when the key or value
/// is missing.
fn read(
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
pub(super) fn run_command(name: &str) -> io::Result<Option<RunCommand>> {
    let kinds = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let Some((value_type, bytes)) = read(RUN, name, kinds)? else {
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
        RunCommand::Expandable(text)
    } else {
        RunCommand::Plain(text)
    }))
}

pub(super) fn set_run_command(name: &str, command: &str) -> io::Result<()> {
    let data: Vec<u8> = command
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            u32::try_from(data.len()).map_err(io::Error::other)?,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(os_error(status));
    }
    Ok(())
}

pub(super) fn remove_run_command(name: &str) -> io::Result<bool> {
    let status =
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN), &HSTRING::from(name)) };
    match status {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND => Ok(false),
        status => Err(os_error(status)),
    }
}

pub(super) fn startup_approved(name: &str) -> io::Result<Option<Vec<u8>>> {
    Ok(read(STARTUP_APPROVED, name, RRF_RT_REG_BINARY)?.map(|(_, data)| data))
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows::Win32::System::Registry::{REG_EXPAND_SZ, RegDeleteTreeW};

    use super::*;

    /// Removes the scratch key even when an assertion fails.
    struct ScratchKey(String);

    impl Drop for ScratchKey {
        fn drop(&mut self) {
            let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(self.0.as_str())) };
        }
    }

    /// GH-101 TC-3 against the real registry, in a scratch key of its own instead of `Run`.
    #[test]
    #[ignore = "writes HKCU\\Software\\WispTest-*; run with --ignored"]
    fn expandable_values_are_read_unexpanded_with_their_type() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let key = ScratchKey(format!(r"Software\WispTest-{}-{nanos}", std::process::id(),));
        let data: Vec<u8> = "%SystemRoot%\\wispd.exe"
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key.0.as_str()),
                &HSTRING::from("value"),
                REG_EXPAND_SZ.0,
                Some(data.as_ptr().cast()),
                u32::try_from(data.len()).unwrap(),
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        let sz_only = read(&key.0, "value", RRF_RT_REG_SZ);
        eprintln!("RRF_RT_REG_SZ alone: {sz_only:?}");
        let (value_type, bytes) = read(
            &key.0,
            "value",
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
        )
        .unwrap()
        .unwrap();
        assert_eq!(value_type, REG_EXPAND_SZ);
        assert_eq!(bytes, data);
    }
}
