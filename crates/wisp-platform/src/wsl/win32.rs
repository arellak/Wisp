#![allow(unsafe_code)]

use std::{io, os::windows::io::RawHandle};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE,
            WIN32_ERROR,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey,
                RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
            },
            Threading::{CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";

/// Run only after confirmation, on a dedicated thread. Wait for setup, never restart Windows.
pub fn install_wsl() -> io::Result<()> {
    use windows::{
        Win32::{
            Foundation::{ERROR_CANCELLED, ERROR_SUCCESS_REBOOT_REQUIRED, WAIT_OBJECT_0},
            System::{
                Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
                SystemInformation::GetSystemDirectoryW,
                Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
            },
            UI::{
                Shell::{
                    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
                    SHELLEXECUTEINFOW, ShellExecuteExW,
                },
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
        core::HRESULT,
    };

    // Neither PATH nor the working directory should choose the elevated executable.
    let mut system = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(Some(&mut system)) } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if len >= system.len() {
        return Err(io::Error::other("Windows system directory is too long"));
    }
    let mut program = system[..len].to_vec();
    program.extend("\\wsl.exe\0".encode_utf16());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: u32::try_from(size_of::<SHELLEXECUTEINFOW>()).map_err(io::Error::other)?,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: w!("--install --no-distribution"),
        lpDirectory: PCWSTR(system.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: both terminated strings live through the synchronous shell call.
    // Balance each successful COM initialization on this same thread.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let launched = unsafe { ShellExecuteExW(&raw mut info) };
    unsafe { CoUninitialize() };
    if let Err(error) = launched {
        if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        return Err(io::Error::other(error));
    }
    if info.hProcess.is_invalid() {
        return Err(io::Error::other("Windows did not return a setup process"));
    }
    let process = OwnedHandle(info.hProcess);
    // SAFETY: SEE_MASK_NOCLOSEPROCESS gives us ownership until the guard drops.
    if unsafe { WaitForSingleObject(process.0, INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 0;
    unsafe { GetExitCodeProcess(process.0, &raw mut code) }?;
    match WIN32_ERROR(code) {
        ERROR_SUCCESS | ERROR_SUCCESS_REBOOT_REQUIRED => Ok(()),
        ERROR_CANCELLED => Err(io::ErrorKind::Interrupted.into()),
        _ => Err(io::Error::other(format!("wsl.exe exited with code {code}"))),
    }
}

/// A job object that kills its processes when the last handle to it closes, so the engine's
/// `wsl.exe` dies with wispd even when wispd is killed.
#[derive(Debug)]
pub struct KillOnCloseJob(HANDLE);

// SAFETY: a job object handle may be used and closed from any thread.
unsafe impl Send for KillOnCloseJob {}
// SAFETY: as above; the handle is only read after construction.
unsafe impl Sync for KillOnCloseJob {}

impl KillOnCloseJob {
    /// Starts a synchronous command and its descendants in a private job. Keep
    /// the returned job alive until the process tree is no longer needed.
    pub fn spawn(mut command: std::process::Command) -> io::Result<(std::process::Child, Self)> {
        use std::os::windows::{io::AsRawHandle, process::CommandExt};

        let job = Self::new()?;
        // Preserve the console and inherited handles for interactive Docker sessions.
        let mut child = command.creation_flags(CREATE_SUSPENDED.0).spawn()?;
        if let Err(error) = job
            .assign(child.as_raw_handle())
            .and_then(|()| resume_process(child.id()))
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok((child, job))
    }

    fn new() -> io::Result<Self> {
        let job = Self(unsafe { CreateJobObjectW(None, PCWSTR::null()) }?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                u32::try_from(size_of_val(&limits)).map_err(io::Error::other)?,
            )
        }?;
        Ok(job)
    }

    fn assign(&self, process: RawHandle) -> io::Result<()> {
        unsafe { AssignProcessToJobObject(self.0, HANDLE(process)) }?;
        Ok(())
    }
}

impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Spawns `cmd` suspended, puts it into a fresh kill-on-close job and only then lets it run, so
/// no child of it can escape the job.
pub fn spawn_in_job(
    cmd: &mut tokio::process::Command,
    creation_flags: u32,
) -> io::Result<(tokio::process::Child, KillOnCloseJob)> {
    let job = KillOnCloseJob::new()?;
    cmd.creation_flags(creation_flags | CREATE_SUSPENDED.0);
    let mut child = cmd.spawn()?;
    let started = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("the process exited before it ran"))
        .and_then(|handle| job.assign(handle))
        .and_then(|()| {
            child
                .id()
                .ok_or_else(|| io::Error::other("the process has no id"))
        })
        .and_then(resume_process);
    if let Err(e) = started {
        let _ = child.start_kill();
        return Err(e);
    }
    Ok((child, job))
}

fn resume_process(pid: u32) -> io::Result<()> {
    let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }?);
    let mut entry = THREADENTRY32 {
        dwSize: u32::try_from(size_of::<THREADENTRY32>()).map_err(io::Error::other)?,
        ..THREADENTRY32::default()
    };
    let mut resumed = 0;
    let mut next = unsafe { Thread32First(snapshot.0, &raw mut entry) };
    while next.is_ok() {
        if entry.th32OwnerProcessID == pid {
            let thread = OwnedHandle(unsafe {
                OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID)
            }?);
            if unsafe { ResumeThread(thread.0) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            resumed += 1;
        }
        next = unsafe { Thread32Next(snapshot.0, &raw mut entry) };
    }
    if resumed == 0 {
        return Err(io::Error::other(format!(
            "process {pid} has no thread to resume",
        )));
    }
    Ok(())
}

fn os_error(status: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(status.0.cast_signed())
}

struct OwnedKey(HKEY);

impl Drop for OwnedKey {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn subkeys(path: &str) -> io::Result<Vec<String>> {
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            Some(0),
            KEY_READ,
            &raw mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(Vec::new());
    }
    if status != ERROR_SUCCESS {
        return Err(os_error(status));
    }
    let key = OwnedKey(key);
    let mut names = Vec::new();
    for index in 0.. {
        let mut name = [0u16; 256];
        let mut len = u32::try_from(name.len()).map_err(io::Error::other)?;
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &raw mut len,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS {
            return Err(os_error(status));
        }
        names.push(String::from_utf16_lossy(&name[..len as usize]));
    }
    Ok(names)
}

fn string_value(path: &str, name: &str) -> io::Result<Option<String>> {
    let path = HSTRING::from(path);
    let name = HSTRING::from(name);
    let mut size = 0u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &path,
            &name,
            RRF_RT_REG_SZ,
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
    let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &path,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&raw mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(os_error(status));
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Ok(Some(String::from_utf16_lossy(&buffer[..len])))
}

/// The `BasePath` WSL recorded for the distro registered as `name`, read from HKCU like
/// `wsl --list` does.
pub fn distro_base_path(name: &str) -> io::Result<Option<String>> {
    distro_value(name, "BasePath")
}

/// The disk file name in `BasePath`, `ext4.vhdx` for every distro WSL 2 imports today.
pub fn distro_vhd_file_name(name: &str) -> io::Result<Option<String>> {
    distro_value(name, "VhdFileName")
}

fn distro_value(name: &str, value: &str) -> io::Result<Option<String>> {
    for id in subkeys(LXSS)? {
        let key = format!("{LXSS}\\{id}");
        if string_value(&key, "DistributionName")?.as_deref() == Some(name) {
            return string_value(&key, value);
        }
    }
    Ok(None)
}

/// The name of the distro `wsl.exe` opens without `--distribution`.
pub fn default_distribution() -> io::Result<Option<String>> {
    let Some(id) = string_value(LXSS, "DefaultDistribution")? else {
        return Ok(None);
    };
    string_value(&format!("{LXSS}\\{id}"), "DistributionName")
}

pub fn default_version() -> Option<u32> {
    let mut value = 0u32;
    let mut size = u32::try_from(size_of::<u32>()).ok()?;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Lxss"),
            w!("DefaultVersion"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&raw mut size),
        )
    };
    (status == ERROR_SUCCESS).then_some(value)
}

