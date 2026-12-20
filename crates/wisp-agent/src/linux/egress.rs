//! Optional userspace IPv4 for fast profiles. Only the helper's outbound sockets
//! live on WSL's original network. The TAP and routes stay inside our private netns.
#![allow(unsafe_code)]

use std::{
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::UnixStream as Socket,
        },
    },
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    net::UnixStream,
    process::{Child, ChildStdin, Command},
    time::timeout,
};

#[cfg(test)]
mod tests;

const HELPER: &str = "/usr/local/bin/slirp4netns";
const RESOLVER: &str = "/etc/wisp-egress-resolv.conf";

pub(super) struct Egress {
    child: Child,
    exit: ChildStdin,
}

fn check_namespaces(original: (u64, u64), private: (u64, u64)) -> io::Result<()> {
    if original.0 != private.0 || original.1 == private.1 {
        return Err(io::Error::other(
            "egress requires a private network namespace",
        ));
    }
    Ok(())
}

fn arguments(private: RawFd, signal: RawFd) -> Vec<String> {
    vec![
        "--netns-type=path".to_owned(),
        "--configure".to_owned(),
        "--disable-host-loopback".to_owned(),
        "--enable-sandbox".to_owned(),
        "--enable-seccomp".to_owned(),
        "--cidr=10.0.2.0/24".to_owned(),
        "--exit-fd=0".to_owned(),
        format!("--ready-fd={signal}"),
        format!("/proc/self/fd/{private}"),
        "wisp0".to_owned(),
    ]
}

fn spawn(original: File, private: File, signal: Socket) -> io::Result<Child> {
    let mut command = Command::new(HELPER);
    let parent = std::process::id();
    command
        .env_clear()
        .current_dir("/")
        .args(arguments(private.as_raw_fd(), signal.as_raw_fd()))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // SAFETY: this runs only in the forked child. The closure holds all three
    // descriptors alive. Only the private namespace and readiness socket cross
    // exec. O_CLOEXEC on the original namespace stays set. The child's slirp
    // subprocess configures the TAP by descriptor, avoiding any PID lookup.
    unsafe {
        command.pre_exec(move || {
            // Cover the interval before the helper starts polling its exit pipe.
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0usize,
                0usize,
                0usize,
            ) < 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            if libc::setns(original.as_raw_fd(), libc::CLONE_NEWNET) < 0
                || libc::fcntl(private.as_raw_fd(), libc::F_SETFD, 0) < 0
                || libc::fcntl(signal.as_raw_fd(), libc::F_SETFD, 0) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

async fn ready(input: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
    match timeout(Duration::from_secs(5), input.read_u8()).await {
        Ok(Ok(b'1')) => Ok(()),
        Ok(_) => Err(io::Error::other(
            "slirp4netns could not set up isolated egress",
        )),
        Err(_) => Err(io::Error::other("slirp4netns readiness timed out")),
    }
}

impl Egress {
    pub(super) async fn start(original: File) -> io::Result<Self> {
        if !fs::read_to_string("/etc/wisp-release")?
            .lines()
            .any(|line| {
                line.strip_prefix("SLIRP4NETNS_VERSION=")
                    .is_some_and(|v| !v.is_empty())
            })
        {
            return Err(io::Error::other("use a distro built with --fast-egress"));
        }
        let private = File::open("/proc/thread-self/ns/net")?;
        let identity = |file: &File| -> io::Result<_> {
            let metadata = file.metadata()?;
            Ok((metadata.dev(), metadata.ino()))
        };
        check_namespaces(identity(&original)?, identity(&private)?)?;
        if !fs::metadata("/dev/net/tun").is_ok_and(|m| m.file_type().is_char_device()) {
            return Err(io::Error::other("fast egress requires /dev/net/tun in WSL"));
        }
        let (reader, signal) = Socket::pair()?;
        reader.set_nonblocking(true)?;
        let mut reader = UnixStream::from_std(reader)?;
        let mut child = spawn(original, private, signal)?;
        // Child::wait closes stdin unless it is taken out first. Keep the write
        // end only in the agent so an abrupt carrier exit stops the helper too.
        let exit = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("slirp4netns is missing the exit pipe"))?;
        let helper = Self { child, exit };
        let setup = ready(&mut reader).await.and_then(|()| {
            // The helper has switched to its own sandbox and resolver. This
            // bind is visible only to the engine in the private mount namespace.
            rustix::mount::mount_bind(RESOLVER, "/etc/resolv.conf").map_err(io::Error::from)
        });
        if let Err(error) = setup {
            let _ = helper.stop().await;
            return Err(error);
        }
        Ok(helper)
    }

    pub(super) async fn stop(mut self) -> io::Result<()> {
        drop(self.exit);
        match timeout(Duration::from_millis(500), self.child.wait()).await {
            Ok(status) => status.map(|_| ()),
            Err(_) => self.child.kill().await,
        }
    }
}

pub(super) async fn exited(helper: &mut Option<Egress>) -> io::Result<ExitStatus> {
    match helper {
        Some(helper) => helper.child.wait().await,
        None => std::future::pending().await,
    }
}
