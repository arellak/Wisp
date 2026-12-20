use std::{future::pending, pin::Pin, time::Duration};

use futures_util::StreamExt;
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};
use tracing::{info, warn};

use super::{
    cli::{ComposeCli, ComposeOp, ProjectRef},
    draft::{Checked, Draft},
    process::{ProcessEvent, ProcessRunner, ProcessStream},
};
use crate::{
    services::{
        docker::ActionUpdate,
        engine_queue,
        ipc::{Sink, Update},
    },
    state::logs::{CONTAINER_CAPACITY, LineSplitter, LogEntry},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeCommand {
    Create {
        run: u64,
        draft: Draft,
    },
    /// Runs a project action; its output and result come back under `run`.
    Run {
        run: u64,
        project: ProjectRef,
        op: ComposeOp,
    },
    Cancel(u64),
    /// Follows the project's combined log until [`ComposeCommand::CloseLogs`].
    Logs {
        session: u64,
        project: ProjectRef,
    },
    CloseLogs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeUpdate {
    /// The command line, as the user would type it.
    RunStarted {
        run: u64,
        command: String,
    },
    RunOutput {
        run: u64,
        lines: Vec<LogEntry>,
    },
    /// `Err` holds what went wrong: a failed start, an exit code or a cancel.
    RunEnded {
        run: u64,
        result: Result<(), String>,
    },
    Logs {
        session: u64,
        lines: Vec<LogEntry>,
    },
    /// The log process ended: the engine stopped, the project is gone, or it failed.
    LogsEnded {
        session: u64,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct ComposeOptions {
    /// Output reaches the UI at most this often.
    pub frame: Duration,
    /// Log lines held back at most while the UI is busy.
    pub max_pending: usize,
}

impl Default for ComposeOptions {
    fn default() -> Self {
        Self {
            frame: Duration::from_millis(50),
            max_pending: CONTAINER_CAPACITY,
        }
    }
}

const ENGINE_STOPPED: &str = "The engine is not running.";

/// A running child process and the lines it printed that the UI has not seen yet.
struct Tracked {
    id: u64,
    stream: ProcessStream,
    splitter: LineSplitter,
    pending: Vec<LogEntry>,
    flush_at: Option<Instant>,
    exited: Option<Result<i32, String>>,
}

impl Tracked {
    fn new(id: u64, stream: ProcessStream) -> Self {
        Self {
            id,
            stream,
            splitter: LineSplitter::default(),
            pending: Vec::new(),
            flush_at: None,
            exited: None,
        }
    }

    fn push(&mut self, event: ProcessEvent, options: &ComposeOptions) {
        match event {
            ProcessEvent::Output(source, bytes) => {
                self.splitter.push(source, &bytes, &mut self.pending);
                let excess = self.pending.len().saturating_sub(options.max_pending);
                self.pending.drain(..excess);
                if !self.pending.is_empty() {
                    self.flush_at
                        .get_or_insert_with(|| Instant::now() + options.frame);
                }
            }
            ProcessEvent::Exited(result) => self.exited = Some(result),
        }
    }

    fn finish(&mut self) -> Vec<LogEntry> {
        self.splitter.finish(&mut self.pending);
        self.flush_at = None;
        std::mem::take(&mut self.pending)
    }
}

async fn next(tracked: Option<&mut Tracked>) -> Option<ProcessEvent> {
    match tracked {
        Some(tracked) => tracked.stream.next().await,
        None => pending().await,
    }
}

async fn flush_due(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}

type Checking<'a> = (
    u64,
    Pin<Box<dyn Future<Output = Result<Checked, String>> + 'a>>,
);

enum Wake {
    Checked(Result<Checked, String>),
    Command(Option<engine_queue::Queued<ComposeCommand>>),
    Running,
    EngineGone,
    Run(Option<ProcessEvent>),
    Log(Option<ProcessEvent>),
    FlushRun,
    FlushLog,
}

struct Service<R> {
    runner: R,
    cli: ComposeCli,
    options: ComposeOptions,
    sink: Sink,
}

/// Runs `docker compose` for the Compose page: project actions, one at a time, and the
/// combined log of the project that is open. Like the Docker API services it does nothing while
/// wispd does not report the engine running (#36): compose would start a stopped engine. A log
/// that ended because no container ran starts again after the next successful action.
pub async fn run(
    runner: impl ProcessRunner,
    cli: ComposeCli,
    options: ComposeOptions,
    mut commands: engine_queue::Receiver<ComposeCommand>,
    mut running: watch::Receiver<bool>,
    sink: Sink,
) {
    let service = Service {
        runner,
        cli,
        options,
        sink,
    };
    let mut action: Option<Tracked> = None;
    let mut checking: Option<Checking<'_>> = None;
    let mut logs: Option<Tracked> = None;
    let mut log_project: Option<(u64, ProjectRef)> = None;
    loop {
        let run_due = action.as_ref().and_then(|t| t.flush_at);
        let log_due = logs.as_ref().and_then(|t| t.flush_at);
        let wake = tokio::select! {
            // Handle a queued cancellation before committing a validated draft.
            biased;
            changed = running.changed() => match changed {
                Ok(()) => Wake::Running,
                Err(_) => Wake::EngineGone,
            },
            command = commands.recv() => Wake::Command(command),
            checked = async {
                match checking.as_mut() {
                    Some((_, check)) => check.await,
                    None => pending().await,
                }
            } => Wake::Checked(checked),
            output = async {
                tokio::select! {
                    event = next(action.as_mut()) => Wake::Run(event),
                    event = next(logs.as_mut()) => Wake::Log(event),
                    () = flush_due(run_due) => Wake::FlushRun,
                    () = flush_due(log_due) => Wake::FlushLog,
                }
            } => output,
        };
        // Only changed() consumes engine transitions. A command or a log frame arriving
        // alongside a stop must not hide it from the next iteration.
        let engine_running = *running.borrow();
        match wake {
            Wake::Command(None) => return,
            Wake::Checked(result) => {
                if let Some((run, _)) = checking.take() {
                    let result = if engine_running {
                        result.and_then(Checked::save)
                    } else {
                        Err(ENGINE_STOPPED.to_owned())
                    };
                    match result {
                        Ok(project) => {
                            action = service.start_run(run, &project, ComposeOp::Up, true)
                        }
                        Err(error) => service.failed(run, error),
                    }
                }
            }
            Wake::Command(Some(queued)) => match queued.command {
                ComposeCommand::Run { run, .. } | ComposeCommand::Create { run, .. }
                    if queued.stale() =>
                {
                    service.failed(
                        run,
                        "The engine changed before Compose could start.".to_owned(),
                    );
                }
                ComposeCommand::Create { run, draft } => {
                    if !engine_running {
                        service.failed(run, ENGINE_STOPPED.to_owned());
                    } else if checking.is_some() || action.is_some() {
                        service.failed(run, "Another Compose action is running.".to_owned());
                    } else {
                        checking =
                            Some((run, Box::pin(draft.check(&service.cli, &service.runner))));
                    }
                }
                ComposeCommand::Run { run, project, op } => {
                    let active = checking
                        .as_ref()
                        .map(|(id, _)| *id)
                        .or_else(|| action.as_ref().map(|tracked| tracked.id));
                    if let Some(id) = active {
                        if id != run {
                            service.failed(run, "Another Compose action is running.".to_owned());
                        }
                    } else {
                        action = service.start_run(run, &project, op, engine_running);
                    }
                }
                ComposeCommand::Cancel(run) => {
                    if checking.take_if(|(id, _)| *id == run).is_some() {
                        service.failed(run, "Cancelled.".to_owned());
                    }
                    if let Some(old) = action.take_if(|tracked| tracked.id == run) {
                        service.end_run(old, Err("Cancelled.".to_owned()));
                    }
                }
                ComposeCommand::Logs { session, .. } if queued.stale() => {
                    logs = None;
                    log_project = None;
                    service.send(ComposeUpdate::LogsEnded {
                        session,
                        error: Some("The engine changed before logs could start.".to_owned()),
                    });
                }
                ComposeCommand::Logs { session, project } => {
                    logs = None;
                    log_project = Some((session, project));
                    if let Some((session, project)) = &log_project {
                        logs = service.start_logs(*session, project, engine_running);
                    }
                }
                ComposeCommand::CloseLogs => {
                    logs = None;
                    log_project = None;
                }
            },
            Wake::Running | Wake::EngineGone => {
                // The sender publishes only edges. Even if a stop and a start coalesced,
                // an existing command belongs to the previous engine (GH-314).
                if let Some((id, _)) = checking.take() {
                    service.failed(id, ENGINE_STOPPED.to_owned());
                }
                if let Some(stopped) = action.take() {
                    service.end_run(stopped, Err(ENGINE_STOPPED.to_owned()));
                }
                if let Some(stopped) = logs.take() {
                    service.end_logs(stopped, Some(ENGINE_STOPPED.to_owned()));
                }
                if matches!(wake, Wake::EngineGone) {
                    return;
                }
                if engine_running && let Some((session, project)) = &log_project {
                    logs = service.start_logs(*session, project, true);
                }
            }
            Wake::Run(event) => {
                if let Some(mut tracked) = action.take() {
                    match event {
                        Some(event) => {
                            tracked.push(event, &service.options);
                            action = Some(tracked);
                        }
                        None => {
                            let result = match tracked.exited.clone() {
                                Some(Ok(0)) => Ok(()),
                                Some(Ok(code)) => Err(format!("compose exited with code {code}.")),
                                Some(Err(error)) => Err(error),
                                None => Err("compose ended without an exit code.".to_owned()),
                            };
                            let succeeded = result.is_ok();
                            service.end_run(tracked, result);
                            if succeeded
                                && engine_running
                                && logs.is_none()
                                && let Some((session, project)) = &log_project
                            {
                                logs = service.start_logs(*session, project, true);
                            }
                        }
                    }
                }
            }
            Wake::Log(event) => {
                if let Some(mut tracked) = logs.take() {
                    match event {
                        Some(event) => {
                            tracked.push(event, &service.options);
                            logs = Some(tracked);
                        }
                        None => {
                            let error = match tracked.exited.clone() {
                                Some(Ok(0)) | None => None,
                                Some(Ok(code)) => Some(format!("compose exited with code {code}.")),
                                Some(Err(error)) => Some(error),
                            };
                            service.end_logs(tracked, error);
                        }
                    }
                }
            }
            Wake::FlushRun => {
                if let Some(tracked) = action.as_mut() {
                    service.flush_run(tracked);
                }
            }
            Wake::FlushLog => {
                if let Some(tracked) = logs.as_mut() {
                    service.flush_logs(tracked);
                }
            }
        }
    }
}

impl<R: ProcessRunner> Service<R> {
    fn failed(&self, run: u64, message: String) {
        self.send(ComposeUpdate::RunEnded {
            run,
            result: Err(message),
        });
    }

    fn send(&self, update: ComposeUpdate) {
        (self.sink)(Update::Compose(update));
    }

    fn start_run(
        &self,
        run: u64,
        project: &ProjectRef,
        op: ComposeOp,
        engine_running: bool,
    ) -> Option<Tracked> {
        if !engine_running {
            info!("the engine is not running, not starting compose");
            (self.sink)(Update::Action(ActionUpdate::EngineRequired));
            self.send(ComposeUpdate::RunEnded {
                run,
                result: Err(ENGINE_STOPPED.to_owned()),
            });
            return None;
        }
        let line = self.cli.action(project, op);
        self.send(ComposeUpdate::RunStarted {
            run,
            command: line.display(),
        });
        match self.runner.spawn(&line) {
            Ok(stream) => {
                info!(project = project.name, ?op, "compose started");
                Some(Tracked::new(run, stream))
            }
            Err(error) => {
                warn!(%error, program = %line.program.display(), "cannot start compose");
                self.send(ComposeUpdate::RunEnded {
                    run,
                    result: Err(format!("Cannot start {}: {error}", line.program.display())),
                });
                None
            }
        }
    }

    fn flush_run(&self, tracked: &mut Tracked) {
        tracked.flush_at = None;
        if !tracked.pending.is_empty() {
            self.send(ComposeUpdate::RunOutput {
                run: tracked.id,
                lines: std::mem::take(&mut tracked.pending),
            });
        }
    }

    fn end_run(&self, mut tracked: Tracked, result: Result<(), String>) {
        let lines = tracked.finish();
        if !lines.is_empty() {
            self.send(ComposeUpdate::RunOutput {
                run: tracked.id,
                lines,
            });
        }
        info!(run = tracked.id, ok = result.is_ok(), "compose ended");
        self.send(ComposeUpdate::RunEnded {
            run: tracked.id,
            result,
        });
    }

    fn start_logs(&self, session: u64, project: &ProjectRef, running: bool) -> Option<Tracked> {
        if !running {
            self.send(ComposeUpdate::LogsEnded {
                session,
                error: Some(ENGINE_STOPPED.to_owned()),
            });
            return None;
        }
        let line = self.cli.logs(project);
        match self.runner.spawn(&line) {
            Ok(stream) => Some(Tracked::new(session, stream)),
            Err(error) => {
                warn!(%error, "cannot start compose logs");
                self.send(ComposeUpdate::LogsEnded {
                    session,
                    error: Some(format!("Cannot start {}: {error}", line.program.display())),
                });
                None
            }
        }
    }

    fn flush_logs(&self, tracked: &mut Tracked) {
        tracked.flush_at = None;
        if !tracked.pending.is_empty() {
            self.send(ComposeUpdate::Logs {
                session: tracked.id,
                lines: std::mem::take(&mut tracked.pending),
            });
        }
    }

    fn end_logs(&self, mut tracked: Tracked, error: Option<String>) {
        let lines = tracked.finish();
        if !lines.is_empty() {
            self.send(ComposeUpdate::Logs {
                session: tracked.id,
                lines,
            });
        }
        self.send(ComposeUpdate::LogsEnded {
            session: tracked.id,
            error,
        });
    }
}
