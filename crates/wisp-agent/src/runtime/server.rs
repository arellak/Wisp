//! Bootstrap, serve and recover one private task socket. Losing the
//! containerd connection does not terminate a live task.

use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{fs::DirBuilderExt, net::UnixListener as Listener, process::CommandExt},
    },
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use prost::Message;
use rustix::process::{Pid, set_child_subreaper};
use tokio::{
    net::UnixListener,
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    task::JoinSet,
    time::{Instant, sleep, timeout},
};

use super::{
    bootstrap::{Action, Args},
    events::{self, Events},
    group::Group,
    oci::{self, RUN_DIR, Runtime},
    rpc::{self, Error, Result},
    streams,
    task::Task,
    timings::{Mark, Timings},
    wire,
};

const IDLE: Duration = Duration::from_secs(60);
const MAX_BOOTSTRAP: u64 = 10 << 20;
const READY: u8 = 1;

pub fn run() -> Result<()> {
    let args = Args::parse(env::args())?;
    let name = if args.crun { "wisp-crun" } else { "wisp" };
    match args.action {
        Action::Version => {
            println!("containerd-shim-{name}-v2 {}", crate::VERSION);
            return Ok(());
        }
        Action::Info => {
            return reply(wire::RuntimeInfo {
                name: format!("io.containerd.{name}.v2"),
                version: Some(wire::RuntimeVersion {
                    version: crate::VERSION.into(),
                }),
            });
        }
        _ => {}
    }
    let runtime = Runtime {
        crun: args.crun,
        timings: Timings::start(args.crun && args.action == Action::Serve),
        namespace: args.namespace.clone(),
        id: args.id.clone(),
        bundle: fs::canonicalize(args.bundle.as_deref().unwrap_or(Path::new(".")))?,
        work: Path::new(RUN_DIR).join(args.key()),
    };
    oci::private_dir(Path::new(RUN_DIR))?;
    runtime.prepare_state()?;
    if args.action == Action::Start {
        return start(&args, &runtime);
    }
    oci::private_dir(&runtime.work)?;
    let directory = File::open(&runtime.work)?;
    directory
        .try_lock()
        .map_err(|_| Error::state("task supervisor is still active"))?;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    if args.action == Action::Delete {
        // Out-of-band recovery, only after the owner of the directory lock
        // has died. Never send a signal using a stale PID from a file.
        let pid = runtime.init_pid().unwrap_or_default();
        let _ = fs::remove_file(runtime.work.join("oci.log"));
        if runtime.crun || runtime.state_root().join(&runtime.id).try_exists()? {
            executor.block_on(runtime.force_delete(None))?;
        }
        runtime.cleanup();
        return reply(wire::Deleted {
            pid,
            exit_status: 137,
            exited_at: Some(events::now()),
        });
    }
    set_child_subreaper(Some(Pid::INIT))?;
    let address = args.events(&[], env::var("TTRPC_ADDRESS").ok())?;
    let listener = Listener::from(io::stdin().as_fd().try_clone_to_owned()?);
    listener.set_nonblocking(true)?;
    executor.block_on(serve(runtime, address, listener))
}

fn reply(message: impl Message) -> Result<()> {
    io::stdout().write_all(&message.encode_to_vec())?;
    Ok(())
}

fn start(args: &Args, runtime: &Runtime) -> Result<()> {
    let mut input = Vec::new();
    io::stdin()
        .take(MAX_BOOTSTRAP + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > MAX_BOOTSTRAP {
        return Err(Error::invalid("bootstrap message too large"));
    }
    let address = args.events(&input, env::var("TTRPC_ADDRESS").ok())?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&runtime.work)
        .map_err(|error| Error::internal(format!("cannot reserve task directory: {error}")))?;
    if let Err(error) = spawn(runtime, &address) {
        runtime.cleanup();
        return Err(error);
    }
    let address = format!("unix://{}", runtime.socket().display());
    if input.is_empty() {
        // Pre-2.3 containerd expects its endpoint as JSON.
        print!(
            "{}",
            serde_json::json!({"version": 3, "address": address, "protocol": "ttrpc"}),
        );
        return Ok(());
    }
    reply(wire::Endpoint {
        version: 3,
        address,
        protocol: "ttrpc".into(),
    })
}

