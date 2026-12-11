use std::{io, mem, path::Path, time::Duration};

use tokio::{
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode},
    time::{Instant, sleep},
};

use super::{BindError, ConnectError};
use crate::win32::{self, PipeSecurity};

pub(crate) type ServerStream = NamedPipeServer;
pub(crate) type ClientStream = NamedPipeClient;

const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_PIPE_BUSY: i32 = 231;
const BUSY_RETRY: Duration = Duration::from_millis(20);

pub(super) struct PlatformListener {
    address: std::ffi::OsString,
    security: PipeSecurity,
    next: NamedPipeServer,
}

impl PlatformListener {
    pub(super) fn bind(address: &Path) -> Result<Self, BindError> {
        let security = PipeSecurity::current_user_only().map_err(BindError::Io)?;
        let next = security
            .create_server(address.as_os_str(), true, PipeMode::Byte)
            .map_err(|e| match e.raw_os_error() {
                Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY) => BindError::InUse,
                _ => BindError::Io(e),
            })?;
        Ok(Self {
            address: address.as_os_str().to_owned(),
            security,
            next,
        })
    }

    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        let connected = self.next.connect().await;
        let next = self
            .security
            .create_server(&self.address, false, PipeMode::Byte)?;
        let current = mem::replace(&mut self.next, next);
        connected.map(|()| current)
    }
}

pub(super) async fn connect(
    address: &Path,
    timeout: Duration,
) -> Result<NamedPipeClient, ConnectError> {
    let deadline = Instant::now() + timeout;
    let client = loop {
        match ClientOptions::new().open(address) {
            Ok(client) => break client,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                if Instant::now() >= deadline {
                    return Err(ConnectError::Unavailable(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "all pipe instances stayed busy",
                    )));
                }
                sleep(BUSY_RETRY).await;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(ConnectError::Unavailable(e));
            }
            Err(e) => return Err(ConnectError::Io(e)),
        }
    };
    if !win32::owned_by_current_user(&client).map_err(ConnectError::Io)? {
        return Err(ConnectError::Untrusted);
    }
    Ok(client)
}
