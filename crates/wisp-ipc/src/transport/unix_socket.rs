#![allow(unsafe_code)]

use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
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
    lock_path: PathBuf,
    lock: File,
}

impl PlatformListener {
    pub(super) fn bind(path: &Path) -> Result<Self, BindError> {
        let dir = path.parent().ok_or_else(|| {
            BindError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} has no parent directory", path.display()),
            ))
        })?;
        ensure_private_dir(dir).map_err(BindError::Io)?;
        let lock_path = path.with_extension("lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(BindError::Io)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(BindError::InUse),
            Err(TryLockError::Error(e)) => return Err(BindError::Io(e)),
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(BindError::Io(e)),
        }
        let listener = UnixListener::bind(path).map_err(BindError::Io)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            lock_path,
            lock,
        })
    }

    pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
        self.listener.accept().await.map(|(stream, _)| stream)
    }

    fn holds_lock(&self) -> bool {
        match (self.lock.metadata(), fs::metadata(&self.lock_path)) {
            (Ok(held), Ok(current)) => held.dev() == current.dev() && held.ino() == current.ino(),
            _ => false,
        }
    }
}

impl Drop for PlatformListener {
    fn drop(&mut self) {
        if self.holds_lock() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != effective_uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be a directory owned by the current user with mode 0700",
                dir.display(),
            ),
        ));
    }
    Ok(())
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

pub(super) async fn connect(path: &Path, _timeout: Duration) -> Result<UnixStream, ConnectError> {
    UnixStream::connect(path).await.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ConnectError::Unavailable(e),
        _ => ConnectError::Io(e),
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[tokio::test]
    async fn second_bind_is_in_use() {
        let dir = private_dir();
        let path = dir.path().join("wisp.sock");
        let _first = PlatformListener::bind(&path).unwrap();
        assert!(matches!(
            PlatformListener::bind(&path),
            Err(BindError::InUse),
        ));
        assert!(path.exists());
    }

    #[tokio::test]
    async fn stale_socket_is_replaced_and_removed_on_drop() {
        let dir = private_dir();
        let path = dir.path().join("wisp.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let listener = PlatformListener::bind(&path).unwrap();
        drop(listener);
        assert!(!path.exists());
        assert!(path.with_extension("lock").exists());
    }

    #[tokio::test]
    async fn drop_keeps_a_socket_owned_by_a_newer_lock_holder() {
        let dir = private_dir();
        let path = dir.path().join("wisp.sock");
        let old = PlatformListener::bind(&path).unwrap();
        fs::remove_file(path.with_extension("lock")).unwrap();
        let new = PlatformListener::bind(&path).unwrap();
        drop(old);
        assert!(path.exists());
        drop(new);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn shared_directory_is_refused() {
        let dir = private_dir();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let result = PlatformListener::bind(&dir.path().join("wisp.sock"));
        assert!(
            matches!(result, Err(BindError::Io(ref e)) if e.kind() == io::ErrorKind::PermissionDenied),
        );
    }
}
