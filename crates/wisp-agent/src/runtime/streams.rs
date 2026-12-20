//! Containerd already provides pipes. For non-terminal processes the workload
//! inherits the FIFO descriptors directly, with no background copy or buffer.
//! Only a PTY needs pumps between the master and the external FIFOs.

use std::{
    fs::{File, OpenOptions},
    io::{self, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::unix::fs::{FileTypeExt, OpenOptionsExt},
    path::{Component, Path},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    net::{self, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags},
    termios::{self, Winsize},
};
use tokio::{
    io::Interest,
    net::{UnixListener, UnixStream},
    process::Command,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

use super::{
    rpc::{Error, Result},
    sys::Registered,
    wire::Io,
};

fn open_fifo(path: &str, write: bool) -> io::Result<File> {
    let path = Path::new(path.strip_prefix("fifo://").unwrap_or(path));
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::other("expected an absolute FIFO path"));
    }
    let file = OpenOptions::new()
        .read(!write)
        .write(write)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.file_type().is_fifo() {
        return Err(io::Error::other("expected a containerd FIFO"));
    }
    Ok(file)
}

fn nonblocking(file: &File, enabled: bool) -> io::Result<()> {
    let mut flags = fcntl_getfl(file)?;
    flags.set(OFlags::NONBLOCK, enabled);
    fcntl_setfl(file, flags)?;
    Ok(())
}

async fn output(path: &str) -> io::Result<Option<File>> {
    if path.is_empty() {
        return Ok(None);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut delay_ms = 0;
    loop {
        match open_fifo(path, true) {
            Err(error)
                if error.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline =>
            {
                // containerd starts its readers alongside the task. Give a
                // racing open one retry before waiting on a timer.
                if delay_ms == 0 {
                    tokio::task::yield_now().await;
                } else {
                    sleep(Duration::from_millis(delay_ms)).await;
                }
                delay_ms = (delay_ms * 2).clamp(1, 5);
            }
            result => return result.map(Some),
        }
    }
}

fn blocking(file: Option<File>) -> io::Result<Stdio> {
    match file {
        Some(file) => {
            nonblocking(&file, false)?;
            Ok(file.into())
        }
        None => Ok(Stdio::null()),
    }
}

struct PendingConsole {
    listener: UnixListener,
    input: Option<File>,
    output: Option<File>,
}

pub struct Prepared {
    guard: Option<File>,
    console: Option<PendingConsole>,
}

impl Prepared {
    pub async fn attach(io: &Io, cmd: &mut Command, socket: &Path) -> Result<Self> {
        let (input, guard) = if io.stdin.is_empty() {
            (None, None)
        } else {
            // Keep a writer until CloseIO, including when the attach client
            // has not yet opened its end of the pipe.
            let reader = open_fifo(&io.stdin, false)?;
            let writer = open_fifo(&io.stdin, true)?;
            (Some(reader), Some(writer))
        };
        let console = if io.terminal {
            let listener = UnixListener::bind(socket)?;
            cmd.arg("--console-socket").arg(socket);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            Some(PendingConsole {
                listener,
                input,
                output: output(&io.stdout).await?,
            })
        } else {
            let (stdout, stderr) = tokio::try_join!(output(&io.stdout), output(&io.stderr))?;
            cmd.stdin(blocking(input)?)
                .stdout(blocking(stdout)?)
                .stderr(blocking(stderr)?);
            None
        };
        Ok(Self { guard, console })
    }

    pub async fn connected(self) -> Result<Streams> {
        let console = if let Some(pending) = self.console {
            Some(
                timeout(Duration::from_secs(3), pending.connect())
                    .await
                    .map_err(|_| Error::internal("OCI console handoff timed out"))??,
            )
        } else {
            None
        };
        Ok(Streams {
            guard: self.guard,
            console,
        })
    }
}

pub struct Streams {
    guard: Option<File>,
    console: Option<Console>,
}

impl Streams {
    pub fn close_input(&mut self) {
        self.guard.take();
    }

    pub fn resize(&self, (width, height): (u16, u16)) -> Result<()> {
        let console = self
            .console
            .as_ref()
            .ok_or_else(|| Error::state("process has no terminal"))?;
        termios::tcsetwinsize(
            console.master.get_ref(),
            Winsize {
                ws_row: height,
                ws_col: width,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )?;
        Ok(())
    }

    pub async fn drain(mut self) {
        self.close_input();
        if let Some(console) = &mut self.console {
            if let Some(input) = &console.input {
                input.abort();
            }
            // Drain data already queued on the master before publishing Exit.
            // A disconnected log consumer must not indefinitely block Delete.
            let _ = timeout(Duration::from_secs(2), &mut console.output).await;
        }
    }
}

struct Console {
    master: Arc<Registered>,
    input: Option<JoinHandle<io::Result<()>>>,
    output: JoinHandle<io::Result<()>>,
}

impl Drop for Console {
    fn drop(&mut self) {
        if let Some(input) = &self.input {
            input.abort();
        }
        self.output.abort();
    }
}

impl PendingConsole {
    async fn connect(self) -> io::Result<Console> {
        let (peer, _) = self.listener.accept().await?;
        let file = peer
            .async_io(Interest::READABLE, || receive_console(&peer))
            .await?;
        nonblocking(&file, true)?;
        let master = Arc::new(Registered::new(file)?);
        let source = self.input.map(Registered::new).transpose()?.map(Arc::new);
        let sink = self.output.map(Registered::new).transpose()?.map(Arc::new);
        let input = source.map(|source| tokio::spawn(pump(source, Some(Arc::clone(&master)))));
        let output = tokio::spawn(pump(Arc::clone(&master), sink));
        Ok(Console {
            master,
            input,
            output,
        })
    }
}

fn receive_console(peer: &UnixStream) -> io::Result<File> {
    let mut payload = [0; 4096];
    let mut buffer = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut buffer);
    let message = net::recvmsg(
        peer,
        &mut [IoSliceMut::new(&mut payload)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    if message.bytes == 0 || message.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::Error::other("invalid OCI console handoff"));
    }
    let mut master = None;
    for item in control.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = item {
            for fd in fds {
                if master.is_some() {
                    return Err(io::Error::other("multiple OCI console descriptors"));
                }
                // TIOCGPTN only succeeds on a pseudoterminal master.
                rustix::pty::ptsname(&fd, Vec::new())?;
                master = Some(File::from(fd));
            }
        }
    }
    master.ok_or_else(|| io::Error::other("missing OCI console descriptor"))
}

