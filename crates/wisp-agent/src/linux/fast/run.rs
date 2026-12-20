//! One short task per foreground OCI invocation. The runner owns every descendant
//! through a unique cgroup and does not report completion before cleanup.

mod exit_watch;
#[cfg(test)]
mod tests;
mod timings;

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    task::{JoinHandle, spawn_blocking},
    time::{sleep, timeout},
};
use wisp_agent_proto::{
    daemon::CGROUP_PARENT,
    task::{STREAM_LIMIT, TaskResult},
};

use super::{
    cache::{self, Job, OCI},
    mounts, network,
};
use crate::runtime::Reservation;
use exit_watch::ExitWatch;
use timings::{Event, Timings};

const CRUN: &str = "/usr/local/bin/crun";
const LIMIT: Duration = Duration::from_secs(10);

// The common policy has no sockets, new namespaces, mount administration,
// tracing, kernel modules, device creation or access to the host's session keys.
const ALLOWED: &[&str] = &[
    "access",
    "arch_prctl",
    "brk",
    "capget",
    "chdir",
    "chmod",
    "clock_getres",
    "clock_gettime",
    "clock_nanosleep",
    "close",
    "close_range",
    "copy_file_range",
    "dup",
    "dup2",
    "dup3",
    "epoll_create1",
    "epoll_ctl",
    "epoll_pwait",
    "epoll_wait",
    "eventfd2",
    "execve",
    "exit",
    "exit_group",
    "faccessat",
    "faccessat2",
    "fchdir",
    "fchmod",
    "fchmodat",
    "fcntl",
    "fdatasync",
    "fgetxattr",
    "flock",
    "fork",
    "fstat",
    "fstatfs",
    "fsync",
    "ftruncate",
    "futex",
    "getcwd",
    "getdents",
    "getdents64",
    "getegid",
    "geteuid",
    "getgid",
    "getgroups",
    "getitimer",
    "getpgid",
    "getpgrp",
    "getpid",
    "getppid",
    "getrandom",
    "getresgid",
    "getresuid",
    "getrlimit",
    "getrusage",
    "getsid",
    "gettid",
    "gettimeofday",
    "getuid",
    "getxattr",
    "ioctl",
    "kill",
    "link",
    "linkat",
    "lseek",
    "lstat",
    "madvise",
    "mkdir",
    "mkdirat",
    "mmap",
    "mprotect",
    "mremap",
    "munmap",
    "nanosleep",
    "newfstatat",
    "open",
    "openat",
    "openat2",
    "pipe",
    "pipe2",
    "poll",
    "ppoll",
    "prctl",
    "pread64",
    "prlimit64",
    "pselect6",
    "pwrite64",
    "read",
    "readlink",
    "readlinkat",
    "readv",
    "rename",
    "renameat",
    "renameat2",
    "restart_syscall",
    "rmdir",
    "rseq",
    "rt_sigaction",
    "rt_sigpending",
    "rt_sigprocmask",
    "rt_sigreturn",
    "rt_sigsuspend",
    "rt_sigtimedwait",
    "sched_getaffinity",
    "sched_yield",
    "select",
    "sendfile",
    "set_robust_list",
    "set_tid_address",
    "setitimer",
    "setpgid",
    "setsid",
    "sigaltstack",
    "stat",
    "statfs",
    "statx",
    "symlink",
    "symlinkat",
    "sysinfo",
    "tgkill",
    "time",
    "times",
    "truncate",
    "umask",
    "uname",
    "unlink",
    "unlinkat",
    "utimensat",
    "vfork",
    "wait4",
    "waitid",
    "write",
    "writev",
];

struct Peer {
    path: String,
    port: u16,
}

