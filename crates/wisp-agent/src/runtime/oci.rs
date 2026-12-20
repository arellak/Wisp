//! Boundary between Wisp's task supervisor and OCI isolation. The pinned
//! runc or crun binary consumes Moby's original bundle, including seccomp, capabilities,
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
    model::{self, Delete},
    reservation::Reservation,
    rpc::{Error, Result},
    streams::{Prepared, Streams},
    sys,
    timings::{Mark, Timings},
    wire::{Io, Mount},
};

pub const RUN_DIR: &str = "/run/wisp-runtime";
const CRUN_STATE: &str = "/run/wisp-crun-v1";
const RUNC: &str = "/usr/local/bin/runc";
const CRUN: &str = "/usr/local/bin/crun";
const COMMAND_LIMIT: Duration = Duration::from_secs(30);

pub struct Runtime {
    pub crun: bool,
    pub(super) timings: Timings,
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
    pub async fn adopt(pid: u32, streams: Prepared) -> Result<Self> {
        let process =
            Pid::from_raw(pid as i32).ok_or_else(|| Error::internal("empty process ID"))?;
        let fd = process::pidfd_open(process, PidfdFlags::empty())?;
        // A detached OCI process is adopted by this subreaper. Before exposing
        // a signal handle, verify that it is our child without consuming exit.
        loop {
            match process::waitid(
                WaitId::PidFd(fd.as_fd()),
                WaitIdOptions::NOHANG | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            ) {
                Err(rustix::io::Errno::INTR) => continue,
                result => {
                    result?;
                    break;
                }
            }
        }
        let streams = match streams.connected().await {
            Ok(streams) => streams,
            Err(error) => {
                let _ = sys::signal(&fd, libc::SIGKILL as u32);
                return Err(error);
            }
        };
        Ok(Self { pid, fd, streams })
    }

    /// A concurrent runc invocation owns its helper and may still be about to
    /// report the PID of a detached child. Only consume this registered exit.
    pub fn try_wait(&self) -> Result<Option<u32>> {
        let status = loop {
            match process::waitid(
                WaitId::PidFd(self.fd.as_fd()),
                WaitIdOptions::NOHANG | WaitIdOptions::EXITED,
            ) {
                Err(rustix::io::Errno::INTR) => continue,
                result => break result?,
            }
        };
        Ok(status.map(|status| {
            status
                .exit_status()
                .or_else(|| status.terminating_signal().map(|signal| 128 + signal))
                .unwrap_or(255) as u32
        }))
    }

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

struct Operation {
    cmd: Command,
    log: Unlink,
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
    /// crun caches compiled seccomp programs under --root/.cache. Keep
    /// them private to the containerd namespace and outside the disposable
    /// socket directory, so the same Docker ID can restart immediately.
    pub fn state_root(&self) -> PathBuf {
        if self.crun {
            Path::new(CRUN_STATE).join(&self.namespace)
        } else {
            self.work.join("state")
        }
    }

    pub fn prepare_state(&self) -> Result<()> {
        if self.crun {
            model::check_id(&self.namespace)?;
            private_dir(Path::new(CRUN_STATE))?;
            private_dir(&self.state_root())?;
        }
        Ok(())
    }

    // The full exec ID would overflow sockaddr_un.sun_path. Generations
    // are unique within this worker's exclusively locked directory.
    fn path(&self, generation: Option<u64>, extension: &str) -> PathBuf {
        match generation {
            Some(id) => self.work.join(format!("x{id:x}.{extension}")),
            None => {
                let base = match extension {
                    "pid" => "init",
                    "sock" => "console",
                    _ => "oci",
                };
                self.work.join(format!("{base}.{extension}"))
            }
        }
    }

    pub fn socket(&self) -> PathBuf {
        self.work.join("task.sock")
    }

    pub fn init_pid(&self) -> Result<u32> {
        read_pid(&self.work.join("init.pid"))
    }

