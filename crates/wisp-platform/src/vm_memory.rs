//! The host memory of the engine VM (ADR-012 §4): the working set of `vmmemWSL`. WSL runs all
//! distros in that one VM, so it includes the user's other distros.

use std::io;

#[cfg(windows)]
const VMMEM_WSL: &str = "vmmemwsl";

/// The `vmmemWSL` working set in bytes, or `None` while no WSL VM runs.
#[cfg(windows)]
pub fn vm_working_set() -> io::Result<Option<u64>> {
    win32::working_set_of(VMMEM_WSL)
}

#[cfg(not(windows))]
pub fn vm_working_set() -> io::Result<Option<u64>> {
    Ok(None)
}

#[cfg(windows)]
fn is_process(exe_file: &str, name: &str) -> bool {
    let stem = exe_file
        .strip_suffix(".exe")
        .or_else(|| exe_file.strip_suffix(".EXE"))
        .unwrap_or(exe_file);
    stem.eq_ignore_ascii_case(name)
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32 {
    use std::io;

    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    fn exe_name(entry: &PROCESSENTRY32W) -> String {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        String::from_utf16_lossy(&entry.szExeFile[..len])
    }

    pub fn working_set_of(name: &str) -> io::Result<Option<u64>> {
        let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?);
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).map_err(io::Error::other)?,
            ..PROCESSENTRY32W::default()
        };
        let mut next = unsafe { Process32FirstW(snapshot.0, &raw mut entry) };
        while next.is_ok() {
            if super::is_process(&exe_name(&entry), name) {
                let process = OwnedHandle(unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        entry.th32ProcessID,
                    )
                }?);
                let mut counters = PROCESS_MEMORY_COUNTERS::default();
                let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>())
                    .map_err(io::Error::other)?;
                if !unsafe { K32GetProcessMemoryInfo(process.0, &raw mut counters, size) }.as_bool()
                {
                    return Err(io::Error::last_os_error());
                }
                return Ok(Some(counters.WorkingSetSize as u64));
            }
            next = unsafe { Process32NextW(snapshot.0, &raw mut entry) };
        }
        Ok(None)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn matches_the_process_name_in_any_case() {
        assert!(is_process("vmmemWSL", VMMEM_WSL));
        assert!(is_process("VmmemWSL.exe", VMMEM_WSL));
        assert!(!is_process("vmmem", VMMEM_WSL));
        assert!(!is_process("vmmemWSL2", VMMEM_WSL));
    }

    #[test]
    fn reading_the_working_set_does_not_fail() {
        vm_working_set().unwrap();
    }
}
