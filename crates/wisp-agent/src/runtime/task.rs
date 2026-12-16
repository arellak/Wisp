//! One task per shim. The owner serializes process mutations and child
//! reaping. Requests that wait for an exit get a watch receiver, so they
//! never block a start, signal, or another client.

use std::{collections::BTreeMap, fs, io, sync::Arc};

use prost::Message;
use rustix::process::{self, WaitOptions};
use tokio::{sync::oneshot, task::JoinSet};

use super::{
    events::{Events, now},
    group::Group,
    model::{self, Phase, Record},
    oci::{self, Live, Runtime},
    reservation::Reservation,
    rpc::{Call, Error, Reply, Result},
    stats,
    timings::Mark,
    wire,
    wire::{Exit, Io, ProcessId, Request},
};

const INIT: &str = "";
const MAX_LAUNCHES: usize = 8;
// Allow overlapping bursts, but never postpone orphan collection forever.
const MAX_BATCH: usize = 8 * MAX_LAUNCHES;

struct Launch {
    token: u64,
    io: Io,
    spec: Vec<u8>,
}

pub(super) struct Started {
    key: String,
    token: u64,
    reply: oneshot::Sender<Result<Reply>>,
    result: Result<Live>,
}

struct Process {
    record: Record,
    live: Option<Live>,
    spec: Option<Vec<u8>>,
}

pub struct Task {
    pub runtime: Arc<Runtime>,
    pub group: Option<Group>,
    pub(super) launches: JoinSet<Started>,
    generation: u64,
    batch: usize,
    processes: BTreeMap<String, Process>,
    events: Events,
    failed_create: Option<Reservation>,
    init_exit: Option<Exit>,
    deleted: Option<wire::Deleted>,
}

impl Task {
    pub fn new(runtime: Runtime, events: Events) -> Self {
        Self {
            runtime: Arc::new(runtime),
            group: None,
            launches: JoinSet::new(),
            generation: 0,
            batch: 0,
            processes: BTreeMap::new(),
            events,
            failed_create: None,
            init_exit: None,
            deleted: None,
        }
    }

    pub fn empty(&self) -> bool {
        self.processes.is_empty()
    }

    // A failed Create has no registered process. Keep its original cgroup
    // pinned across retries, including when Shutdown is never received.
    pub(super) async fn cleanup_before_exit(&mut self) -> Result<()> {
        if let Some(owner) = &self.failed_create {
            self.runtime.force_delete(Some(owner)).await?;
            self.failed_create = None;
        } else if !self.empty() {
            let owner = self
                .group
                .as_ref()
                .and_then(|group| group.reservation.as_ref());
            self.runtime.force_delete(owner).await?;
        } else if self.deleted.is_none()
            && self.runtime.crun
            && Reservation::unfinished(&self.runtime.work)
        {
            // Reservation acquisition itself failed. No launch took place
            // and we have no authority to adopt a marker left behind.
            return Err(Error::state("unresolved crun cgroup reservation"));
        }
        Ok(())
    }

    fn process(&self, key: &str) -> Result<&Process> {
        self.processes
            .get(key)
            .ok_or_else(|| Error::missing("process not found"))
    }

    fn process_mut(&mut self, key: &str) -> Result<&mut Process> {
        self.processes
            .get_mut(key)
            .ok_or_else(|| Error::missing("process not found"))
    }

    fn group(&self) -> Result<&Group> {
        self.group
            .as_ref()
            .ok_or_else(|| Error::missing("task cgroup not found"))
    }

    fn running(&self) -> Result<()> {
        if self.init_exit.is_some() {
            return Err(Error::state("task is exiting"));
        }
        self.process(INIT)?.record.require(Phase::Running)
    }

    /// Hold a conflicting call in receive order without blocking completion,
    /// signal handling or output pumps. CloseIO and ResizePty update the
    /// reservation itself and will be reflected when the PID is installed.
    pub fn blocked(&self, request: &Request) -> bool {
        if self.launches.is_empty() {
            return false;
        }
        match request.method.as_str() {
            "Start" => self.launches.len() >= MAX_LAUNCHES || self.batch >= MAX_BATCH,
            "Pause" | "Resume" | "Update" | "Shutdown" | "Pids" => true,
            "Delete" | "Kill" | "State" => {
                ProcessId::decode(request.payload.as_slice()).is_ok_and(|id| {
                    if id.exec_id.is_empty() {
                        return request.method != "State";
                    }
                    self.processes
                        .get(&id.exec_id)
                        .is_some_and(|p| p.record.starting())
                })
            }
            _ => false,
        }
    }

