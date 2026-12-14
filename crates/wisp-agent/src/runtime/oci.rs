//! Boundary between Wisp's task supervisor and OCI isolation. The pinned
//! runc binary consumes Moby's original bundle, including seccomp, capabilities,
//! namespaces, mounts and limits. No process arguments go through a shell.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use rustix::{
    fs::{MemfdFlags, memfd_create},
    mount::{self, MountFlags},
    process::{self, Pid, PidfdFlags, WaitId, WaitIdOptions},
};
use tokio::{process::Command, time::timeout};

use super::{
    model,
    rpc::{Error, Result},
    streams::{Prepared, Streams},
    sys,
    wire::{Io, Mount},
};

pub const RUN_DIR: &str = "/run/wisp-runtime";
const RUNC: &str = "/usr/local/bin/runc";
const COMMAND_LIMIT: Duration = Duration::from_secs(30);

pub struct Runtime {
    pub id: String,
    pub namespace: String,
    pub bundle: PathBuf,
    pub work: PathBuf,
}

pub struct Live {
    pub pid: u32,
    pub streams: Streams,
    fd: OwnedFd,
}

impl Live {
    pub fn signal(&self, signal: u32) -> Result<()> {
        sys::signal(&self.fd, signal).map_err(|error| {
            if error.raw_os_error() == Some(libc::ESRCH) {
                Error::missing("process has exited")
            } else {
                error.into()
            }
        })
    }
}

/// Keep exec environment and resource specifications in anonymous memory.
/// runc opens the file through the supervisor's descriptor while the owner
/// is alive. No secrets in command arguments or leftovers on a failed launch.
struct Payload(File);

impl Payload {
    fn new(bytes: &[u8]) -> Result<Self> {
        let mut file = File::from(memfd_create("wisp-oci", MemfdFlags::CLOEXEC)?);
        file.write_all(bytes)?;
        Ok(Self(file))
    }

    fn path(&self) -> String {
        format!("/proc/{}/fd/{}", std::process::id(), self.0.as_raw_fd())
    }
}

struct Unlink(PathBuf);

impl Drop for Unlink {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "expected a root-owned private runtime directory",
        ));
    }
    Ok(())
}

impl Runtime {
    pub fn socket(&self) -> PathBuf {
        self.work.join("task.sock")
    }

    pub fn init_pid(&self) -> Result<u32> {
        read_pid(&self.work.join("init.pid"))
    }

    pub fn cleanup(&self) {
        // Never recursively traverse a bundle or runc-owned mount points.
        for file in [
            "init.pid",
            "exec.pid",
            "console.sock",
            "task.sock",
            "oci.log",
        ] {
            let _ = fs::remove_file(self.work.join(file));
        }
        let _ = fs::remove_dir(self.work.join("state"));
        let _ = fs::remove_dir(&self.work);
    }

