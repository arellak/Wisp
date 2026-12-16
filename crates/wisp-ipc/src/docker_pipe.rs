//! The Docker API pipe `\\.\pipe\wisp_engine` (ADR-006): current-user DACL, local clients only,
//! message mode so the Docker CLI's `CloseWrite` (a zero-byte message) arrives as EOF (ADR-011).

use std::{ffi::OsString, io, mem};

use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode};

use crate::win32::PipeSecurity;

pub use crate::DEFAULT_DOCKER_PIPE;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_PIPE_BUSY: i32 = 231;

/// Verify the connected server on the same handle that will carry the Docker request.
pub fn owned_by_current_user(handle: &impl std::os::windows::io::AsRawHandle) -> io::Result<bool> {
    crate::win32::owned_by_current_user(handle)
}

#[derive(Debug, thiserror::Error)]
pub enum DockerPipeError {
    #[error("invalid Docker pipe name {0:?}: use letters, digits, '-', '_' and '.'")]
    InvalidName(String),
    #[error("another process already serves \\\\.\\pipe\\{0}")]
    InUse(String),
    #[error("cannot create \\\\.\\pipe\\{name}: {source}")]
    Io {
        name: String,
        #[source]
        source: io::Error,
    },
}

pub struct DockerPipeListener {
    name: String,
    address: OsString,
    security: PipeSecurity,
    next: NamedPipeServer,
}

impl DockerPipeListener {
    pub fn bind(name: &str) -> Result<Self, DockerPipeError> {
        let valid = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !valid {
            return Err(DockerPipeError::InvalidName(name.to_owned()));
        }
        let io_error = |source| DockerPipeError::Io {
            name: name.to_owned(),
            source,
        };
        let address = OsString::from(format!(r"\\.\pipe\{name}"));
        let security = PipeSecurity::current_user_only().map_err(io_error)?;
        let next = security
            .create_server(&address, true, PipeMode::Message)
            .map_err(|e| match e.raw_os_error() {
                Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY) => {
                    DockerPipeError::InUse(name.to_owned())
                }
                _ => io_error(e),
            })?;
        Ok(Self {
            name: name.to_owned(),
            address,
            security,
            next,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        let connected = self.next.connect().await;
        let next = self
            .security
            .create_server(&self.address, false, PipeMode::Message)?;
        let current = mem::replace(&mut self.next, next);
        connected.map(|()| current)
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::windows::named_pipe::ClientOptions,
    };

    use super::*;

    fn unique() -> String {
        format!("wisp-test-docker-pipe-{}", std::process::id())
    }

    #[test]
    fn names_are_validated() {
        assert!(matches!(
            DockerPipeListener::bind(r"..\evil"),
            Err(DockerPipeError::InvalidName(_)),
        ));
        assert!(matches!(
            DockerPipeListener::bind(""),
            Err(DockerPipeError::InvalidName(_)),
        ));
    }

    #[tokio::test]
    async fn an_occupied_optional_pipe_keeps_its_original_server() {
        let name = format!("{}-occupied", unique());
        let mut desktop = DockerPipeListener::bind(&name).unwrap();
        let mut primary = DockerPipeListener::bind(&format!("{}-primary", unique())).unwrap();
        assert!(matches!(
            DockerPipeListener::bind(&name),
            Err(DockerPipeError::InUse(_)),
        ));
        assert_delivery(&mut desktop, b"desk").await;
        assert_delivery(&mut primary, b"ping").await;
        drop(desktop);
        assert_delivery(&mut primary, b"next").await;
    }

    async fn assert_delivery(listener: &mut DockerPipeListener, message: &[u8; 4]) {
        let mut client = ClientOptions::new().open(&listener.address).unwrap();
        let mut server = listener.accept().await.unwrap();
        client.write_all(message).await.unwrap();
        let mut buf = [0; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, message);
    }

    #[tokio::test]
    async fn a_zero_byte_message_is_eof_and_a_second_server_is_refused() {
        let name = unique();
        let mut listener = DockerPipeListener::bind(&name).unwrap();
        assert!(matches!(
            DockerPipeListener::bind(&name),
            Err(DockerPipeError::InUse(_)),
        ));
        let address = format!(r"\\.\pipe\{name}");
        let client = tokio::spawn(async move {
            let mut client = ClientOptions::new()
                .pipe_mode(PipeMode::Message)
                .open(&address)
                .unwrap();
            client.write_all(b"hello").await.unwrap();
            client
        });
        let mut server = listener.accept().await.unwrap();
        let client = client.await.unwrap();
        let mut buf = [0; 5];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        write_zero_byte_message(&client);
        assert_eq!(server.read(&mut [0; 16]).await.unwrap(), 0);
    }

    #[allow(unsafe_code)]
    fn write_zero_byte_message(client: &tokio::net::windows::named_pipe::NamedPipeClient) {
        use std::os::windows::io::AsRawHandle;

        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::WriteFile,
            System::{IO::OVERLAPPED, Threading::CreateEventW},
        };

        let event = unsafe { CreateEventW(None, true, false, None) }.unwrap();
        let mut overlapped = OVERLAPPED {
            hEvent: HANDLE((event.0 as usize | 1) as *mut _),
            ..OVERLAPPED::default()
        };
        let mut written = 0;
        let _ = unsafe {
            WriteFile(
                HANDLE(client.as_raw_handle()),
                Some(&[]),
                Some(&raw mut written),
                Some(&raw mut overlapped),
            )
        };
        unsafe { windows::Win32::System::Threading::WaitForSingleObject(event, 5000) };
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(event) };
    }
}