    pub async fn dispatch(&mut self, call: Call) -> Option<oneshot::Receiver<()>> {
        let request = call.request;
        let mut shutdown = None;
        let reply = match self.validate(&request) {
            Err(error) => Err(error),
            Ok(()) if request.method == "Start" => {
                match ProcessId::decode(request.payload.as_slice()) {
                    Err(error) => Err(error.into()),
                    Ok(id) if id.exec_id.is_empty() => self.start_init().await,
                    Ok(id) => {
                        self.start_exec(id.exec_id, call.reply);
                        return None;
                    }
                }
            }
            Ok(()) if request.method == "Shutdown" => {
                if !self.empty() {
                    Err(Error::state("delete the task before shutdown"))
                } else if let Err(error) = self.cleanup_before_exit().await {
                    Err(error)
                } else {
                    let (ack, received) = oneshot::channel();
                    shutdown = Some(received);
                    Ok(Reply::Shutdown(ack))
                }
            }
            Ok(()) => self.handle(request).await,
        };
        let _ = call.reply.send(reply);
        shutdown
    }

    fn validate(&self, request: &Request) -> Result<()> {
        if !matches!(
            request.service.as_str(),
            "containerd.task.v3.Task" | "containerd.task.v2.Task",
        ) {
            return Err(Error::unsupported("unknown task service"));
        }
        if request.metadata.iter().any(|entry| {
            entry.key == "containerd-namespace-ttrpc" && entry.value != self.runtime.namespace
        }) {
            return Err(Error::missing("unknown namespace"));
        }
        // Every task request starts with the same container ID field.
        if wire::Id::decode(request.payload.as_slice())?.id != self.runtime.id {
            return Err(Error::missing("unknown task"));
        }
        Ok(())
    }

    async fn handle(&mut self, request: Request) -> Result<Reply> {
        let bytes = request.payload.as_slice();
        match request.method.as_str() {
            "Connect" => Ok(Reply::encode(wire::Connect {
                shim_pid: std::process::id(),
                task_pid: self.processes.get(INIT).map_or(0, |p| p.record.pid),
                version: crate::VERSION.into(),
            })),
            "Create" => self.create(wire::Create::decode(bytes)?).await,
            "Exec" => self.exec(wire::Exec::decode(bytes)?).await,
            "State" => {
                let key = ProcessId::decode(bytes)?.exec_id;
                Ok(Reply::encode(self.process(&key)?.record.state(
                    &self.runtime.id,
                    &key,
                    &self.runtime.bundle.to_string_lossy(),
                )))
            }
            "Wait" => Ok(Reply::Wait(
                self.process(&ProcessId::decode(bytes)?.exec_id)?
                    .record
                    .wait(),
            )),
            "Kill" => self.kill(wire::Kill::decode(bytes)?),
            "Delete" => self.delete(&ProcessId::decode(bytes)?.exec_id).await,
            "Pids" => self.pids(),
            "Stats" => Ok(Reply::encode(stats::read(&self.group()?.path)?)),
            "Pause" => self.freeze(true).await,
            "Resume" => self.freeze(false).await,
            "ResizePty" => self.resize(wire::Resize::decode(bytes)?),
            "CloseIO" => self.close(wire::CloseIo::decode(bytes)?),
            "Update" => {
                let update = wire::Update::decode(bytes)?;
                self.group()?;
                if let Some(resources) = update.resources {
                    self.runtime.update(&resources.value).await?;
                }
                Ok(Reply::empty())
            }
            "Checkpoint" => Err(Error::unsupported("CRIU is unavailable in Wisp")),
            _ => Err(Error::unsupported("unknown task method")),
        }
    }

    async fn abort_create(&mut self, error: Error, owner: Option<Reservation>) -> Error {
        if let Err(cleanup) = self.runtime.force_delete(owner.as_ref()).await
            && self.runtime.crun
        {
            self.failed_create = owner;
            return Error::internal(format!("{error}, crun cleanup failed: {cleanup}"));
        }
        error
    }

