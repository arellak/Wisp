use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::net::{UnixListener, UnixStream};

use super::{BindError, ConnectError};

pub(crate) type ServerStream = UnixStream;
pub(crate) type ClientStream = UnixStream;

pub(super) struct PlatformListener {
    listener: UnixListener,
    path: PathBuf,
}

impl PlatformListener {
    pub(super) fn bind(path: &Path) -> Result<Self, BindError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(BindError::Io)?;
        }
        let listener = match UnixListener::bind(path) {
            Ok(listener) => listener,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                if std::os::unix::net::UnixStream::connect(path).is_ok() {
                    return Err(BindError::InUse);
                }
                std::fs::remove_file(path).map_err(BindError::Io)?;
                UnixListener::bind(path).map_err(BindError::Io)?
            }
            Err(e) => return Err(BindError::Io(e)),
        };
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
        self.listener.accept().await.map(|(stream, _)| stream)
    }
}

impl Drop for PlatformListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) async fn connect(path: &Path, _timeout: Duration) -> Result<UnixStream, ConnectError> {
    UnixStream::connect(path).await.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ConnectError::Unavailable(e),
        _ => ConnectError::Io(e),
    })
}