fn allow_client(syscalls: &mut Vec<Value>) {
    // The isolated link and proxy enforce the destination. Seccomp cannot
    // inspect a sockaddr, but can restrict the family, type and protocol.
    for protocol in [0, libc::IPPROTO_TCP] {
        syscalls.push(json!({
            "names": ["socket"], "action": "SCMP_ACT_ALLOW", "args": [
                {"index": 0, "op": "SCMP_CMP_EQ", "value": libc::AF_INET},
                {"index": 1, "op": "SCMP_CMP_MASKED_EQ",
                 "value": !(libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) as u32,
                 "valueTwo": libc::SOCK_STREAM},
                {"index": 2, "op": "SCMP_CMP_EQ", "value": protocol}
            ]
        }));
    }
    syscalls.push(json!({
        "names": ["connect", "getpeername", "getsockname", "getsockopt",
                  "recvfrom", "sendto", "shutdown"],
        "action": "SCMP_ACT_ALLOW"
    }));
    for (level, option) in [
        (libc::IPPROTO_TCP, libc::TCP_NODELAY),
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE),
    ] {
        syscalls.push(json!({
            "names": ["setsockopt"], "action": "SCMP_ACT_ALLOW", "args": [
                {"index": 1, "op": "SCMP_CMP_EQ", "value": level},
                {"index": 2, "op": "SCMP_CMP_EQ", "value": option}
            ]
        }));
    }
}

#[cfg(test)]
pub(super) fn spec(id: &str, argv: &[String]) -> Value {
    task_spec(id, argv, None)
}

fn task_spec(id: &str, argv: &[String], peer: Option<Peer>) -> Value {
    let namespace_flags = libc::CLONE_NEWCGROUP
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWNET
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWUSER
        | libc::CLONE_NEWUTS;
    let mut syscalls = vec![
        json!({"names": ALLOWED, "action": "SCMP_ACT_ALLOW"}),
        json!({"names": ["clone"], "action": "SCMP_ACT_ALLOW", "args": [{
            "index": 0, "value": namespace_flags, "valueTwo": 0, "op": "SCMP_CMP_MASKED_EQ"
        }]}),
        json!({"names": ["clone3"], "action": "SCMP_ACT_ERRNO", "errnoRet": libc::ENOSYS}),
    ];
    let mut netns = json!({"type": "network"});
    let mut env = vec![
        "PATH=/usr/local/bin:/usr/bin:/bin".to_owned(),
        "HOME=/tmp".to_owned(),
        "LANG=C".to_owned(),
    ];
    if let Some(Peer { path, port }) = peer {
        netns["path"] = Value::String(path);
        env.push(format!("WISP_PEER=192.0.2.1:{port}"));
        allow_client(&mut syscalls);
    }
    let process = json!({
        "terminal": false,
        "user": { "uid": 65534, "gid": 65534 },
        "args": argv,
        "env": env,
        "cwd": "/",
        "capabilities": {
            "bounding": [], "effective": [], "permitted": [], "inheritable": [], "ambient": []
        },
        "noNewPrivileges": true,
        "oomScoreAdj": 0,
        "rlimits": [
            { "type": "RLIMIT_NOFILE", "hard": 256, "soft": 256 },
            { "type": "RLIMIT_CORE", "hard": 0, "soft": 0 }
        ]
    });
    json!({
        "ociVersion": "1.1.0",
        "root": { "path": "rootfs", "readonly": false },
        "process": process,
        "hostname": "wisp-task",
        "mounts": [
            { "destination": "/proc", "type": "proc", "source": "proc",
              "options": ["nosuid", "nodev", "noexec", "ro"] },
            { "destination": "/dev", "type": "tmpfs", "source": "tmpfs",
              "options": ["nosuid", "noexec", "mode=755", "size=1m"] },
            { "destination": "/tmp", "type": "tmpfs", "source": "tmpfs",
              "options": ["nosuid", "nodev", "noexec", "mode=1777", "size=16m", "nr_inodes=4096"] }
        ],
        "linux": {
            "namespaces": [
                {"type": "pid"}, netns, {"type": "mount"},
                {"type": "uts"}, {"type": "ipc"}, {"type": "cgroup"}
            ],
            "cgroupsPath": format!("{CGROUP_PARENT}/{id}"),
            "resources": {
                "memory": {"limit": 268435456, "swap": 268435456},
                "pids": {"limit": 64},
                "cpu": {"period": 100000, "quota": 100000}
            },
            "rootfsPropagation": "private",
            "maskedPaths": [
                "/proc/acpi", "/proc/asound", "/proc/interrupts", "/proc/kcore",
                "/proc/keys", "/proc/latency_stats", "/proc/scsi", "/proc/timer_list",
                "/proc/timer_stats", "/proc/sched_debug"
            ],
            "seccomp": {"defaultAction": "SCMP_ACT_ERRNO", "syscalls": syscalls}
        }
    })
}

