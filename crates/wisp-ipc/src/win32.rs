#![allow(unsafe_code)]

use std::{ffi::OsStr, io, os::windows::io::AsRawHandle, path::Path};

use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
            },
            GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW,
            GetCurrentProcess, OpenProcessToken, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
            STARTF_USESHOWWINDOW, STARTUPINFOW,
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

const SW_HIDE: u16 = 0;

pub(crate) fn current_user_sid() -> io::Result<String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
    let token = OwnedToken(token);
    let mut len = 0;
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut len) };
    let mut buffer = vec![0u64; (len as usize).div_ceil(size_of::<u64>())];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            len,
            &mut len,
        )
    }?;
    // SAFETY: GetTokenInformation(TokenUser) filled the u64-aligned buffer with a TOKEN_USER.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_to_string(user.User.Sid)
}

fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut text = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut text) }?;
    let result = unsafe { text.to_string() }.map_err(io::Error::other);
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    result
}

struct OwnedToken(HANDLE);

impl Drop for OwnedToken {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub(crate) struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
}

// SAFETY: the descriptor is a LocalAlloc'ed block that is never mutated after creation
// and freed exactly once in Drop.
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    pub(crate) fn current_user_only() -> io::Result<Self> {
        let sid = current_user_sid()?;
        Self::from_sddl(&HSTRING::from(format!("O:{sid}D:P(A;;GA;;;{sid})")))
    }

    fn from_sddl(sddl: &HSTRING) -> io::Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }?;
        Ok(Self { descriptor })
    }

    pub(crate) fn create_server(
        &self,
        address: &OsStr,
        first: bool,
        mode: PipeMode,
    ) -> io::Result<NamedPipeServer> {
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: false.into(),
        };
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .pipe_mode(mode);
        // SAFETY: `attributes` points at a valid SECURITY_ATTRIBUTES whose descriptor outlives the call.
        unsafe {
            options.create_with_security_attributes_raw(address, (&raw mut attributes).cast())
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        unsafe { LocalFree(Some(HLOCAL(self.descriptor.0))) };
    }
}

pub(crate) fn owned_by_current_user(handle: &impl AsRawHandle) -> io::Result<bool> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            HANDLE(handle.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    }
    .ok()?;
    let owner = sid_to_string(owner);
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    Ok(owner? == current_user_sid()?)
}

/// Starts `program` hidden, in its own process group and without inheriting any handle, so a
/// caller that captures our output does not wait for the child (GH-82). Where the job we run in
/// allows it, the child also leaves the job, so closing the caller's terminal does not end it.
/// It runs in its own directory, so it does not keep the caller's working directory in use.
pub(crate) fn spawn_detached(program: &Path, command_line: &[u16]) -> io::Result<u32> {
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    match create_process(program, command_line, flags | CREATE_BREAKAWAY_FROM_JOB) {
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            create_process(program, command_line, flags)
        }
        result => result,
    }
    .map_err(io::Error::from)
}

fn create_process(
    program: &Path,
    command_line: &[u16],
    flags: PROCESS_CREATION_FLAGS,
) -> windows::core::Result<u32> {
    let application = HSTRING::from(program.as_os_str());
    let directory = program
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| HSTRING::from(dir.as_os_str()));
    let mut command_line: Vec<u16> = command_line.iter().copied().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_HIDE,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: the strings are NUL-terminated and outlive the call, and the command line buffer is
    // writable, as CreateProcessW requires.
    unsafe {
        CreateProcessW(
            &application,
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            None,
            directory
                .as_ref()
                .map_or(PCWSTR::null(), |dir| PCWSTR(dir.as_ptr())),
            &startup,
            &mut process,
        )
    }?;
    unsafe {
        let _ = CloseHandle(process.hThread);
        let _ = CloseHandle(process.hProcess);
    }
    Ok(process.dwProcessId)
}

#[cfg(test)]
mod tests {
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows::Win32::Security::{
        Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW,
        DACL_SECURITY_INFORMATION,
    };

    use super::*;
    use crate::{Endpoint, Listener, docker_pipe::DockerPipeListener};

    fn owner_and_dacl(security: &PipeSecurity) -> String {
        let mut text = PWSTR::null();
        // SAFETY: the descriptor stays live through conversion. The returned string
        // belongs to the caller and is copied before LocalFree.
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                security.descriptor,
                SDDL_REVISION_1,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut text,
                None,
            )
            .unwrap();
            let result = text.to_string();
            LocalFree(Some(HLOCAL(text.0.cast())));
            result.unwrap()
        }
    }

    fn assert_private(client: &impl AsRawHandle) {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the client owns the live handle. PipeSecurity frees the returned
        // descriptor with LocalFree, including on assertion failure.
        unsafe {
            GetSecurityInfo(
                HANDLE(client.as_raw_handle()),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut descriptor),
            )
        }
        .ok()
        .unwrap();
        let actual = PipeSecurity { descriptor };

        // Named pipes map generic all to file all. Let Windows render SID aliases
        // on both sides, and keep account identifiers out of assertion failures.
        let sid = current_user_sid().unwrap();
        let sddl = HSTRING::from(format!("O:{sid}D:P(A;;FA;;;{sid})"));
        let expected = PipeSecurity::from_sddl(&sddl).unwrap();
        assert!(owner_and_dacl(&actual) == owner_and_dacl(&expected));
    }

    #[tokio::test]
    async fn control_and_docker_pipes_remain_private_across_accepts() {
        let name = format!("wisp-test-acl-{}", std::process::id());
        let endpoint = Endpoint::named(&name).unwrap();
        let mut control = Listener::bind(&endpoint).unwrap();
        let docker_name = format!("{name}-docker");
        let mut docker = DockerPipeListener::bind(&docker_name).unwrap();
        let address = format!(r"\\.\pipe\{docker_name}");
        for _ in 0..2 {
            let client = ClientOptions::new().open(endpoint.address()).unwrap();
            let _control = control.accept().await.unwrap();
            assert_private(&client);
            let client = ClientOptions::new().open(&address).unwrap();
            let _docker = docker.accept().await.unwrap();
            assert_private(&client);
        }
    }
}
