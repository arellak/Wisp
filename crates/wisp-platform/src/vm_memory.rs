//! The host memory of the engine VM (ADR-012 §4): the working set of `vmmemWSL`. WSL runs all
//! distros in that one VM, so it includes the user's other distros.

use std::{io, time::Duration};

#[cfg(windows)]
const VMMEM_WSL: &str = "vmmemwsl";

/// Installed host RAM in bytes, independent of the shared WSL memory limit.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn host_memory() -> Option<u64> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the initialized structure has the required size and is exclusively borrowed.
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some(status.ullTotalPhys)
}

#[cfg(not(windows))]
pub fn host_memory() -> Option<u64> {
    None
}

/// A process's memory and CPU time as Windows reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessUsage {
    pub working_set: u64,
    /// User plus kernel time since the process started.
    pub cpu_time: Duration,
}

/// The `vmmemWSL` working set in bytes, or `None` while no WSL VM runs.
#[cfg(windows)]
pub fn vm_working_set() -> io::Result<Option<u64>> {
    win32::working_set_of(VMMEM_WSL)
}

#[cfg(not(windows))]
pub fn vm_working_set() -> io::Result<Option<u64>> {
    Ok(None)
}

/// The usage of the calling process.
#[cfg(windows)]
pub fn own_usage() -> io::Result<Option<ProcessUsage>> {
    win32::own_usage().map(Some)
}

#[cfg(not(windows))]
pub fn own_usage() -> io::Result<Option<ProcessUsage>> {
    Ok(None)
}

/// One entry of a snapshot of all processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe: String,
}

/// A process's memory and CPU time, with the private working set Task Manager shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessMemory {
    pub private_working_set: u64,
    pub working_set: u64,
    pub peak_working_set: u64,
    pub cpu_time: Duration,
}

/// Every process running now.
#[cfg(windows)]
pub fn list_processes() -> io::Result<Vec<ProcessEntry>> {
    win32::list_processes()
}

#[cfg(not(windows))]
pub fn list_processes() -> io::Result<Vec<ProcessEntry>> {
    Err(io::ErrorKind::Unsupported.into())
}

/// An open process, queried until it exits.
#[derive(Debug)]
pub struct ProcessHandle {
    #[cfg(windows)]
    handle: win32::OwnedHandle,
}

impl ProcessHandle {
    #[cfg(windows)]
    pub fn open(pid: u32) -> io::Result<Self> {
        win32::open_pid(pid).map(|handle| Self { handle })
    }

    #[cfg(not(windows))]
    pub fn open(_pid: u32) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(windows)]
    pub fn memory(&self) -> io::Result<ProcessMemory> {
        self.handle.memory()
    }

    #[cfg(not(windows))]
    pub fn memory(&self) -> io::Result<ProcessMemory> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(windows)]
    pub fn is_running(&self) -> bool {
        self.handle.is_running()
    }

    #[cfg(not(windows))]
    pub fn is_running(&self) -> bool {
        false
    }
}

/// Keeps a handle to `vmmemWSL` between readings, so only a new VM costs a process snapshot.
#[derive(Debug, Default)]
pub struct VmProcess {
    #[cfg(windows)]
    process: Option<win32::OwnedHandle>,
}

impl VmProcess {
    /// `None` while no WSL VM runs.
    #[cfg(windows)]
    pub fn usage(&mut self) -> io::Result<Option<ProcessUsage>> {
        if let Some(process) = &self.process
            && process.is_running()
            && let Ok(usage) = process.usage()
        {
            return Ok(Some(usage));
        }
        self.process = win32::open_process(VMMEM_WSL)?;
        self.process
            .as_ref()
            .map(win32::OwnedHandle::usage)
            .transpose()
    }

    #[cfg(not(windows))]
    pub fn usage(&mut self) -> io::Result<Option<ProcessUsage>> {
        Ok(None)
    }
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
    use std::{io, time::Duration};

    use windows::Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, STILL_ACTIVE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            ProcessStatus::{
                K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
            },
            Threading::{
                GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    };

    use super::{ProcessEntry, ProcessMemory, ProcessUsage};

    #[derive(Debug)]
    pub struct OwnedHandle(HANDLE);

