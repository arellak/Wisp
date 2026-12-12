use std::io;

use windows::Win32::System::Registry::RRF_RT_REG_BINARY;

use super::RunCommand;
use crate::registry::win32::{delete_value, read, read_text, write_text};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

pub(super) fn run_command(name: &str) -> io::Result<Option<RunCommand>> {
    read_text(RUN, name)
}

pub(super) fn set_run_command(name: &str, command: &str) -> io::Result<()> {
    write_text(RUN, name, &RunCommand::Plain(command.to_owned()))
}

pub(super) fn remove_run_command(name: &str) -> io::Result<bool> {
    delete_value(RUN, name)
}

pub(super) fn startup_approved(name: &str) -> io::Result<Option<Vec<u8>>> {
    Ok(read(STARTUP_APPROVED, name, RRF_RT_REG_BINARY)?.map(|(_, data)| data))
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows::{
        Win32::{
            Foundation::ERROR_SUCCESS,
            System::Registry::{
                HKEY_CURRENT_USER, REG_EXPAND_SZ, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ,
                RRF_RT_REG_SZ, RegDeleteTreeW, RegSetKeyValueW,
            },
        },
        core::HSTRING,
    };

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