    async fn create(&mut self, request: wire::Create) -> Result<Reply> {
        self.runtime.timings.mark(Mark::Create);
        if self.failed_create.is_some() {
            return Err(Error::state("crun cleanup is still pending"));
        }
        if !self.empty() || self.deleted.is_some() {
            return Err(Error::new(6, "task already created"));
        }
        if !request.checkpoint.is_empty() || !request.parent_checkpoint.is_empty() {
            return Err(Error::unsupported("checkpoint restore requires CRIU"));
        }
        if request
            .options
            .is_some_and(|options| !options.value.is_empty())
        {
            return Err(Error::unsupported(
                "Wisp does not accept OCI runtime overrides",
            ));
        }
        if fs::canonicalize(&request.bundle)? != self.runtime.bundle {
            return Err(Error::invalid("unexpected task bundle"));
        }
        let config = fs::read(self.runtime.bundle.join("config.json"))?;
        let cgroup = model::cgroup(&config, &self.runtime.id)?;
        oci::mount_root(&self.runtime.bundle, &request.rootfs)?;
        let reservation = self
            .runtime
            .crun
            .then(|| Reservation::create(&self.runtime.work, &cgroup.path))
            .transpose()?;
        let io = Io {
            stdin: request.stdin,
            stdout: request.stdout,
            stderr: request.stderr,
            terminal: request.terminal,
        };
        let live = match self.runtime.launch(&io, None).await {
            Ok(live) => live,
            Err(error) => return Err(self.abort_create(error, reservation).await),
        };
        let pid = live.pid;
        self.group = Some(Group::new(cgroup, reservation));
        self.processes.insert(
            INIT.into(),
            Process {
                record: Record::new(pid, io.clone()),
                live: Some(live),
                spec: None,
            },
        );
        self.events
            .emit(
                "create",
                "TaskCreate",
                wire::TaskCreate {
                    container_id: request.id,
                    bundle: request.bundle,
                    rootfs: request.rootfs,
                    io: Some(io),
                    pid,
                },
            )
            .await;
        self.runtime.timings.mark(Mark::Created);
        Ok(Reply::encode(wire::Pid { pid }))
    }

    async fn exec(&mut self, request: wire::Exec) -> Result<Reply> {
        self.running()?;
        model::check_id(&request.exec_id)?;
        if request.exec_id == self.runtime.id || self.processes.contains_key(&request.exec_id) {
            return Err(Error::new(6, "exec ID already in use"));
        }
        let spec = model::exec_spec(request.spec, request.terminal)?;
        let io = Io {
            stdin: request.stdin,
            stdout: request.stdout,
            stderr: request.stderr,
            terminal: request.terminal,
        };
        self.processes.insert(
            request.exec_id.clone(),
            Process {
                record: Record::new(0, io),
                live: None,
                spec: Some(spec),
            },
        );
        self.events
            .emit(
                "exec-added",
                "TaskExecAdded",
                wire::TaskExec {
                    container_id: request.id,
                    exec_id: request.exec_id,
                    pid: 0,
                },
            )
            .await;
        Ok(Reply::empty())
    }

    async fn start_init(&mut self) -> Result<Reply> {
        self.process(INIT)?.record.require(Phase::Created)?;
        self.runtime.timings.mark(Mark::Start);
        self.runtime.control("start").await?;
        let record = &mut self.process_mut(INIT)?.record;
        let pid = record.pid;
        record.started(pid)?;
        self.events
            .emit(
                "start",
                "TaskStart",
                wire::TaskStart {
                    container_id: self.runtime.id.clone(),
                    pid,
                },
            )
            .await;
        self.runtime.timings.mark(Mark::Started);
        Ok(Reply::encode(wire::Pid { pid }))
    }

    fn reserve(&mut self, key: &str) -> Result<Launch> {
        self.running()?;
        let token = self
            .generation
            .checked_add(1)
            .ok_or_else(|| Error::state("exec launch counter exhausted"))?;
        let process = self.process_mut(key)?;
        let spec = process
            .spec
            .take()
            .ok_or_else(|| Error::state("exec has already started"))?;
        process.record.reserve(token)?;
        let io = process.record.io.clone();
        self.generation = token;
        self.batch += 1;
        Ok(Launch { token, io, spec })
    }

