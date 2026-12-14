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
    loop {
        match open_fifo(path, true) {
            Err(error)
                if error.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(5)).await;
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
        let stdout = output(&io.stdout).await?;
        let console = if io.terminal {
            let listener = UnixListener::bind(socket)?;
            cmd.arg("--console-socket").arg(socket);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            Some(PendingConsole {
                listener,
                input,
                output: stdout,
            })
        } else {
            cmd.stdin(blocking(input)?)
                .stdout(blocking(stdout)?)
                .stderr(blocking(output(&io.stderr).await?)?);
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