async fn pump(source: Arc<Registered>, sink: Option<Arc<Registered>>) -> io::Result<()> {
    let mut buffer = vec![0; 16 * 1024];
    loop {
        let count = match source
            .async_io(Interest::READABLE, |mut file| file.read(&mut buffer))
            .await
        {
            Ok(0) => return Ok(()),
            // Linux reports a closed slave as EIO on its master.
            Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(()),
            result => result?,
        };
        if let Some(sink) = &sink {
            let mut remaining = &buffer[..count];
            while !remaining.is_empty() {
                let sent = sink
                    .async_io(Interest::WRITABLE, |mut file| file.write(remaining))
                    .await?;
                if sent == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                remaining = &remaining[sent..];
            }
        }
    }
}

pub fn shim_log() -> Stdio {
    let log = std::env::current_dir().ok().map(|dir| dir.join("log"));
    log.and_then(|path| open_fifo(path.to_str()?, true).ok())
        .map_or_else(Stdio::null, Stdio::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{CWD, Mode, mkfifoat};

    fn fifo(dir: &Path, name: &str) -> String {
        let path = dir.join(name);
        mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        path.to_str().unwrap().to_owned()
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_readers_attach_before_the_first_timer_and_observe_eof() {
        let dir = tempfile::tempdir().unwrap();
        let io = Io {
            stdout: fifo(dir.path(), "out"),
            stderr: fifo(dir.path(), "err"),
            ..Default::default()
        };
        let mut command = Command::new("/bin/true");
        let socket = dir.path().join("console.sock");
        let started = Instant::now();
        let (attached, mut readers) = tokio::join!(
            biased;
            Prepared::attach(&io, &mut command, &socket),
            async {
                [
                    open_fifo(&io.stdout, false).unwrap(),
                    open_fifo(&io.stderr, false).unwrap(),
                ]
            },
        );
        attached.unwrap();
        assert_eq!(Instant::now(), started);
        for reader in &mut readers {
            assert_eq!(
                reader.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock,
            );
        }
        drop(command);
        for mut reader in readers {
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_invalid_stderr_does_not_wait_for_a_missing_stdout_reader() {
        let dir = tempfile::tempdir().unwrap();
        let io = Io {
            stdout: fifo(dir.path(), "no-reader"),
            stderr: "relative".into(),
            ..Default::default()
        };
        let started = Instant::now();
        let result = Prepared::attach(
            &io,
            &mut Command::new("/bin/true"),
            &dir.path().join("console.sock"),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(Instant::now(), started);
    }
}