    fn command(&self, action: &str) -> Command {
        let mut cmd = Command::new(RUNC);
        cmd.env_clear()
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .arg("--root")
            .arg(self.work.join("state"))
            .arg("--log")
            .arg(self.work.join("oci.log"))
            .args(["--log-format", "json", action])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    async fn run(&self, mut cmd: Command) -> Result<()> {
        let log = Unlink(self.work.join("oci.log"));
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&log.0)?;
        let mut child = cmd.arg(&self.id).spawn()?;
        // Closing the supervisor's copies matters for EOF on inherited FIFOs.
        drop(cmd);
        let status = match timeout(COMMAND_LIMIT, child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                let _ = child.kill().await;
                return Err(Error::new(4, "OCI operation timed out"));
            }
        };
        if !status.success() {
            let mut messages = String::new();
            File::open(&log.0)?
                .take(64 * 1024)
                .read_to_string(&mut messages)?;
            let detail = messages
                .lines()
                .rev()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find_map(|value| {
                    value["msg"]
                        .as_str()
                        .map(|message| message.chars().take(4096).collect::<String>())
                })
                .unwrap_or_else(|| format!("runc returned {status}"));
            return Err(Error::internal(detail));
        }
        Ok(())
    }

    pub async fn launch(&self, io: &Io, spec: Option<&[u8]>) -> Result<Live> {
        let payload = spec.map(Payload::new).transpose()?;
        let mut cmd = if let Some(payload) = &payload {
            let mut cmd = self.command("exec");
            cmd.args(["--detach", "--process"]).arg(payload.path());
            cmd
        } else {
            let mut cmd = self.command("create");
            cmd.arg("--bundle").arg(&self.bundle);
            cmd
        };
        let pid_file = self.work.join(if spec.is_some() {
            "exec.pid"
        } else {
            "init.pid"
        });
        let _exec_pid = spec.map(|_| Unlink(pid_file.clone()));
        let socket = Unlink(self.work.join("console.sock"));
        cmd.arg("--pid-file").arg(&pid_file);
        let streams = Prepared::attach(io, &mut cmd, &socket.0).await?;
        self.run(cmd).await?;
        let pid = read_pid(&pid_file)?;
        let process =
            Pid::from_raw(pid as i32).ok_or_else(|| Error::internal("empty process ID"))?;
        let fd = process::pidfd_open(process, PidfdFlags::empty())?;
        // A detached OCI process is adopted by this subreaper. Before exposing
        // a signal handle, verify that it is our child without consuming exit.
        process::waitid(
            WaitId::PidFd(fd.as_fd()),
            WaitIdOptions::NOHANG | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        )?;
        let streams = match streams.connected().await {
            Ok(streams) => streams,
            Err(error) => {
                let _ = sys::signal(&fd, libc::SIGKILL as u32);
                return Err(error);
            }
        };
        Ok(Live { pid, fd, streams })
    }

    pub async fn control(&self, action: &str) -> Result<()> {
        self.run(self.command(action)).await
    }

    pub async fn update(&self, resources: &[u8]) -> Result<()> {
        model::json(resources)?;
        let payload = Payload::new(resources)?;
        let mut cmd = self.command("update");
        cmd.arg("--resources").arg(payload.path());
        self.run(cmd).await
    }

    pub async fn delete(&self) -> Result<()> {
        let mut cmd = self.command("delete");
        cmd.arg("--force");
        self.run(cmd).await
    }
}

fn read_pid(file: &Path) -> Result<u32> {
    fs::read_to_string(file)?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|&pid| pid > 1 && pid <= i32::MAX as u32)
        .ok_or_else(|| Error::internal("invalid OCI process ID"))
}

/// The classic overlay2 store supplies a mounted root in the OCI config.
/// A single bind is also supported for callers supplying a rootfs mount.
pub fn mount_root(bundle: &Path, mounts: &[Mount]) -> Result<()> {
    let mount = match mounts {
        [] => return Ok(()),
        [mount] if mount.kind == "bind" && matches!(mount.target.as_str(), "" | "/") => mount,
        _ => {
            return Err(Error::unsupported(
                "expected a mounted overlay2 root or a bind rootfs",
            ));
        }
    };
    let source = Path::new(&mount.source);
    let root = bundle.join("rootfs");
    if !source.is_absolute() || !source.is_dir() || !fs::symlink_metadata(&root)?.is_dir() {
        return Err(Error::invalid("invalid bind rootfs"));
    }
    let mut flags = MountFlags::empty();
    let mut recursive = false;
    for option in &mount.options {
        match option.as_str() {
            "rw" | "bind" | "private" | "rprivate" => {}
            "rbind" => recursive = true,
            "ro" => flags |= MountFlags::RDONLY,
            "nosuid" => flags |= MountFlags::NOSUID,
            "nodev" => flags |= MountFlags::NODEV,
            "noexec" => flags |= MountFlags::NOEXEC,
            _ => return Err(Error::unsupported("unsupported bind rootfs option")),
        }
    }
    if recursive && !flags.is_empty() {
        return Err(Error::unsupported(
            "recursive rootfs restrictions require mount_setattr",
        ));
    }
    sys::private_mounts()?;
    if recursive {
        mount::mount_bind_recursive(source, &root)?;
    } else {
        mount::mount_bind(source, &root)?;
        if !flags.is_empty() {
            mount::mount_remount(&root, flags | MountFlags::BIND, "")?;
        }
    }
    Ok(())
}