fn group(id: &str) -> io::Result<PathBuf> {
    if !cache::valid_id(id) {
        return Err(io::Error::other("invalid task group"));
    }
    Ok(PathBuf::from(format!("/sys/fs/cgroup{CGROUP_PARENT}/{id}")))
}

fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::other("unexpected task state entry")),
        Err(e) => Err(e),
    }
}

fn command() -> Command {
    let mut cmd = Command::new(CRUN);
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .arg("--root")
        .arg(OCI)
        .arg("--cgroup-manager=cgroupfs")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn finish(reservation: Reservation, state: &Path, launched: bool) -> io::Result<()> {
    // Foreground crun does its own normal teardown. An interrupted run has
    // no host mounts or hooks. Once its group is gone, discard only its
    // private metadata without sending a second command to a PID or name.
    if present(state)? {
        if !launched {
            return Err(io::Error::other("unexpected state before task launch"));
        }
        reservation.verify_retired()?;
        fs::remove_dir_all(state)?;
    }
    reservation.release()
}

pub(super) fn recover(work: &Path, leaf: &Path, state: &Path) -> io::Result<()> {
    // The store lock excludes a current worker. A crash can leave an empty
    // marker between create_new and mkdir, or after a completed rollback.
    // Only the private bundle remains, so no external resource needs removal.
    let active = present(leaf)?;
    let recorded = present(state)?;
    if !active && !recorded {
        return Ok(());
    }
    let Some(reservation) = Reservation::read(work, leaf)? else {
        return Err(io::Error::other("missing task cgroup reservation"));
    };
    reservation.retire_empty()?;
    finish(reservation, state, true)
}

async fn cleanup(id: &str, reservation: Reservation, launched: bool) -> io::Result<()> {
    if launched {
        reservation.drain().await?;
    } else {
        reservation.retire_empty()?;
    }
    finish(reservation, &Path::new(OCI).join(id), launched)
}

#[cfg(test)]
pub(super) async fn read_output(input: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    read_stream(input, None).await
}

async fn read_stream(
    input: impl AsyncRead + Unpin,
    timings: Option<&Timings>,
) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut input = input.take((STREAM_LIMIT + 1) as u64);
    if let Some(timings) = timings {
        if input.read_buf(&mut out).await? == 0 {
            return Ok(out);
        }
        timings.mark(Event::First);
    }
    input.read_to_end(&mut out).await?;
    if out.len() > STREAM_LIMIT {
        return Err(io::Error::other("task output exceeds 64 KiB per stream"));
    }
    Ok(out)
}

async fn cancelled(stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        sleep(Duration::from_millis(50)).await;
    }
}

fn launch(
    job: &Job,
    argv: &[String],
    stop: &AtomicBool,
    deadline: Instant,
    peer: Option<Peer>,
) -> io::Result<(Reservation, io::Result<Child>)> {
    let leaf = group(&job.slot.id)?;
    if present(&Path::new(OCI).join(&job.slot.id))? {
        return Err(io::Error::other("task state already exists"));
    }
    let mut file = fs::File::create_new(job.slot.path.join("config.json"))?;
    let spec = task_spec(&job.slot.id, argv, peer);
    file.write_all(&serde_json::to_vec(&spec).map_err(io::Error::other)?)?;
    drop(file);
    let pid_file = job.slot.path.join("init.pid");
    let mut cmd = command();
    cmd.arg("run")
        .arg("--bundle")
        .arg(&job.slot.path)
        .arg("--pid-file")
        .arg(&pid_file)
        .arg(&job.slot.id)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    mounts::configure(&mut cmd, job)?;
    cache::check_ready(stop, deadline)?;
    let reservation = Reservation::create(&job.slot.path, &leaf)?;
    // Return the proof even if spawn (including its mount setup) fails.
    let child = cache::check_ready(stop, deadline).and_then(|()| cmd.spawn());
    Ok((reservation, child))
}

