#![allow(unsafe_code)]

use std::io;

use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR},
        System::Registry::{
            HKEY_CURRENT_USER, REG_ROUTINE_FLAGS, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
            RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
        },
    },
    core::HSTRING,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

fn os_error(status: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(status.0.cast_signed())
}

/// The raw bytes of an HKCU value of the given type; `None` when the key or value is missing.
fn read(path: &str, name: &str, kind: REG_ROUTINE_FLAGS) -> io::Result<Option<Vec<u8>>> {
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
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &path,
                &name,
                kind,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&raw mut size),
            )
        };
        match status {
            ERROR_SUCCESS => {
                buffer.truncate(size as usize);
                return Ok(Some(buffer));
            }
            ERROR_FILE_NOT_FOUND => return Ok(None),
            ERROR_MORE_DATA => {}
            status => return Err(os_error(status)),
        }
    }
}

pub(super) fn run_command(name: &str) -> io::Result<Option<String>> {
    let Some(bytes) = read(RUN, name, RRF_RT_REG_SZ)? else {
        return Ok(None);
    };
    let wide: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|&c| c != 0)
        .collect();
    Ok(Some(String::from_utf16_lossy(&wide)))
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
    read(STARTUP_APPROVED, name, RRF_RT_REG_BINARY)
}