    pub fn cleanup(&self) {
        for file in ["init.pid", "task.sock"] {
            let _ = fs::remove_file(self.work.join(file));
        }
        if !self.crun {
            let _ = fs::remove_dir(self.state_root());
        }
        if !matches!(
            fs::remove_dir(&self.work),
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty,
        ) {
            return;
        }
        // A killed worker never ran its Unlink guards. Only touch the
        // known artifacts, and never descend into a directory.
        if let Ok(entries) = fs::read_dir(&self.work) {
            for entry in entries.flatten() {
                let file = entry.file_name();
                let Some(name) = file.to_str() else {
                    continue;
                };
                // runc stages each PID file under a dot-prefixed name.
                let name = if name.ends_with(".pid") {
                    name.strip_prefix('.').unwrap_or(name)
                } else {
                    name
                };
                let exec_file = name
                    .strip_prefix('x')
                    .and_then(|s| s.split_once('.'))
                    .is_some_and(|(token, ext)| {
                        matches!(ext, "pid" | "sock" | "log")
                            && (1..=16).contains(&token.len())
                            && token.bytes().all(|b| b.is_ascii_hexdigit())
                    });
                if exec_file || matches!(name, "init.pid" | "exec.pid" | "console.sock" | "oci.log")
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let _ = fs::remove_dir(&self.work);
    }

    fn command(&self, action: &str, generation: Option<u64>) -> Operation {
        let mut cmd = Command::new(if self.crun { CRUN } else { RUNC });
        if self.crun {
            cmd.arg("--cgroup-manager=cgroupfs");
        }
        let log = Unlink(self.path(generation, "log"));
        cmd.env_clear()
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .arg("--root")
            .arg(self.state_root())
            .arg("--log")
            .arg(&log.0)
            .args(["--log-format", "json", action])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        Operation { cmd, log }
    }

    async fn run(&self, Operation { mut cmd, log }: Operation) -> Result<()> {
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
                .unwrap_or_else(|| format!("OCI runtime returned {status}"));
            return Err(Error::internal(detail));
        }
        Ok(())
    }

    pub async fn launch(&self, io: &Io, exec: Option<(u64, Vec<u8>)>) -> Result<Live> {
        let generation = exec.as_ref().map(|(token, _)| *token);
        let payload = exec.map(|(_, bytes)| Payload::new(&bytes)).transpose()?;
        let mut operation = if let Some(payload) = &payload {
            let mut operation = self.command("exec", generation);
            operation
                .cmd
                .args(["--detach", "--process"])
                .arg(payload.path());
            operation
        } else {
            let mut operation = self.command("create", None);
            operation.cmd.arg("--bundle").arg(&self.bundle);
            operation
        };
        let pid_file = self.path(generation, "pid");
        let _exec_pid = generation.map(|_| Unlink(pid_file.clone()));
        let socket = Unlink(self.path(generation, "sock"));
        operation.cmd.arg("--pid-file").arg(&pid_file);
        let streams = Prepared::attach(io, &mut operation.cmd, &socket.0).await?;
        if generation.is_none() {
            self.timings.mark(Mark::CreateOci);
        }
        self.run(operation).await?;
        if generation.is_none() {
            self.timings.mark(Mark::CreatedOci);
        }
        drop(payload);
        Live::adopt(read_pid(&pid_file)?, streams).await
    }

    pub async fn control(&self, action: &str) -> Result<()> {
        self.run(self.command(action, None)).await
    }

    pub async fn update(&self, resources: &[u8]) -> Result<()> {
        model::json(resources)?;
        let payload = Payload::new(resources)?;
        let mut operation = self.command("update", None);
        operation.cmd.arg("--resources").arg(payload.path());
        self.run(operation).await
    }

    fn delete_command(&self, mode: Delete) -> Operation {
        let mut operation = self.command("delete", None);
        if mode == Delete::Force {
            operation.cmd.arg("--force");
        }
        operation
    }

    pub async fn force_delete(&self, owner: Option<&Reservation>) -> Result<()> {
        self.delete(Delete::Force, owner, None).await
    }

    pub async fn delete(
        &self,
        mode: Delete,
        owner: Option<&Reservation>,
        isolated_pid: Option<u32>,
    ) -> Result<()> {
        if !self.crun {
            return self.delete_oci(mode, None).await;
        }
        let state = self.state_root().join(&self.id);
        let recovered = match owner {
            Some(_) => None,
            None => Reservation::load(&self.work, &self.id)?,
        };
        let Some(reservation) = owner.or(recovered.as_ref()) else {
            if state.try_exists()? {
                return Err(Error::state(
                    "cannot remove crun state without a cgroup reservation",
                ));
            }
            return Ok(());
        };
        let status = if state.try_exists()? {
            self.timings.mark(Mark::DeleteOci);
            if mode == Delete::Exited
                && let Some(pid) = isolated_pid
                && self.namespace == "moby"
                && std::env::var("WISP_FAST_SHIM_DELETE").as_deref() == Ok("1")
                && self.try_isolated_delete(&state, pid, reservation).await?
            {
                return Ok(());
            }
            // Revalidate immediately before any ordinary helper, including
            // after a failed private mount. Recovery can lack a live leaf.
            if !reservation.current()? && mode == Delete::Exited {
                return Err(Error::state("reserved crun cgroup disappeared"));
            }
            let status = self.delete_oci(mode, Some(reservation)).await;
            self.timings.mark(Mark::DeletedOci);
            status
        } else {
            Ok(())
        };
        reservation.current()?;
        reservation.drain().await?;
        status?;
        if state.try_exists()? {
            return Err(Error::state("crun left task state after deletion"));
        }
        reservation.release()?;
        Ok(())
    }

    // GH-310: crun 1.31 installs an inotify watch even on a proven empty
    // group. Its close can wait for an fsnotify grace period.
    async fn try_isolated_delete(
        &self,
        state: &Path,
        pid: u32,
        reservation: &Reservation,
    ) -> Result<bool> {
        if !self.isolated_state(state, pid).unwrap_or(false)
            || !reservation.empty_leaf().unwrap_or(false)
        {
            return Ok(false);
        }
        let mut operation = self.delete_command(Delete::Exited);
        sys::isolate_crun_delete(&mut operation.cmd);
        if let Err(error) = self.run(operation).await {
            if state.try_exists()? {
                return Ok(false);
            }
            return Err(error);
        }
        self.timings.mark(Mark::DeletedOci);
        // Never retire the leaf while a subsequent retry could still need
        // to invoke the runtime by name.
        if state.try_exists()? {
            return Err(Error::state("crun left task state after deletion"));
        }
        reservation.current()?;
        reservation.retire_empty()?;
        reservation.release()?;
        Ok(true)
    }

    fn isolated_state(&self, state: &Path, pid: u32) -> Result<bool> {
        let config = state_file(&state.join("config.json"))?;
        let group = model::cgroup(&config, &self.id)?;
        let status = model::json(&state_file(&state.join("status"))?)?;
        let path = format!("/{}/{}", crate::cgroup::CONTAINERS, self.id);
        Ok(group.isolated_delete
            && status["pid"] == pid
            && status["cgroup-path"] == path
            && status["systemd-cgroup"].as_bool() == Some(false)
            && status["bundle"].as_str().map(Path::new) == Some(self.bundle.as_path())
            && status.get("rootfs-mount-id").is_none())
    }

    async fn delete_oci(&self, mode: Delete, owner: Option<&Reservation>) -> Result<()> {
        // GH-310: force sleeps 100 ms even for an exited init. Fall back
        // once if runc's own state check disagrees with our observation.
        match self.run(self.delete_command(mode)).await {
            Err(error) if mode == Delete::Exited => {
                if let Some(owner) = owner
                    && !owner.current()?
                {
                    return Err(error);
                }
                self.run(self.delete_command(Delete::Force)).await
            }
            result => result,
        }
    }
}

fn state_file(path: &Path) -> io::Result<Vec<u8>> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    const LIMIT: u64 = 4 << 20;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return Err(io::Error::other("unexpected crun state file"));
    }
    let mut contents = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut contents)?;
    if contents.len() as u64 != metadata.len() {
        return Err(io::Error::other("crun state changed while reading"));
    }
    Ok(contents)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime(work: PathBuf) -> Runtime {
        Runtime {
            crun: false,
            timings: Timings::default(),
            id: "abc".into(),
            namespace: "moby".into(),
            bundle: work.clone(),
            work,
        }
    }

    #[test]
    fn compiled_filters_can_outlive_a_task_without_blocking_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = runtime(dir.path().join("socket-dir"));
        fs::create_dir(&task.work).unwrap();
        assert_eq!(task.state_root(), task.work.join("state"));
        task.crun = true;
        let root = task.state_root();
        assert!(!root.starts_with(&task.work));
        task.cleanup();
        fs::create_dir(&task.work).unwrap();
        assert_eq!(task.state_root(), root);
        task.namespace = "other".into();
        assert_ne!(task.state_root(), root);
        task.namespace = "../escape".into();
        assert!(task.prepare_state().is_err());
    }

    #[test]
    fn the_combined_shim_selects_only_the_pinned_crun_program() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = runtime(dir.path().to_owned());
        assert_eq!(task.command("start", None).cmd.as_std().get_program(), RUNC);
        task.crun = true;
        for action in ["create", "start", "exec", "delete", "update"] {
            let operation = task.command(action, None);
            let command = operation.cmd.as_std();
            assert_eq!(command.get_program(), CRUN);
            assert!(
                command
                    .get_args()
                    .any(|arg| arg == "--cgroup-manager=cgroupfs"),
            );
        }
    }

    #[test]
    fn distinct_console_endpoints_fit_the_linux_socket_path_limit() {
        let task = runtime(Path::new(RUN_DIR).join("0".repeat(64)));
        let mut files = std::collections::BTreeSet::new();
        for token in [None, Some(1), Some(2), Some(u64::MAX)] {
            for name in ["pid", "sock", "log"] {
                let path = task.path(token, name);
                assert!(path.as_os_str().len() < 108);
                assert!(files.insert(path));
            }
        }
    }

    #[test]
    fn crash_cleanup_removes_only_known_exec_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let task = runtime(dir.path().to_owned());
        fs::create_dir(dir.path().join("x3.sock")).unwrap();
        fs::write(dir.path().join("external.log"), b"keep").unwrap();
        let staged = [".init.pid", ".exec.pid", ".x2a.pid"];
        for file in staged {
            fs::write(dir.path().join(file), b"").unwrap();
        }
        for ext in ["pid", "log", "sock"] {
            fs::write(task.path(Some(42), ext), b"").unwrap();
        }
        task.cleanup();
        for file in staged {
            assert!(!dir.path().join(file).exists());
        }
        for ext in ["pid", "log", "sock"] {
            assert!(!task.path(Some(42), ext).exists());
        }
        assert!(dir.path().join("x3.sock").is_dir());
        assert_eq!(fs::read(dir.path().join("external.log")).unwrap(), b"keep");
        fs::remove_dir(dir.path().join("x3.sock")).unwrap();
        fs::remove_file(dir.path().join("external.log")).unwrap();
        task.cleanup();
        assert!(!dir.path().exists());
    }

    #[test]
    fn private_delete_rechecks_cruns_saved_spec_and_runtime_state() {
        let dir = tempfile::tempdir().unwrap();
        let task = runtime(dir.path().to_owned());
        let state = dir.path();
        let config_path = state.join("config.json");
        let status_path = state.join("status");
        let mut config = serde_json::json!({
            "linux": {
                "cgroupsPath": "/wisp/containers/abc",
                "namespaces": [{"type":"mount"}, {"type":"pid"}],
            },
        });
        let status = serde_json::json!({
            "pid": 42,
            "bundle": task.bundle,
            "cgroup-path": "/wisp/containers/abc",
            "systemd-cgroup": false,
        });
        fs::write(&config_path, config.to_string()).unwrap();
        assert!(task.isolated_state(state, 42).is_err());
        fs::write(&status_path, status.to_string()).unwrap();
        assert!(task.isolated_state(state, 42).unwrap());
        assert!(!task.isolated_state(state, 43).unwrap());
        for (field, value) in [
            ("bundle", serde_json::json!("/other")),
            ("cgroup-path", serde_json::json!("/wisp/containers/xyz")),
            ("systemd-cgroup", serde_json::json!(true)),
            ("rootfs-mount-id", serde_json::json!(7)),
        ] {
            let mut other = status.clone();
            other[field] = value;
            fs::write(&status_path, other.to_string()).unwrap();
            assert!(!task.isolated_state(state, 42).unwrap());
        }
        fs::write(&status_path, status.to_string()).unwrap();
        config["hooks"] = serde_json::json!({"poststop": [{"path": "/bin/true"}]});
        fs::write(&config_path, config.to_string()).unwrap();
        assert!(!task.isolated_state(state, 42).unwrap());
        fs::remove_file(&config_path).unwrap();
        std::os::unix::fs::symlink(&status_path, config_path).unwrap();
        assert!(task.isolated_state(state, 42).is_err());
    }

    #[test]
    fn only_a_proven_exit_omits_the_forced_delete_argument() {
        let dir = tempfile::tempdir().unwrap();
        let task = runtime(dir.path().to_owned());
        for (mode, expected) in [(Delete::Force, true), (Delete::Exited, false)] {
            let operation = task.delete_command(mode);
            let mut args = operation.cmd.as_std().get_args();
            assert_eq!(args.any(|arg| arg == "--force"), expected);
        }
    }
}