    fn start_exec(&mut self, key: String, reply: oneshot::Sender<Result<Reply>>) {
        let launch = match self.reserve(&key) {
            Ok(launch) => launch,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let runtime = Arc::clone(&self.runtime);
        self.launches.spawn(async move {
            let result = runtime
                .launch(&launch.io, Some((launch.token, launch.spec)))
                .await;
            Started {
                key,
                token: launch.token,
                reply,
                result,
            }
        });
    }

    pub(super) async fn complete(&mut self, started: Started) -> Result<()> {
        let Started {
            key,
            token,
            reply,
            result,
        } = started;
        let process = self.process_mut(&key)?;
        process.record.release(token)?;
        let mut live = match result {
            Ok(live) => live,
            Err(error) => {
                process.record.stopped(Exit {
                    exit_status: 126,
                    exited_at: Some(now()),
                });
                let _ = reply.send(Err(error));
                return Ok(());
            }
        };
        if process.record.input_closed {
            live.streams.close_input();
        }
        if let Some(size) = process.record.geometry {
            let _ = live.streams.resize(size);
        }
        let pid = live.pid;
        process.record.started(pid)?;
        process.live = Some(live);
        if self.init_exit.is_some() {
            // An exec in a shared PID namespace might have entered its
            // cgroup after the first kill at init exit.
            self.stop_remaining()?;
        }
        self.events
            .emit(
                "exec-started",
                "TaskExecStarted",
                wire::TaskExec {
                    container_id: self.runtime.id.clone(),
                    exec_id: key,
                    pid,
                },
            )
            .await;
        let _ = reply.send(Ok(Reply::encode(wire::Pid { pid })));
        Ok(())
    }

    fn kill(&self, request: wire::Kill) -> Result<Reply> {
        if request.signal > 64 {
            return Err(Error::invalid("invalid Linux signal"));
        }
        let process = self.process(&request.exec_id)?;
        let live = process
            .live
            .as_ref()
            .ok_or_else(|| Error::missing("process is not running"))?;
        if request.exec_id.is_empty() && request.signal != 0 {
            self.runtime.timings.mark(Mark::Kill);
        }
        if request.all && request.exec_id.is_empty() {
            self.group()?.signal_all(request.signal)?;
        } else {
            live.signal(request.signal)?;
        }
        Ok(Reply::empty())
    }

    fn close(&mut self, request: wire::CloseIo) -> Result<Reply> {
        let process = self.process_mut(&request.exec_id)?;
        if request.stdin {
            process.record.input_closed = true;
            if let Some(live) = &mut process.live {
                live.streams.close_input();
            }
        }
        Ok(Reply::empty())
    }

    fn resize(&mut self, request: wire::Resize) -> Result<Reply> {
        let process = self.process_mut(&request.exec_id)?;
        if !process.record.io.terminal {
            return Err(Error::state("process has no terminal"));
        }
        let size = model::geometry(request.width, request.height)?;
        if let Some(live) = &process.live {
            live.streams.resize(size)?;
        }
        process.record.geometry = Some(size);
        Ok(Reply::empty())
    }

    fn pids(&self) -> Result<Reply> {
        let execs: BTreeMap<_, _> = self
            .processes
            .iter()
            .filter_map(|(key, process)| process.live.as_ref().map(|live| (live.pid, key)))
            .collect();
        let processes = stats::pids(&self.group()?.path)?
            .into_iter()
            .map(|pid| {
                let info = execs.get(&pid).filter(|key| !key.is_empty()).map(|key| {
                    wire::any(
                        "containerd.runc.v1.ProcessDetails",
                        wire::ProcessDetails {
                            exec_id: key.to_string(),
                        },
                    )
                });
                wire::ProcessInfo { pid, info }
            })
            .collect();
        Ok(Reply::encode(wire::Processes { processes }))
    }

    async fn freeze(&mut self, pause: bool) -> Result<Reply> {
        let (from, to, action, topic, name) = if pause {
            (
                Phase::Running,
                Phase::Paused,
                "pause",
                "paused",
                "TaskPaused",
            )
        } else {
            (
                Phase::Paused,
                Phase::Running,
                "resume",
                "resumed",
                "TaskResumed",
            )
        };
        self.process(INIT)?.record.require(from)?;
        self.runtime.control(action).await?;
        for process in self.processes.values_mut() {
            if process.record.phase == from {
                process.record.phase = to;
            }
        }
        self.events
            .emit(
                topic,
                name,
                wire::Id {
                    id: self.runtime.id.clone(),
                },
            )
            .await;
        Ok(Reply::empty())
    }

    async fn delete(&mut self, key: &str) -> Result<Reply> {
        if key == INIT
            && let Some(deleted) = &self.deleted
        {
            return Ok(Reply::encode(deleted.clone()));
        }
        let record = &self.process(key)?.record;
        if record.starting() || matches!(record.phase, Phase::Running | Phase::Paused) {
            return Err(Error::state("cannot remove a live process"));
        }
        if key == INIT {
            if !self.launches.is_empty() {
                return Err(Error::state("an exec is still starting"));
            }
            self.runtime.timings.mark(Mark::Delete);
            let group = self.group()?;
            let events = fs::read_to_string(group.path.join("cgroup.events")).ok();
            let stopped = self.init_exit.is_none()
                && self.processes.values().all(|p| {
                    p.live.is_none() && !p.record.starting() && p.record.phase == Phase::Stopped
                });
            let mode = record.deletion(group.private_pid, stopped, events.as_deref());
            self.runtime
                .delete(
                    mode,
                    group.reservation.as_ref(),
                    group.isolated_delete.then_some(record.pid),
                )
                .await?;
            self.reap().await?;
        }
        let process = self
            .processes
            .remove(key)
            .ok_or_else(|| Error::missing("process not found"))?;
        let deleted = process.record.deleted();
        if key == INIT {
            self.group = None;
            self.processes.clear();
            self.deleted = Some(deleted.clone());
        }
        self.events
            .emit(
                "delete",
                "TaskDelete",
                wire::TaskDelete {
                    container_id: self.runtime.id.clone(),
                    id: key.into(),
                    pid: deleted.pid,
                    exit_status: deleted.exit_status,
                    exited_at: deleted.exited_at,
                },
            )
            .await;
        if key == INIT {
            self.runtime.timings.mark(Mark::Deleted);
        }
        Ok(Reply::encode(deleted))
    }

    pub async fn check_oom(&mut self) {
        if self.group.as_mut().is_some_and(Group::take_oom) {
            self.events
                .emit(
                    "oom",
                    "TaskOOM",
                    wire::Id {
                        id: self.runtime.id.clone(),
                    },
                )
                .await;
        }
    }

    /// SIGCHLD can be coalesced or arrive before an exec publishes its
    /// PID. Sweep again immediately after registering every completed start.
    pub async fn reap(&mut self) -> Result<()> {
        if self.launches.is_empty() {
            self.reap_all().await?;
            self.batch = 0;
        } else {
            let mut exited = Vec::new();
            for (key, process) in &self.processes {
                if let Some(live) = &process.live
                    && let Some(status) = live.try_wait()?
                {
                    exited.push((key.clone(), status));
                }
            }
            for (key, status) in exited {
                self.exited(&key, status).await?;
            }
        }
        if self.launches.is_empty()
            && self.processes.values().all(|p| p.live.is_none())
            && let Some(exit) = self.init_exit.take()
        {
            self.publish_exit(INIT, exit).await?;
        }
        Ok(())
    }

    /// No OCI helper or unregistered workload can race wait(-1) here.
    /// Collect any orphaned grandchildren as well as known processes.
    async fn reap_all(&mut self) -> Result<()> {
        loop {
            let (pid, status) = match process::wait(WaitOptions::NOHANG) {
                Ok(Some(pair)) => pair,
                Ok(None) | Err(rustix::io::Errno::CHILD) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => return Err(io::Error::from(error).into()),
            };
            let pid = pid.as_raw_pid() as u32;
            let Some(key) = self.processes.iter().find_map(|(key, p)| {
                p.live
                    .as_ref()
                    .filter(|live| live.pid == pid)
                    .map(|_| key.clone())
            }) else {
                continue;
            };
            let exit_status = status
                .exit_status()
                .or_else(|| status.terminating_signal().map(|signal| 128 + signal))
                .unwrap_or(255) as u32;
            self.exited(&key, exit_status).await?;
        }
        Ok(())
    }

    fn stop_remaining(&self) -> Result<()> {
        let group = self.group()?;
        // A reaped private init normally leaves no descendants. Avoid a
        // write to cgroup.kill only on positive evidence, and check again
        // independently when Delete arrives.
        if group.private_pid
            && self.init_exit.is_some()
            && self.launches.is_empty()
            && self.processes.len() == 1
            && let Some(init) = self.processes.get(INIT)
            && init.live.is_none()
            && init.record.phase == Phase::Running
            && fs::read_to_string(group.path.join("cgroup.events"))
                .is_ok_and(|events| model::empty_group(&events))
        {
            return Ok(());
        }
        if group.signal_all(libc::SIGKILL as u32).is_err() {
            for live in self.processes.values().filter_map(|p| p.live.as_ref()) {
                let _ = live.signal(libc::SIGKILL as u32);
            }
        }
        Ok(())
    }

    async fn exited(&mut self, key: &str, exit_status: u32) -> Result<()> {
        if key == INIT {
            self.runtime.timings.mark(Mark::Reaped);
        }
        let exit = Exit {
            exit_status,
            exited_at: Some(now()),
        };
        self.check_oom().await;
        if let Some(live) = self.process_mut(key)?.live.take() {
            live.streams.drain().await;
        }
        if key == INIT {
            self.init_exit = Some(exit);
            self.stop_remaining()?;
        } else {
            self.publish_exit(key, exit).await?;
        }
        Ok(())
    }

    async fn publish_exit(&mut self, key: &str, exit: Exit) -> Result<()> {
        let process = self.process_mut(key)?;
        process.record.stopped(exit);
        let pid = process.record.pid;
        self.events
            .emit(
                "exit",
                "TaskExit",
                wire::TaskExit {
                    container_id: self.runtime.id.clone(),
                    id: if key == INIT {
                        self.runtime.id.clone()
                    } else {
                        key.into()
                    },
                    pid,
                    exit_status: exit.exit_status,
                    exited_at: exit.exited_at,
                },
            )
            .await;
        if key == INIT {
            self.runtime.timings.mark(Mark::Exited);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::streams::Prepared;
    use super::*;

    fn request(method: &str, key: &str) -> Request {
        Request {
            service: "containerd.task.v3.Task".into(),
            method: method.into(),
            payload: ProcessId {
                id: "abc".into(),
                exec_id: key.into(),
            }
            .encode_to_vec(),
            ..Default::default()
        }
    }

    fn running(dir: &tempfile::TempDir) -> (Task, tokio::sync::mpsc::Receiver<wire::Envelope>) {
        let runtime = Runtime {
            crun: false,
            timings: Default::default(),
            id: "abc".into(),
            namespace: "moby".into(),
            bundle: dir.path().to_owned(),
            work: dir.path().to_owned(),
        };
        let (events, rx) = Events::channel("moby");
        let mut task = Task::new(runtime, events);
        let mut init = Record::new(54, Io::default());
        init.started(54).unwrap();
        task.processes.insert(
            INIT.into(),
            Process {
                record: init,
                live: None,
                spec: None,
            },
        );
        (task, rx)
    }

    fn exec(key: &str) -> wire::Exec {
        wire::Exec {
            id: "abc".into(),
            exec_id: key.into(),
            spec: Some(prost_types::Any {
                value: br#"{"args":["true"]}"#.to_vec(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn empty_crun(dir: &tempfile::TempDir) -> Task {
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        let runtime = Runtime {
            crun: true,
            timings: Default::default(),
            id: "abc".into(),
            // An absolute path confines the synthetic state lookup to this
            // fixture. No OCI state exists and no helper will be spawned.
            namespace: dir.path().join("state").to_str().unwrap().into(),
            bundle: dir.path().to_owned(),
            work,
        };
        assert_eq!(runtime.state_root(), dir.path().join("state"));
        Task::new(runtime, Events::channel("moby").0)
    }

    async fn failed_create(dir: &tempfile::TempDir) -> Task {
        let mut task = empty_crun(dir);
        let leaf = dir.path().join("leaf");
        let owner = Reservation::create(&task.runtime.work, &leaf).unwrap();
        // A failed launch left a populated group. Omit cgroup.kill to make
        // the first forced cleanup fail while the original leaf still exists.
        fs::write(leaf.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        let error = task
            .abort_create(Error::internal("launch failed"), Some(owner))
            .await;
        assert!(
            error
                .to_string()
                .contains("launch failed, crun cleanup failed"),
        );
        assert!(task.empty());
        assert!(Reservation::unfinished(&task.runtime.work));
        task
    }

    async fn shutdown(task: &mut Task) -> bool {
        let (reply, received) = oneshot::channel();
        let request = request("Shutdown", INIT);
        let ack = task.dispatch(Call { request, reply }).await;
        let success = matches!(received.await.unwrap(), Ok(Reply::Shutdown(_)));
        assert_eq!(ack.is_some(), success);
        success
    }

    #[tokio::test]
    async fn failed_create_shutdown_retries_before_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = failed_create(&dir).await;
        assert!(!shutdown(&mut task).await);
        assert!(Reservation::unfinished(&task.runtime.work));
        assert!(matches!(task.create(wire::Create::default()).await, Err(e) if e.code == 9));

        fs::remove_dir_all(dir.path().join("leaf")).unwrap();
        assert!(shutdown(&mut task).await);
        assert!(task.failed_create.is_none());
        assert!(!Reservation::unfinished(&task.runtime.work));
        task.cleanup_before_exit().await.unwrap();
        task.runtime.cleanup();
        fs::create_dir(&task.runtime.work).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn failed_create_teardown_retries_without_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = failed_create(&dir).await;
        let leaf = dir.path().join("leaf");
        let kill = leaf.join("cgroup.kill");
        fs::write(&kill, "0").unwrap();
        let (result, ()) = tokio::join!(
            biased;
            task.cleanup_before_exit(),
            async {
                assert_eq!(fs::read(&kill).unwrap(), b"1");
                fs::remove_dir_all(&leaf).unwrap();
            },
        );
        result.unwrap();
        assert!(!Reservation::unfinished(&task.runtime.work));
    }

    #[tokio::test]
    async fn failed_create_never_acquires_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = failed_create(&dir).await;
        let leaf = dir.path().join("leaf");
        fs::rename(&leaf, dir.path().join("old")).unwrap();
        // Only the original pin distinguishes a rename from removal.
        assert!(!shutdown(&mut task).await);
        fs::create_dir(&leaf).unwrap();
        fs::write(leaf.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        fs::write(leaf.join("cgroup.kill"), "untouched").unwrap();
        assert!(task.cleanup_before_exit().await.is_err());
        assert_eq!(fs::read(leaf.join("cgroup.kill")).unwrap(), b"untouched");
        assert!(Reservation::unfinished(&task.runtime.work));
    }

    #[tokio::test]
    async fn shutdown_cannot_adopt_an_unowned_create_marker() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = empty_crun(&dir);
        let leaf = dir.path().join("leaf");
        let _owner = Reservation::create(&task.runtime.work, &leaf).unwrap();
        assert!(!shutdown(&mut task).await);
        assert!(task.cleanup_before_exit().await.is_err());
        assert!(leaf.exists());
        assert!(Reservation::unfinished(&task.runtime.work));
    }

    #[tokio::test]
    async fn only_a_reaped_private_init_in_an_empty_group_skips_the_kill() {
        let empty = "populated 0\nfrozen 0\n";
        for (private_pid, events, pending, skip) in [
            (true, Some(empty), false, true),
            (false, Some(empty), false, false),
            (true, Some(empty), true, false),
            (true, None, false, false),
            (true, Some("populated 0\n"), false, false),
            (true, Some("populated 0\nfrozen 1\n"), false, false),
            (true, Some("populated 1\nfrozen 0\n"), false, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut task, _rx) = running(&dir);
            let kill = dir.path().join("cgroup.kill");
            fs::write(&kill, "0").unwrap();
            if let Some(events) = events {
                fs::write(dir.path().join("cgroup.events"), events).unwrap();
            }
            task.group = Some(Group::new(
                model::Cgroup {
                    path: dir.path().to_owned(),
                    private_pid,
                    isolated_delete: false,
                },
                None,
            ));
            if pending {
                task.launches.spawn(std::future::pending());
            }
            task.exited(INIT, 143).await.unwrap();
            assert_eq!(task.init_exit.unwrap().exit_status, 143);
            assert_eq!(fs::read(&kill).unwrap(), if skip { b"0" } else { b"1" });
        }
    }

    #[tokio::test]
    async fn init_exit_cannot_signal_a_replacement_of_the_reserved_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let (mut task, _rx) = running(&dir);
        Arc::get_mut(&mut task.runtime).unwrap().crun = true;
        let path = dir.path().join("leaf");
        let owner = Reservation::create(dir.path(), &path).unwrap();
        fs::write(path.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
        task.group = Some(Group::new(
            model::Cgroup {
                path: path.clone(),
                private_pid: true,
                isolated_delete: true,
            },
            Some(owner),
        ));
        fs::rename(&path, dir.path().join("old")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        fs::write(path.join("cgroup.kill"), "untouched").unwrap();

        task.exited(INIT, 143).await.unwrap();
        let group = task.group().unwrap();
        assert!(group.signal_all(libc::SIGKILL as u32).is_err());
        assert!(group.reservation.as_ref().unwrap().empty_leaf().is_err());
        assert_eq!(fs::read(path.join("cgroup.kill")).unwrap(), b"untouched");
        assert!(Reservation::unfinished(dir.path()));
    }

    #[tokio::test]
    async fn dispatch_keeps_multiple_starts_in_flight_and_orders_conflicting_requests() {
        let dir = tempfile::tempdir().unwrap();
        let (mut task, _rx) = running(&dir);
        let mut replies = Vec::new();
        for index in 0..MAX_LAUNCHES {
            let key = format!("exec-{index}");
            task.exec(wire::Exec {
                // This fails in FIFO validation, before invoking runc.
                stdout: "relative".into(),
                ..exec(&key)
            })
            .await
            .unwrap();
            let (reply, mut received) = oneshot::channel();
            let request = request("Start", &key);
            assert!(!task.blocked(&request));
            assert!(task.dispatch(Call { request, reply }).await.is_none());
            assert!(matches!(
                received.try_recv(),
                Err(oneshot::error::TryRecvError::Empty),
            ));
            replies.push((key, received));
        }
        assert!(task.blocked(&request("Start", "next")));
        assert!(task.blocked(&request("Delete", "exec-0")));
        assert!(task.blocked(&request("Kill", "exec-1")));
        assert!(task.blocked(&request("Pause", INIT)));
        assert!(task.blocked(&request("Update", INIT)));
        assert!(!task.blocked(&request("CloseIO", "exec-1")));
        assert!(!task.blocked(&request("Wait", "exec-0")));
        assert!(!task.blocked(&request("Stats", INIT)));
        while let Some(done) = task.launches.join_next().await {
            task.complete(done.unwrap()).await.unwrap();
        }
        for (key, reply) in replies {
            assert!(reply.await.unwrap().is_err());
            assert!(!task.blocked(&request("Delete", &key)));
            assert_eq!(
                task.process(&key).unwrap().record.deleted().exit_status,
                126,
            );
        }
    }

    #[tokio::test]
    async fn quick_exit_does_not_consume_helper_status_or_overtake_started_after_disconnect() {
        use rustix::process::{Pid, WaitId, WaitIdOptions};
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let (mut task, mut events) = running(&dir);
        task.exec(exec("quick")).await.unwrap();
        let launch = task.reserve("quick").unwrap();
        let wait = task.process("quick").unwrap().record.wait();
        let streams = Prepared::attach(
            &launch.io,
            &mut tokio::process::Command::new("/bin/true"),
            &dir.path().join("console.sock"),
        )
        .await
        .unwrap();
        let mut helper = Command::new("/bin/sh")
            .args(["-c", "exit 5"])
            .spawn()
            .unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 37"])
            .spawn()
            .unwrap();
        for pid in [helper.id(), child.id()] {
            process::waitid(
                WaitId::Pid(Pid::from_raw(pid as i32).unwrap()),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            )
            .unwrap();
        }
        let live = Live::adopt(child.id(), streams).await.unwrap();
        let (reply, received) = oneshot::channel();
        drop(received);
        // A second pending launcher still owns the other child.
        task.launches.spawn(std::future::pending());
        task.complete(Started {
            key: "quick".into(),
            token: launch.token,
            reply,
            result: Ok(live),
        })
        .await
        .unwrap();
        task.reap().await.unwrap();
        assert_eq!(helper.wait().unwrap().code(), Some(5));
        assert_eq!(child.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
        assert_eq!(wait.borrow().unwrap().exit_status, 37);
        for topic in ["/tasks/exec-added", "/tasks/exec-started", "/tasks/exit"] {
            assert_eq!(events.try_recv().unwrap().topic, topic);
        }
    }

    #[tokio::test]
    async fn sustained_exec_traffic_periodically_drains_to_reap_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let (mut task, mut events) = running(&dir);
        task.launches.spawn(std::future::pending());
        for index in 0..MAX_BATCH {
            let key = format!("exec-{index}");
            task.exec(wire::Exec {
                stdout: "relative".into(),
                ..exec(&key)
            })
            .await
            .unwrap();
            assert_eq!(events.try_recv().unwrap().topic, "/tasks/exec-added");
            let request = request("Start", &key);
            assert!(!task.blocked(&request));
            let (reply, _received) = oneshot::channel();
            assert!(task.dispatch(Call { request, reply }).await.is_none());
            let done = task.launches.join_next().await.unwrap().unwrap();
            task.complete(done).await.unwrap();
        }
        assert!(task.blocked(&request("Start", "next")));
        assert!(!task.blocked(&request("Stats", INIT)));
        task.launches.shutdown().await;
        assert!(!task.blocked(&request("Start", "next")));
    }
}
