//! Foreground opt-in bridge in a development distro. No supervisor, shared mounts
//! or TCP listener. Each client owns a separate CLI connection to the Wisp pipe.

use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::{
    io::{AsyncWriteExt, copy},
    net::{UnixListener, UnixStream},
    process::Command,
    signal::unix::{SignalKind, signal},
    task::JoinSet,
};

const CLIENT_LIMIT: usize = 32;

struct Socket {
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Ok(file) = fs::symlink_metadata(&self.path)
            && file.file_type().is_socket()
            && (file.dev(), file.ino()) == self.identity
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn bind(path: &Path) -> io::Result<(UnixListener, Socket)> {
    let parent = path
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other("provide an absolute path for a new socket"))?;
    let dir = fs::symlink_metadata(parent)?;
    if !dir.is_dir() || dir.mode() & 0o077 != 0 || dir.uid() != fs::metadata("/proc/self")?.uid() {
        return Err(io::Error::other(
            "use a private directory you own (mode 0700)",
        ));
    }
    let listener = UnixListener::bind(path)?;
    let file = fs::symlink_metadata(path)?;
    Ok((
        listener,
        Socket {
            path: path.to_owned(),
            identity: (file.dev(), file.ino()),
        },
    ))
}

pub const DEFAULT_PIPE: &str = "wisp_engine_wsl";

fn pipe_name(pipe: &str) -> io::Result<&str> {
    let valid = !pipe.is_empty()
        && pipe.len() <= 200
        && pipe
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        Ok(pipe)
    } else {
        Err(io::Error::other(
            "provide a plain pipe name such as wisp_engine_wsl",
        ))
    }
}

fn docker(exe: &Path, pipe: &str) -> Command {
    let mut command = Command::new(exe);
    command.args([
        "--host",
        &format!("npipe:////./pipe/{pipe}"),
        "system",
        "dial-stdio",
    ]);
    for key in [
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
        "DOCKER_TLS",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
    ] {
        command.env_remove(key);
    }
    command
}

async fn relay(mut stream: UnixStream, mut command: Command) -> io::Result<()> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no child input"))?;
    let mut output = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no child output"))?;
    let (mut client_read, mut client_write) = stream.split();
    {
        let response = copy(&mut output, &mut client_write);
        tokio::pin!(response);
        tokio::select! {
            sent = copy(&mut client_read, &mut input) => {
                sent?;
                drop(input);
                response.await?;
            }
            received = &mut response => {
                received?;
                drop(input);
            }
        }
    }
    client_write.shutdown().await?;
    if !child.wait().await?.success() {
        return Err(io::Error::other("Docker connection ended unsuccessfully"));
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn run(exe: &Path, path: &Path, pipe: &str) -> io::Result<()> {
    let pipe = pipe_name(pipe)?;
    if !exe.is_absolute() || !exe.is_file() || exe.file_name().is_none_or(|n| n != "docker.exe") {
        return Err(io::Error::other(
            "provide an absolute path to the bundled docker.exe",
        ));
    }
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (listener, _socket) = bind(path)?;
    let mut clients = JoinSet::new();
    eprintln!("Wisp Docker socket ready at {}", path.display());
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = interrupt.recv() => break,
            Some(result) = clients.join_next() => {
                if !matches!(result, Ok(Ok(()))) {
                    eprintln!("wisp-agent: Docker client disconnected with an error");
                }
            }
            socket = listener.accept(), if clients.len() < CLIENT_LIMIT => {
                clients.spawn(relay(socket?.0, docker(exe, pipe)));
            }
        }
    }
    clients.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::PermissionsExt, time::Duration};

    use tokio::io::AsyncReadExt;

    use super::*;

    #[tokio::test]
    async fn private_socket_never_replaces_files_or_removes_a_replacement() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("engine.sock");
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(bind(&path).is_err());
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let first = bind(&path).unwrap();
        assert!(bind(&path).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "other").unwrap();
        drop(first);
        assert_eq!(fs::read(&path).unwrap(), b"other");
        assert!(bind(&path).is_err());
        fs::remove_file(&path).unwrap();
        drop(bind(&path).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn only_plain_pipe_names_are_dialled() {
        assert_eq!(pipe_name(DEFAULT_PIPE).unwrap(), "wisp_engine_wsl");
        assert_eq!(
            pipe_name("wisp-test-relay-1_wsl").unwrap(),
            "wisp-test-relay-1_wsl",
        );
        for bad in ["", "../x", "a b", r"\\.\pipe\x", "host:1"] {
            assert!(pipe_name(bad).is_err(), "{bad}");
        }
        let args: Vec<_> = docker(Path::new("/mnt/c/docker.exe"), "p_wsl")
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            ["--host", "npipe:////./pipe/p_wsl", "system", "dial-stdio"],
        );
    }

    #[tokio::test]
    async fn request_eof_still_allows_the_reply() {
        let (mut client, peer) = UnixStream::pair().unwrap();
        let worker = tokio::spawn(relay(peer, Command::new("/bin/cat")));
        client.write_all(b"binary\0data").await.unwrap();
        client.shutdown().await.unwrap();
        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        worker.await.unwrap().unwrap();
        assert_eq!(reply, b"binary\0data");
    }
}