    // SAFETY: a process handle is a kernel object reference that any thread may use or close.
    unsafe impl Send for OwnedHandle {}
    // SAFETY: the methods only pass the handle to thread-safe query functions.
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    impl OwnedHandle {
        pub fn is_running(&self) -> bool {
            let mut code = 0u32;
            unsafe { GetExitCodeProcess(self.0, &raw mut code) }.is_ok()
                && code == STILL_ACTIVE.0.cast_unsigned()
        }

        pub fn usage(&self) -> io::Result<ProcessUsage> {
            usage_of(self.0)
        }

        pub fn memory(&self) -> io::Result<ProcessMemory> {
            let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
            let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX2>())
                .map_err(io::Error::other)?;
            if !unsafe {
                K32GetProcessMemoryInfo(
                    self.0,
                    (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                    size,
                )
            }
            .as_bool()
            {
                return Err(io::Error::last_os_error());
            }
            Ok(ProcessMemory {
                private_working_set: counters.PrivateWorkingSetSize as u64,
                working_set: counters.WorkingSetSize as u64,
                peak_working_set: counters.PeakWorkingSetSize as u64,
                cpu_time: usage_of(self.0)?.cpu_time,
            })
        }
    }

    pub fn open_pid(pid: u32) -> io::Result<OwnedHandle> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }?;
        Ok(OwnedHandle(process))
    }

    pub fn list_processes() -> io::Result<Vec<ProcessEntry>> {
        let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?);
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).map_err(io::Error::other)?,
            ..PROCESSENTRY32W::default()
        };
        let mut processes = Vec::new();
        let mut next = unsafe { Process32FirstW(snapshot.0, &raw mut entry) };
        while next.is_ok() {
            processes.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                exe: exe_name(&entry),
            });
            next = unsafe { Process32NextW(snapshot.0, &raw mut entry) };
        }
        Ok(processes)
    }

    fn exe_name(entry: &PROCESSENTRY32W) -> String {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        String::from_utf16_lossy(&entry.szExeFile[..len])
    }

    fn working_set(process: HANDLE) -> io::Result<u64> {
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>()).map_err(io::Error::other)?;
        if !unsafe { K32GetProcessMemoryInfo(process, &raw mut counters, size) }.as_bool() {
            return Err(io::Error::last_os_error());
        }
        Ok(counters.WorkingSetSize as u64)
    }

    fn filetime(time: FILETIME) -> Duration {
        let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        Duration::from_nanos(ticks.saturating_mul(100))
    }

    fn usage_of(process: HANDLE) -> io::Result<ProcessUsage> {
        let (mut creation, mut exit, mut kernel, mut user) = Default::default();
        unsafe {
            GetProcessTimes(
                process,
                &raw mut creation,
                &raw mut exit,
                &raw mut kernel,
                &raw mut user,
            )
        }?;
        Ok(ProcessUsage {
            working_set: working_set(process)?,
            cpu_time: filetime(kernel) + filetime(user),
        })
    }

    pub fn own_usage() -> io::Result<ProcessUsage> {
        usage_of(unsafe { GetCurrentProcess() })
    }

    pub fn open_process(name: &str) -> io::Result<Option<OwnedHandle>> {
        let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?);
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).map_err(io::Error::other)?,
            ..PROCESSENTRY32W::default()
        };
        let mut next = unsafe { Process32FirstW(snapshot.0, &raw mut entry) };
        while next.is_ok() {
            if super::is_process(&exe_name(&entry), name) {
                let process = unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        entry.th32ProcessID,
                    )
                }?;
                return Ok(Some(OwnedHandle(process)));
            }
            next = unsafe { Process32NextW(snapshot.0, &raw mut entry) };
        }
        Ok(None)
    }

    pub fn working_set_of(name: &str) -> io::Result<Option<u64>> {
        open_process(name)?
            .map(|process| working_set(process.0))
            .transpose()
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
        VmProcess::default().usage().unwrap();
    }

    #[test]
    fn lists_and_reads_the_own_process() {
        let pid = std::process::id();
        let own = list_processes().unwrap();
        assert!(own.iter().any(|p| p.pid == pid && p.parent_pid != pid));
        let process = ProcessHandle::open(pid).unwrap();
        assert!(process.is_running());
        let memory = process.memory().unwrap();
        assert!(memory.private_working_set > 0);
        assert!(memory.working_set >= memory.private_working_set);
        assert!(memory.peak_working_set >= memory.working_set);
    }

    #[test]
    fn the_own_process_uses_memory_and_cpu() {
        let before = own_usage().unwrap().unwrap();
        let mut x = 0u64;
        for i in 0..20_000_000u64 {
            x = std::hint::black_box(x.wrapping_add(i));
        }
        let after = own_usage().unwrap().unwrap();
        assert!(before.working_set > 0);
        assert!(after.cpu_time >= before.cpu_time);
    }
}