fn spawn(runtime: &Runtime, events: &str) -> Result<()> {
    let socket = Listener::bind(runtime.socket())?;
    let mut child = Command::new(env::current_exe()?)
        .args(runtime.crun.then_some("--crun"))
        .args([
            "-namespace",
            &runtime.namespace,
            "-id",
            &runtime.id,
            "serve",
        ])
        .env("TTRPC_ADDRESS", events)
        .current_dir(&runtime.bundle)
        .process_group(0)
        .stdin(Stdio::from(OwnedFd::from(socket)))
        .stdout(Stdio::piped())
        .stderr(streams::shim_log())
        .spawn()?;
    // The launcher exits after the worker owns the lock, subreaper and
    // listener. containerd then adopts the long-lived worker.
    let mut marker = [0];
    let ready = child
        .stdout
        .take()
        .is_some_and(|mut pipe| pipe.read_exact(&mut marker).is_ok());
    if !ready || marker != [READY] {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Error::internal("task supervisor failed to become ready"));
    }
    Ok(())
}

async fn serve(runtime: Runtime, address: String, listener: Listener) -> Result<()> {
    let (events, queue) = Events::channel(&runtime.namespace);
    let mut task = Task::new(runtime, events);
    let publisher = tokio::spawn(events::publish(address, queue));
    let mut result = run_loop(&mut task, UnixListener::from_std(listener)?).await;
    // Termination or a socket error can happen mid-launch. The children
    // must finish using their bundle before forced teardown starts.
    while let Some(done) = task.launches.join_next().await {
        let finished = match done {
            Ok(started) => task.complete(started).await,
            Err(error) => Err(io::Error::other(error).into()),
        };
        result = result.and(finished);
    }
    task.cleanup_before_exit().await?;
    task.runtime.cleanup();
    task.runtime.timings.mark(Mark::Cleaned);
    drop(task);
    // Shutdown is acknowledged before disconnecting. Drain pending exit
    // and deletion events, bounded in case containerd itself disappeared.
    let _ = timeout(Duration::from_secs(4), publisher).await;
    result
}

async fn run_loop(task: &mut Task, listener: UnixListener) -> Result<()> {
    let mut children = signal(SignalKind::child())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let (tx, mut calls) = mpsc::channel(32);
    let mut waiting: Option<rpc::Call> = None;
    let mut connections = JoinSet::new();
    let idle = sleep(IDLE);
    tokio::pin!(idle);
    task.runtime.timings.mark(Mark::Ready);
    io::stdout().write_all(&[READY])?;
    io::stdout().flush()?;
    loop {
        if let Some(call) = waiting.take_if(|call| !task.blocked(&call.request)) {
            if let Some(ack) = task.dispatch(call).await {
                let _ = timeout(Duration::from_secs(2), ack).await;
                task.runtime.timings.mark(Mark::Shutdown);
                return Ok(());
            }
            if task.empty() {
                idle.as_mut().reset(Instant::now() + IDLE);
            }
        }
        tokio::select! {
            Some(done) = task.launches.join_next(), if !task.launches.is_empty() => {
                task.complete(done.map_err(io::Error::other)?).await?;
                task.reap().await?;
            }
            _ = children.recv() => task.reap().await?,
            _ = terminate.recv() => return Ok(()),
            _ = &mut idle, if task.empty() => return Ok(()),
            changed = Group::changed(task.group.as_ref()) => {
                if changed.is_err() && let Some(group) = &mut task.group {
                    group.stop_watching();
                }
                task.check_oom().await;
            }
            accepted = listener.accept(), if connections.len() < 16 => {
                let (stream, _) = accepted?;
                if stream.peer_cred()?.uid() == 0 {
                    connections.spawn(rpc::serve(stream, tx.clone()));
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            Some(call) = calls.recv(), if waiting.is_none() => waiting = Some(call),
        }
    }
}
