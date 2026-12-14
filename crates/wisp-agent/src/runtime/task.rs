//! One task per shim. The owner serializes process mutations and child
//! reaping. Requests that wait for an exit get a watch receiver, so they
//! never block a start, signal, or another client.

use std::{collections::BTreeMap, fs, io};

use prost::Message;
use rustix::process::{self, WaitOptions};
use tokio::sync::oneshot;

use super::{
    events::{Events, now},
    group::Group,
    model::{self, Phase, Record},
    oci::{self, Live, Runtime},
    rpc::{Call, Error, Reply, Result},
    stats, wire,
    wire::{Exit, Io, ProcessId, Request},
};

const INIT: &str = "";

struct Process {
    record: Record,
    live: Option<Live>,
    spec: Option<Vec<u8>>,
}

pub struct Task {
    pub runtime: Runtime,
    pub group: Option<Group>,
    processes: BTreeMap<String, Process>,
    events: Events,
    init_exit: Option<Exit>,
    deleted: Option<wire::Deleted>,
}

impl Task {
    pub fn new(runtime: Runtime, events: Events) -> Self {
        Self {
            runtime,
            group: None,
            processes: BTreeMap::new(),
            events,
            init_exit: None,
            deleted: None,
        }
    }

    pub fn empty(&self) -> bool {
        self.processes.is_empty()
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

    pub async fn dispatch(&mut self, call: Call) -> Option<oneshot::Receiver<()>> {
        let request = call.request;
        let mut shutdown = None;
        let reply = match self.validate(&request) {
            Err(error) => Err(error),
            Ok(()) if request.method == "Shutdown" => {
                if self.empty() {
                    let (ack, received) = oneshot::channel();
                    shutdown = Some(received);
                    Ok(Reply::Shutdown(ack))
                } else {
                    Err(Error::state("delete the task before shutdown"))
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
            "Start" => self.start(&ProcessId::decode(bytes)?.exec_id).await,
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

    async fn create(&mut self, request: wire::Create) -> Result<Reply> {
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
        let path = model::cgroup(&config, &self.runtime.id)?;
        oci::mount_root(&self.runtime.bundle, &request.rootfs)?;
        let io = Io {
            stdin: request.stdin,
            stdout: request.stdout,
            stderr: request.stderr,
            terminal: request.terminal,
        };
        let live = match self.runtime.launch(&io, None).await {
            Ok(live) => live,
            Err(error) => {
                let _ = self.runtime.delete().await;
                return Err(error);
            }
        };
        let pid = live.pid;
        self.group = Some(Group::new(path));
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

    async fn start(&mut self, key: &str) -> Result<Reply> {
        self.process(key)?.record.require(Phase::Created)?;
        let id = self.runtime.id.clone();
        let pid = if key == INIT {
            self.runtime.control("start").await?;
            let record = &mut self.process_mut(INIT)?.record;
            let pid = record.pid;
            record.started(pid)?;
            self.events
                .emit(
                    "start",
                    "TaskStart",
                    wire::TaskStart {
                        container_id: id,
                        pid,
                    },
                )
                .await;
            pid
        } else {
            self.running()?;
            let process = self.process(key)?;
            let spec = process
                .spec
                .as_deref()
                .ok_or_else(|| Error::state("missing process specification"))?;
            let mut live = match self.runtime.launch(&process.record.io, Some(spec)).await {
                Ok(live) => live,
                Err(error) => {
                    let exec = self.process_mut(key)?;
                    exec.spec = None;
                    exec.record.stopped(Exit {
                        exit_status: 126,
                        exited_at: Some(now()),
                    });
                    return Err(error);
                }
            };
            let process = self.process_mut(key)?;
            if process.record.input_closed {
                live.streams.close_input();
            }
            if let Some(size) = process.record.geometry {
                let _ = live.streams.resize(size);
            }
            let pid = live.pid;
            process.record.started(pid)?;
            process.spec = None;
            process.live = Some(live);
            self.events
                .emit(
                    "exec-started",
                    "TaskExecStarted",
                    wire::TaskExec {
                        container_id: id,
                        exec_id: key.into(),
                        pid,
                    },
                )
                .await;
            pid
        };
        Ok(Reply::encode(wire::Pid { pid }))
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
        if matches!(
            self.process(key)?.record.phase,
            Phase::Running | Phase::Paused,
        ) {
            return Err(Error::state("cannot remove a live process"));
        }
        if key == INIT {
            self.runtime.delete().await?;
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

    /// SIGCHLD is a hint, not a count. Drain all children after a wakeup.
    /// No runc command is outstanding here, so we can also reap orphans.
    pub async fn reap(&mut self) -> Result<()> {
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
            let exit = Exit {
                exit_status,
                exited_at: Some(now()),
            };
            self.check_oom().await;
            if let Some(live) = self.process_mut(&key)?.live.take() {
                live.streams.drain().await;
            }
            if key == INIT {
                // In a shared PID namespace, exec processes can outlive init.
                // Finish them before notifying Docker it can delete the task.
                self.init_exit = Some(exit);
                if self.group()?.signal_all(libc::SIGKILL as u32).is_err() {
                    for live in self.processes.values().filter_map(|p| p.live.as_ref()) {
                        let _ = live.signal(libc::SIGKILL as u32);
                    }
                }
            } else {
                self.publish_exit(&key, exit).await?;
            }
        }
        if self.processes.values().all(|p| p.live.is_none())
            && let Some(exit) = self.init_exit.take()
        {
            self.publish_exit(INIT, exit).await?;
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
        Ok(())
    }
}