async fn collect(
    child: &mut Child,
    job: &Job,
    stop: &AtomicBool,
    timings: &Timings,
) -> io::Result<TaskResult> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing task stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing task stderr"))?;
    let wait = async {
        let status = child.wait().await?;
        timings.mark(Event::Exit);
        io::Result::Ok(status)
    };
    let profile = timings.enabled().then_some(timings);
    let (stdout, stderr, status) = tokio::select! {
        result = async {
            tokio::try_join!(read_stream(stdout, profile), read_stream(stderr, profile), wait)
        } => result,
        () = sleep(LIMIT) => Err(io::Error::other("fast task exceeded 10 seconds")),
        () = cancelled(stop) => Err(io::Error::other("fast task cancelled during shutdown")),
    }?;
    if !fs::read_to_string(job.slot.path.join("init.pid"))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .is_some_and(|pid| pid > 1)
    {
        return Err(io::Error::other(format!(
            "OCI task failed before start: {}",
            String::from_utf8_lossy(&stderr[..stderr.len().min(1024)]),
        )));
    }
    // crun translates a guest signal into a normal numeric exit code. A
    // signal on the foreground crun process itself is a supervisor failure.
    let code = status
        .code()
        .and_then(|n| u8::try_from(n).ok())
        .ok_or_else(|| {
            io::Error::other(format!("OCI supervisor exited unexpectedly ({status})"))
        })?;
    Ok(TaskResult {
        code,
        stdout,
        stderr,
    })
}

async fn reap(child: &mut Child) -> bool {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return true;
    }
    // A concurrent exit can race the kill. The wait establishes whether
    // the foreground helper can still create state or join the cgroup.
    let _ = child.start_kill();
    matches!(
        timeout(Duration::from_secs(2), child.wait()).await,
        Ok(Ok(_)),
    )
}

struct Staged {
    job: Job,
    reservation: Reservation,
    child: io::Result<Child>,
}

fn verified<T>(stop: &AtomicBool, operation: &str, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|error| {
        stop.store(true, Ordering::Release);
        io::Error::other(format!(
            "task {operation} could not be verified ({error}), restart the fast engine",
        ))
    })
}

async fn joined<T>(stop: &AtomicBool, operation: &str, worker: JoinHandle<T>) -> io::Result<T> {
    verified(stop, operation, worker.await.map_err(io::Error::other))
}

fn discard(slot: cache::Slot, stop: &AtomicBool) -> io::Result<()> {
    verified(stop, "workspace removal", slot.discard())
}

fn stage(
    store: &cache::Store,
    root: Arc<PathBuf>,
    argv: &[String],
    stop: &AtomicBool,
    deadline: Instant,
    peer: Option<Peer>,
) -> io::Result<Staged> {
    cache::check_ready(stop, deadline)?;
    let job = store.take(root)?;
    let (reservation, child) = match launch(&job, argv, stop, deadline, peer) {
        Ok(launch) => launch,
        Err(error) if Reservation::unfinished(&job.slot.path) => {
            store.quarantine(job, stop, None);
            return Err(io::Error::other(format!(
                "task reservation could not be verified ({error}), restart the fast engine",
            )));
        }
        Err(error) => {
            discard(job.slot, stop)?;
            return Err(error);
        }
    };
    Ok(Staged {
        job,
        reservation,
        child,
    })
}

// Keep task errors separate from unverified teardown. Both still require
// closing the network lease and awaiting every replacement worker.
async fn supervise(
    staged: io::Result<Staged>,
    store: &cache::Store,
    stop: &Arc<AtomicBool>,
    timings: &Timings,
    pin: Option<Arc<fs::File>>,
) -> io::Result<io::Result<TaskResult>> {
    let Staged {
        job,
        reservation,
        child,
    } = staged?;
    let launched = child.is_ok();
    let result = match child {
        Ok(mut child) => {
            let result = collect(&mut child, &job, stop, timings).await;
            if result.is_err() && !reap(&mut child).await {
                store.quarantine(job, stop, pin);
                return Err(io::Error::other(
                    "could not reap task supervisor, restart the fast engine",
                ));
            }
            timings.mark(Event::Exit);
            result
        }
        Err(error) => Err(error),
    };
    if let Err(error) = cleanup(&job.slot.id, reservation, launched).await {
        store.quarantine(job, stop, pin);
        return Err(io::Error::other(format!(
            "task cleanup could not be verified ({error}), restart the fast engine",
        )));
    }
    let stopping = stop.clone();
    let discarded = spawn_blocking(move || discard(job.slot, &stopping));
    joined(stop, "workspace worker", discarded).await??;
    Ok(result)
}

