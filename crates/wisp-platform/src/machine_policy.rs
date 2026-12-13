//! Read once per process. Changes take effect after a full Wisp restart.
use std::io;
use wisp_core::policy::Policy;

pub fn install() -> io::Result<()> {
    let policy = read()?;
    policy.install().map_err(io::Error::other)
}

#[cfg(not(windows))]
fn read() -> io::Result<Policy> {
    Ok(Policy::default())
}

#[cfg(any(test, windows))]
fn decode(value: Option<u32>) -> io::Result<bool> {
    match value {
        None | Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Wisp policy values must be DWORD 0 or 1",
        )),
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn read() -> io::Result<Policy> {
    use windows::{
        Win32::{
            Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
            System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW},
        },
        core::{PCWSTR, w},
    };
    fn flag(name: PCWSTR) -> io::Result<bool> {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: name and key are static wide strings and the DWORD and length
        // buffers remain valid for the duration of this synchronous read.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!("SOFTWARE\\Policies\\Wisp"),
                name,
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast()),
                Some(&raw mut size),
            )
        };
        match status {
            ERROR_FILE_NOT_FOUND => decode(None),
            ERROR_SUCCESS if size == 4 => decode(Some(value)),
            ERROR_SUCCESS => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid Wisp policy length",
            )),
            other => Err(io::Error::from_raw_os_error(other.0 as i32)),
        }
    }
    Ok(Policy {
        disable_telemetry: flag(w!("DisableTelemetry"))?,
        disable_default_pipe: flag(w!("DisableDefaultPipe"))?,
        require_dedicated_vm: flag(w!("RequireDedicatedVM"))?,
        disable_update_checks: flag(w!("DisableUpdateChecks"))?,
        disable_wsl_bridge: flag(w!("DisableWslBridge"))?,
        disable_tools: flag(w!("DisableTools"))?,
        disable_remote_backups: flag(w!("DisableRemoteBackups"))?,
        deny_privileged_containers: flag(w!("DenyPrivilegedContainers"))?,
        deny_host_namespaces: flag(w!("DenyHostNamespaces"))?,
        deny_engine_socket_mounts: flag(w!("DenyEngineSocketMounts"))?,
    })
}

#[test]
fn malformed_policy_cannot_be_treated_as_unmanaged() {
    assert!(!decode(None).unwrap());
    assert!(!decode(Some(0)).unwrap());
    assert!(decode(Some(1)).unwrap());
    assert!(decode(Some(2)).is_err());
}
