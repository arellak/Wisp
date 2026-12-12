use std::{collections::VecDeque, fmt, future::pending, mem, sync::Arc, time::Duration};

use futures_util::{Stream, StreamExt};
use serde_json::Value;
use tokio::{
    sync::{mpsc::UnboundedReceiver, watch},
    time::Instant,
};
use tracing::{debug, info};

use super::{
    actions::error_message,
    api::ApiError,
    detail::{
        ContainerInspect, DockerDetail, LogChunk, LogQuery, LogStream, StatsSample, StatsStream,
    },
    feed::deadline,
};
use crate::{
    services::{Sink, Update},
    state::{
        logs::{CONTAINER_CAPACITY, LineSplitter, LogEntry},
        resources::{Change, ContainerState},
        timestamp::Timestamp,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogSince {
    #[default]
    All,
    Last(Duration),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailCommand {
    /// Shows a container: inspect it and follow its log, and its stats when `stats` is set.
    Open {
        session: u64,
        id: String,
        since: LogSince,
        stats: bool,
    },
    /// Reads the log again from `since`; its lines carry the new log session number, the
    /// inspect result and the stats keep the view's.
    Logs {
        session: u64,
        since: LogSince,
    },
    /// The stats are streamed only while they are visible.
    Stats(bool),
    Close,
}

/// Counts the log batches the UI thread has not applied yet: each batch holds a clone, which
/// the UI drops once the batch is applied.
#[derive(Clone, Default)]
pub struct InFlight(Arc<()>);

impl InFlight {
    fn pending(&self) -> usize {
        Arc::strong_count(&self.0) - 1
    }
}

impl PartialEq for InFlight {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for InFlight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InFlight")
    }
}

/// What the detail service reports; each update carries the session it belongs to, so the UI
/// can drop updates for a view it has already left.
#[derive(Debug, Clone, PartialEq)]
pub enum DetailUpdate {
    Inspected {
        session: u64,
        result: Result<Box<ContainerInspect>, String>,
    },
    Logs {
        session: u64,
        lines: Vec<LogEntry>,
        /// Lines dropped because the UI fell behind by more than the ring buffer holds.
        dropped: usize,
        in_flight: InFlight,
    },
    /// The log stream ended: the container stopped (`None`) or the request failed.
    LogsEnded {
        session: u64,
        error: Option<String>,
    },
    Stats {
        session: u64,
        sample: StatsSample,
    },
    /// wispd reports the engine not running; the streams are closed until it runs again.
    EngineStopped {
        session: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    Started,
    Stopped,
    Removed,
}

/// A container state change seen by the events feed; restarts streams that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSignal {
    pub id: String,
    pub kind: SignalKind,
}

impl ContainerSignal {
    pub fn from_change(change: &Change) -> Option<Self> {
        let (id, kind) = match change {
            Change::ContainerState { id, state } => (
                id,
                match state {
                    ContainerState::Running => SignalKind::Started,
                    ContainerState::Exited | ContainerState::Dead => SignalKind::Stopped,
                    _ => return None,
                },
            ),
            Change::ContainerRemoved(id) => (id, SignalKind::Removed),
            _ => return None,
        };
        Some(Self {
            id: id.clone(),
            kind,
        })
    }
}

/// Log memory held back while the UI is busy. With the ring buffer's
/// [`MAX_BYTES`](crate::state::logs::ring::MAX_BYTES) and two batches in flight, a container's
/// log stays under 8 + 2 + 2 × 2 = 14 MiB.
pub const PENDING_BYTES: usize = 2 << 20;

#[derive(Debug, Clone, Copy)]
pub struct DetailOptions {
    /// Log lines reach the UI at most this often (#43: 20 Hz looks the same as 60 Hz).
    pub frame: Duration,
    /// Lines read from the end of the log when the view opens; also the most lines held back
    /// while the UI is busy.
    pub tail: usize,
    /// The most memory the held-back lines take, as [`LogEntry::bytes`] counts it.
    pub pending_bytes: usize,
    /// Batches sent but not yet applied before the service holds lines back.
    pub max_in_flight: usize,
}

impl Default for DetailOptions {
    fn default() -> Self {
        Self {
            frame: Duration::from_millis(50),
            tail: CONTAINER_CAPACITY,
            pending_bytes: PENDING_BYTES,
            max_in_flight: 2,
        }
    }
}

struct Session {
    number: u64,
    log_number: u64,
    id: String,
    since: LogSince,
    stats_wanted: bool,
    /// As the last inspect or event said; a stopped container gets no stats stream.
    container_running: bool,
    logs: Option<LogStream>,
    stats: Option<StatsStream>,
    splitter: LineSplitter,
    pending: VecDeque<LogEntry>,
    pending_bytes: usize,
    dropped: usize,
    newest: Option<Timestamp>,
    /// After a resume, lines up to here were shown already.
    shown_until: Option<Timestamp>,
    flush_at: Option<Instant>,
}

impl Session {
    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
    }

    fn take_pending(&mut self) -> Vec<LogEntry> {
        self.pending_bytes = 0;
        self.pending.drain(..).collect()
    }
}

enum Wake {
    Command(Option<DetailCommand>),
    Running,
    EngineGone,
    Signal(Option<ContainerSignal>),
    Log(Option<Result<LogChunk, ApiError>>),
    Stats(Option<Result<StatsSample, ApiError>>),
    Flush,
}

struct Service<A> {
    api: A,
    options: DetailOptions,
    sink: Sink,
    in_flight: InFlight,
}

async fn next<T>(stream: Option<&mut std::pin::Pin<Box<dyn Stream<Item = T>>>>) -> Option<T> {
    match stream {
        Some(stream) => stream.next().await,
        None => pending().await,
    }
}

/// Streams what the container detail view shows: the inspect result, the followed log and the
/// stats. Like the feed, it talks to the Docker API only while wispd reports the engine running
/// (#36), and every stream closes when the view closes or the engine stops.
pub async fn run(
    api: impl DockerDetail,
    options: DetailOptions,
    mut commands: UnboundedReceiver<DetailCommand>,
    mut signals: UnboundedReceiver<ContainerSignal>,
    mut running: watch::Receiver<bool>,
    sink: Sink,
) {
    let service = Service {
        api,
        options,
        sink,
        in_flight: InFlight::default(),
    };
    let mut session: Option<Session> = None;
    let mut signals_open = true;
    loop {
        let wake = {
            let (logs, stats, flush_at) = match session.as_mut() {
                Some(s) => (s.logs.as_mut(), s.stats.as_mut(), s.flush_at),
                None => (None, None, None),
            };
            tokio::select! {
                command = commands.recv() => Wake::Command(command),
                changed = running.changed() => match changed {
                    Ok(()) => Wake::Running,
                    Err(_) => Wake::EngineGone,
                },
                signal = signals.recv(), if signals_open => Wake::Signal(signal),
                item = next(logs) => Wake::Log(item),
                item = next(stats) => Wake::Stats(item),
                () = deadline(flush_at) => Wake::Flush,
            }
        };
        let engine_running = *running.borrow();
        match wake {
            Wake::Command(None) | Wake::EngineGone => return,
            Wake::Command(Some(command)) => {
                service.command(&mut session, command, engine_running).await;
            }
            Wake::Running => {
                let engine_running = *running.borrow_and_update();
                if let Some(s) = session.as_mut() {
                    if engine_running {
                        service.start(s, true).await;
                    } else {
                        service.stop(s);
                    }
                }
            }
            Wake::Signal(None) => signals_open = false,
            Wake::Signal(Some(signal)) => {
                if let Some(s) = session.as_mut().filter(|s| s.id == signal.id)
                    && engine_running
                {
                    service.signal(s, signal.kind).await;
                }
            }
            Wake::Log(item) => {
                if let Some(s) = session.as_mut() {
                    service.log(s, item);
                }
            }
            Wake::Stats(item) => {
                if let Some(s) = session.as_mut() {
                    match item {
                        Some(Ok(sample)) => service.send(DetailUpdate::Stats {
                            session: s.number,
                            sample,
                        }),
                        Some(Err(error)) => {
                            debug!(%error, "the stats stream failed");
                            s.stats = None;
                        }
                        None => s.stats = None,
                    }
                }
            }
            Wake::Flush => {
                if let Some(s) = session.as_mut() {
                    service.flush(s);
                }
            }
        }
    }
}

impl<A: DockerDetail> Service<A> {
    fn send(&self, update: DetailUpdate) {
        (self.sink)(Update::Detail(update));
    }

    async fn command(&self, session: &mut Option<Session>, command: DetailCommand, running: bool) {
        match command {
            DetailCommand::Open {
                session: number,
                id,
                since,
                stats,
            } => {
                info!(id, "opened the container detail");
                let s = session.insert(Session {
                    number,
                    log_number: number,
                    id,
                    since,
                    stats_wanted: stats,
                    container_running: true,
                    logs: None,
                    stats: None,
                    splitter: LineSplitter::default(),
                    pending: VecDeque::new(),
                    pending_bytes: 0,
                    dropped: 0,
                    newest: None,
                    shown_until: None,
                    flush_at: None,
                });
                if running {
                    self.start(s, false).await;
                } else {
                    self.send(DetailUpdate::EngineStopped { session: number });
                }
            }
            DetailCommand::Logs {
                session: number,
                since,
            } => {
                if let Some(s) = session.as_mut() {
                    s.log_number = number;
                    s.since = since;
                    s.logs = None;
                    s.clear_pending();
                    s.newest = None;
                    s.flush_at = None;
                    if running {
                        self.start_logs(s, false).await;
                    } else {
                        self.send(DetailUpdate::EngineStopped { session: s.number });
                    }
                }
            }
            DetailCommand::Stats(wanted) => {
                if let Some(s) = session.as_mut() {
                    s.stats_wanted = wanted;
                    if !wanted {
                        s.stats = None;
                    } else if running {
                        self.start_stats(s);
                    }
                }
            }
            DetailCommand::Close => {
                if let Some(s) = session.take() {
                    info!(id = s.id, "closed the container detail");
                }
            }
        }
    }

    /// Opens the streams; `resume` continues the log after the newest line shown.
    async fn start(&self, s: &mut Session, resume: bool) {
        self.inspect(s).await;
        if !resume || s.logs.is_none() {
            self.start_logs(s, resume).await;
        }
        self.start_stats(s);
    }

    fn start_stats(&self, s: &mut Session) {
        if s.stats_wanted && s.container_running && s.stats.is_none() {
            s.stats = Some(self.api.stats(&s.id));
        }
    }

    fn stop(&self, s: &mut Session) {
        s.logs = None;
        s.stats = None;
        self.end_log(s);
        self.send(DetailUpdate::EngineStopped { session: s.number });
    }

    async fn inspect(&self, s: &mut Session) {
        let result = self
            .api
            .inspect_container(&s.id)
            .await
            .map(Box::new)
            .map_err(|error| error_message(&error));
        if let Ok(inspect) = &result
            && let Some(running) = inspect
                .json
                .pointer("/State/Running")
                .and_then(Value::as_bool)
        {
            s.container_running = running;
        }
        self.send(DetailUpdate::Inspected {
            session: s.number,
            result,
        });
    }

    async fn start_logs(&self, s: &mut Session, resume: bool) {
        s.splitter = LineSplitter::default();
        let query = match s.newest.filter(|_| resume) {
            Some(newest) => LogQuery {
                since: Some(newest),
                tail: None,
            },
            None => {
                let since = match s.since {
                    LogSince::All => None,
                    LogSince::Last(window) => match self.api.engine_time().await {
                        Ok(now) => Some(Timestamp::from_system(now - window)),
                        Err(error) => {
                            self.send(DetailUpdate::LogsEnded {
                                session: s.log_number,
                                error: Some(error_message(&error)),
                            });
                            return;
                        }
                    },
                };
                LogQuery {
                    since,
                    tail: Some(self.options.tail),
                }
            }
        };
        s.shown_until = if resume { s.newest } else { None };
        s.logs = Some(self.api.logs(&s.id, query));
    }

    async fn signal(&self, s: &mut Session, kind: SignalKind) {
        match kind {
            SignalKind::Started => {
                s.logs = None;
                s.stats = None;
                s.container_running = true;
                self.start(s, true).await;
            }
            SignalKind::Stopped => {
                s.stats = None;
                s.container_running = false;
                self.inspect(s).await;
            }
            SignalKind::Removed => {
                s.logs = None;
                s.stats = None;
            }
        }
    }

    fn log(&self, s: &mut Session, item: Option<Result<LogChunk, ApiError>>) {
        match item {
            Some(Ok(chunk)) => {
                let mut lines = Vec::new();
                s.splitter.push(chunk.source, &chunk.bytes, &mut lines);
                self.enqueue(s, lines);
            }
            Some(Err(error)) => {
                s.logs = None;
                self.end_log(s);
                self.send(DetailUpdate::LogsEnded {
                    session: s.log_number,
                    error: Some(error_message(&error)),
                });
            }
            None => {
                s.logs = None;
                self.end_log(s);
                self.send(DetailUpdate::LogsEnded {
                    session: s.log_number,
                    error: None,
                });
            }
        }
    }

    fn end_log(&self, s: &mut Session) {
        let mut rest = Vec::new();
        s.splitter.finish(&mut rest);
        self.enqueue(s, rest);
        self.flush(s);
    }

    fn enqueue(&self, s: &mut Session, lines: Vec<LogEntry>) {
        for line in lines {
            if let (Some(shown), Some(at)) = (s.shown_until, line.at)
                && at <= shown
            {
                continue;
            }
            if line.at.is_some() {
                s.newest = line.at;
            }
            s.pending_bytes += line.bytes();
            s.pending.push_back(line);
            while s.pending.len() > self.options.tail
                || (s.pending_bytes > self.options.pending_bytes && s.pending.len() > 1)
            {
                let Some(old) = s.pending.pop_front() else {
                    break;
                };
                s.pending_bytes -= old.bytes();
                s.dropped += 1;
            }
        }
        if !s.pending.is_empty() {
            s.flush_at
                .get_or_insert_with(|| Instant::now() + self.options.frame);
        }
    }

    fn flush(&self, s: &mut Session) {
        if s.pending.is_empty() {
            s.flush_at = None;
            return;
        }
        if self.in_flight.pending() >= self.options.max_in_flight {
            s.flush_at = Some(Instant::now() + self.options.frame);
            return;
        }
        s.flush_at = None;
        self.send(DetailUpdate::Logs {
            session: s.log_number,
            lines: s.take_pending(),
            dropped: mem::take(&mut s.dropped),
            in_flight: self.in_flight.clone(),
        });
    }
}