async fn settle(
    task: impl Future<Output = io::Result<io::Result<TaskResult>>>,
    close: impl Future<Output = io::Result<()>>,
    watch: Option<ExitWatch>,
    refill: Option<JoinHandle<io::Result<()>>>,
    stop: &AtomicBool,
    timings: &Timings,
) -> io::Result<TaskResult> {
    let complete = async {
        let close = async {
            timings.mark(Event::NetworkStart);
            let result = verified(stop, "network cleanup", close.await);
            timings.mark(Event::NetworkEnd);
            result
        };
        // Never detach cleanup. When the init and all descendants are
        // verifiably gone, link retirement may overlap crun's own teardown.
        // A failed launch or missing proof uses the normal ordered path.
        let (task, closed) = if let Some(watch) = watch {
            tokio::pin!(task);
            tokio::select! {
                biased;
                done = &mut task => (done, close.await),
                () = watch.wait() => tokio::join!(&mut task, close),
            }
        } else {
            (task.await, close.await)
        };
        closed?;
        let result = task?;
        timings.mark(Event::Cleanup);
        io::Result::Ok(result)
    };
    let ready = async {
        if let Some(worker) = refill {
            // A confirmed rollback leaves the next request with a cold
            // cache. A lost worker cannot attest to rollback.
            match joined(stop, "network worker", worker).await? {
                Ok(()) => timings.mark(Event::Refill),
                Err(error) if stop.load(Ordering::Acquire) => return Err(error),
                Err(_) => {}
            }
        }
        io::Result::Ok(())
    };
    let (completed, replenished) = tokio::join!(complete, ready);
    // A speculative replacement error must not hide an unverified teardown.
    replenished.and(completed?)
}

pub(super) async fn execute(
    store: Arc<cache::Store>,
    root: Arc<PathBuf>,
    argv: Vec<String>,
    stop: Arc<AtomicBool>,
    deadline: Instant,
    network: Option<network::Request>,
) -> io::Result<TaskResult> {
    let timings = Timings::start();
    let connected = network.is_some();
    let result = async {
        cache::check_ready(&stop, deadline)?;
        let lease = match network {
            Some(request) => {
                let lease = request.acquire().await;
                timings.mark(Event::Acquire);
                Some(lease?)
            }
            None => None,
        };
        let pin = lease.as_ref().map(network::Lease::pin);
        let peer = lease.as_ref().map(|lease| Peer {
            path: lease.path(),
            port: lease.port(),
        });
        // Spawn waits for mount syscalls. Keep those and bundle I/O off the
        // carrier, but retain the lease here until all descendants exit.
        let staging = {
            let store = store.clone();
            let stop = stop.clone();
            // Pin the original root through network cleanup and replenishment.
            // A concurrent prune must not see an idle cache before that.
            let root = root.clone();
            spawn_blocking(move || stage(&store, root, &argv, &stop, deadline, peer))
        };
        let staged = joined(&stop, "launch", staging).await.flatten();
        let (mount, refill) = match &staged {
            Ok(task) if task.child.is_ok() => {
                let store = store.clone();
                let root = task.job.root.clone();
                let stop = stop.clone();
                let mount = spawn_blocking(move || store.replenish(&root, &stop));
                (
                    Some(mount),
                    lease.as_ref().and_then(network::Lease::replenish),
                )
            }
            _ => (None, None),
        };
        let watch = match (&staged, &lease) {
            (Ok(staged), Some(net)) if staged.child.is_ok() && net.is_bridge() => {
                ExitWatch::new(&staged.job.slot.path, &staged.reservation).ok()
            }
            _ => None,
        };
        let task = supervise(staged, &store, &stop, &timings, pin);
        let close = async {
            match lease {
                Some(lease) => lease.close().await,
                None => Ok(()),
            }
        };
        let result = settle(task, close, watch, refill, &stop, &timings).await;
        if let Some(worker) = mount {
            joined(&stop, "mount replenishment", worker).await?;
        }
        result
    }
    .await;
    timings.report(connected, result.is_ok());
    result
}
