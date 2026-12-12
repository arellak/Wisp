//! Read-only probes of the host for `wisp doctor`: who serves a named pipe and which
//! processes run. Nothing here changes the state of another program.

use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeState {
    Absent,
    /// Every instance is connected; someone serves it, but who is unknown.
    Busy,
    /// The pipe exists, but its DACL does not let this user open it.
    Denied,
    Served {
        pid: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub name: String,
}

/// Names a pipe may have here: letters, digits, `-`, `_` and `.`, so a name never becomes a path.
pub fn valid_pipe_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Opens `\\.\pipe\<name>` without read or write access and asks for the server's process id.
/// The server sees a client that connects and closes at once.
pub fn pipe_state(name: &str) -> io::Result<PipeState> {
    if !valid_pipe_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid pipe name {name:?}"),
        ));
    }
    imp::pipe_state(name)
}

pub fn processes() -> io::Result<Vec<ProcessEntry>> {
    imp::processes()
}

/// The process id of the client connected to an instance of a pipe this process serves.
#[cfg(windows)]
pub fn pipe_client_pid(pipe: &impl std::os::windows::io::AsRawHandle) -> io::Result<u32> {
    imp::pipe_client_pid(pipe.as_raw_handle())
}

#[cfg(windows)]
mod imp {
    #![allow(unsafe_code)]

    use std::{
        fs::OpenOptions,
        io,
        os::windows::{
            fs::OpenOptionsExt,
            io::{AsRawHandle, RawHandle},
        },
    };

    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
        },
    };

    use super::{PipeState, ProcessEntry};

    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_PIPE_BUSY: i32 = 231;

    pub fn pipe_state(name: &str) -> io::Result<PipeState> {
        let opened = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(format!(r"\\.\pipe\{name}"));
        let pipe = match opened {
            Ok(pipe) => pipe,
            Err(e) => {
                return match e.raw_os_error() {
                    Some(ERROR_FILE_NOT_FOUND) => Ok(PipeState::Absent),
                    Some(ERROR_PIPE_BUSY) => Ok(PipeState::Busy),
                    Some(ERROR_ACCESS_DENIED) => Ok(PipeState::Denied),
                    _ => Err(e),
                };
            }
        };
        let mut pid = 0;
        unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &raw mut pid) }?;
        Ok(PipeState::Served { pid })
    }

    pub fn pipe_client_pid(pipe: RawHandle) -> io::Result<u32> {
        let mut pid = 0;
        unsafe { GetNamedPipeClientProcessId(HANDLE(pipe), &raw mut pid) }?;
        Ok(pid)
    }

    struct Snapshot(HANDLE);

    impl Drop for Snapshot {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    pub fn processes() -> io::Result<Vec<ProcessEntry>> {
        let snapshot = Snapshot(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?);
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).map_err(io::Error::other)?,
            ..PROCESSENTRY32W::default()
        };
        let mut found = Vec::new();
        let mut next = unsafe { Process32FirstW(snapshot.0, &raw mut entry) };
        while next.is_ok() {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            found.push(ProcessEntry {
                pid: entry.th32ProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..len]),
            });
            next = unsafe { Process32NextW(snapshot.0, &raw mut entry) };
        }
        Ok(found)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;

    use super::{PipeState, ProcessEntry};

    pub fn pipe_state(_name: &str) -> io::Result<PipeState> {
        Ok(PipeState::Absent)
    }

    pub fn processes() -> io::Result<Vec<ProcessEntry>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "listing processes is only implemented on Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_names_cannot_escape_the_pipe_namespace() {
        assert!(valid_pipe_name("wisp_engine"));
        assert!(valid_pipe_name("wisp-test-cli-1.2"));
        assert!(!valid_pipe_name(""));
        assert!(!valid_pipe_name(r"..\evil"));
        assert!(!valid_pipe_name("a/b"));
        assert!(pipe_state(r"..\evil").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn an_unused_pipe_is_absent() {
        let name = format!("wisp-test-probe-absent-{}", std::process::id());
        assert_eq!(pipe_state(&name).unwrap(), PipeState::Absent);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_served_pipe_names_its_server_process() {
        let name = format!("wisp-test-probe-{}", std::process::id());
        let server = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(format!(r"\\.\pipe\{name}"))
            .unwrap();
        let state = tokio::task::spawn_blocking({
            let name = name.clone();
            move || pipe_state(&name)
        });
        server.connect().await.unwrap();
        assert_eq!(
            state.await.unwrap().unwrap(),
            PipeState::Served {
                pid: std::process::id(),
            },
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_served_pipe_names_its_client_process() {
        let address = format!(r"\\.\pipe\wisp-test-probe-client-{}", std::process::id());
        let server = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&address)
            .unwrap();
        let _client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&address)
            .unwrap();
        server.connect().await.unwrap();
        assert_eq!(pipe_client_pid(&server).unwrap(), std::process::id());
    }

    #[cfg(windows)]
    #[test]
    fn the_process_list_contains_this_test() {
        let me = std::process::id();
        let found = processes().unwrap();
        assert!(found.iter().any(|p| p.pid == me), "{} entries", found.len());
    }
}