/// With a hypervisor running (WSL 2, Hyper-V, VBS) Windows hides the firmware flag, so a present
/// hypervisor counts as available too.
#[cfg(target_arch = "x86_64")]
pub fn virtualization_available() -> Option<bool> {
    use windows::Win32::System::Threading::{IsProcessorFeaturePresent, PF_VIRT_FIRMWARE_ENABLED};

    const HYPERVISOR_PRESENT: u32 = 1 << 31;
    let firmware = unsafe { IsProcessorFeaturePresent(PF_VIRT_FIRMWARE_ENABLED) }.as_bool();
    let hypervisor = std::arch::x86_64::__cpuid(1).ecx & HYPERVISOR_PRESENT != 0;
    Some(firmware || hypervisor)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn virtualization_available() -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use std::{process::Stdio, time::Duration};

    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;

    #[tokio::test]
    async fn a_job_child_runs_and_dies_with_the_job() {
        let mut cmd = tokio::process::Command::new("cmd.exe");
        cmd.args(["/c", "echo ready & ping -n 60 127.0.0.1 >NUL"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let (mut child, job) = spawn_in_job(&mut cmd, 0x0800_0000).unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("the suspended child was resumed")
            .unwrap();
        assert_eq!(first.as_deref().map(str::trim), Some("ready"));
        drop(job);
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("closing the job kills its processes, long before ping ends")
            .unwrap();
    }
}
