#![allow(unsafe_code)]

use std::{io, os::windows::io::RawHandle};

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            Threading::{IsProcessorFeaturePresent, PF_VIRT_FIRMWARE_ENABLED},
        },
    },
    core::{PCWSTR, w},
};

/// A job object that kills its processes when the last handle to it closes, so the engine's
/// `wsl.exe` dies with wispd even when wispd is killed.
#[derive(Debug)]
pub struct KillOnCloseJob(HANDLE);

// SAFETY: a job object handle may be used and closed from any thread.
unsafe impl Send for KillOnCloseJob {}
// SAFETY: as above; the handle is only read after construction.
unsafe impl Sync for KillOnCloseJob {}

impl KillOnCloseJob {
    pub fn new() -> io::Result<Self> {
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

    pub fn assign(&self, process: RawHandle) -> io::Result<()> {
        unsafe { AssignProcessToJobObject(self.0, HANDLE(process)) }?;
        Ok(())
    }
}

impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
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
    const HYPERVISOR_PRESENT: u32 = 1 << 31;
    let firmware = unsafe { IsProcessorFeaturePresent(PF_VIRT_FIRMWARE_ENABLED) }.as_bool();
    let hypervisor = std::arch::x86_64::__cpuid(1).ecx & HYPERVISOR_PRESENT != 0;
    Some(firmware || hypervisor)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn virtualization_available() -> Option<bool> {
    None
}
