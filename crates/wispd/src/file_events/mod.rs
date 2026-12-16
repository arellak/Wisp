//! Bridges file changes that Windows makes under bind sources into inotify events inside the
//! engine (GH-74). WSL's drive mount reports none of them by itself.
//!
//! While the engine runs, wispd follows dockerd's container events. For the bind sources on
//! Windows drives of created and running containers it asks the agent to keep their directories
//! open (`watch_mounts`) and watches them with `ReadDirectoryChangesW`. Each change becomes a
//! `file_events` request after a short coalescing delay. Without such containers nothing is
//! watched and no timer runs. The relay holds the start of such a container until its sources
//! are pinned ([`gate`]).

mod batch;
mod gate;
mod sources;
#[cfg(all(test, windows))]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use tokio::{
    io::{AsyncReadExt, BufReader},
    sync::{mpsc, watch},
    time::{Instant, sleep_until, timeout},
};
use tracing::{debug, info, warn};
use wisp_agent_proto::{
    ChangedPaths, FILE_EVENTS_VERSION, MountSources, Reply as AgentReply, Request,
};
use wisp_core::{Config, EngineState, config::FileEvents};
use wisp_platform::{
    EngineHost,
    engine::{AgentControl, EngineStream},
    wsl::SharedHostPaths,
};

use crate::containers::{DockerGets, open_events};
use batch::{Batch, Change, Roots, file_state};
pub use gate::BindGate;
use gate::Hold;
use sources::{EVENTS_PATH, Inspected, LIST_PATH, Listed, bind_roots, is_full_id};

/// Coalesces the several notifications an editor's save produces into one request.
const FLUSH_DELAY: Duration = Duration::from_millis(30);
/// `docker compose up` creates its containers one after the other.
const RELIST_DELAY: Duration = Duration::from_millis(20);
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const EVENTS_TIMEOUT: Duration = Duration::from_secs(10);
/// Pinning a large source walks it over 9P.
const WATCH_TIMEOUT: Duration = Duration::from_secs(120);
/// A container whose start was held keeps its sources pinned this long, even while it is still
/// stopped; a restart stops it before it starts again.
const STARTING_TTL: Duration = Duration::from_secs(10);

type Notification = notify::Result<notify::Event>;

pub struct FileEventBridge<H> {
    engine: Arc<H>,
    config: watch::Receiver<Config>,
    host_paths: SharedHostPaths,
    gate: BindGate,
}

impl<H: EngineHost> FileEventBridge<H> {
    pub fn new(
        engine: Arc<H>,
        config: watch::Receiver<Config>,
        host_paths: SharedHostPaths,
        gate: BindGate,
    ) -> Self {
        Self {
            engine,
            config,
            host_paths,
            gate,
        }
    }

    pub async fn run(mut self) {
        let mut states = self.engine.subscribe();
        loop {
            if let Some(control) = self.wanted() {
                self.session(&mut states, control).await;
            }
            tokio::select! {
                changed = states.changed() => if changed.is_err() { return },
                changed = self.config.changed() => if changed.is_err() { return },
            }
        }
    }

    fn wanted(&self) -> Option<Arc<dyn AgentControl>> {
        if self.config.borrow().mounts.file_events != FileEvents::Auto
            || self.engine.state() != EngineState::Running
        {
            return None;
        }
        self.engine.control().filter(|control| {
            control
                .protocol_version()
                .is_some_and(|version| version.supports(FILE_EVENTS_VERSION))
        })
    }

    async fn session(
        &mut self,
        states: &mut watch::Receiver<EngineState>,
        control: Arc<dyn AgentControl>,
    ) {
        let Some(transport) = self.engine.transport() else {
            return;
        };
        let (sender, mut notifications) = mpsc::unbounded_channel::<Notification>();
        let (holds, mut held) = mpsc::unbounded_channel::<Hold>();
        self.gate.open_session(holds);
        let mut session = Session {
            control,
            gets: DockerGets::new(transport.clone()),
            sender,
            watcher: None,
            roots: Roots::new(),
            pins_current: true,
            batch: Batch::default(),
            gate: self.gate.clone(),
            starting: HashMap::new(),
        };
        let mut events: Option<BufReader<EngineStream>> = None;
        // Inspections need a complete listing for this mount root and event connection.
        let mut listed_root: Option<String> = None;
        let mut reconnect_at = Some(Instant::now());
        let mut relist_at: Option<Instant> = None;
        let mut flush_at: Option<Instant> = None;
        let mut buf = [0u8; 4096];
        loop {
            tokio::select! {
                changed = states.changed() => {
                    if changed.is_err() || self.wanted().is_none() {
                        break;
                    }
                }
                changed = self.config.changed() => {
                    if changed.is_err() || self.wanted().is_none() {
                        break;
                    }
                }
                () = at(reconnect_at) => {
                    reconnect_at = None;
                    match timeout(EVENTS_TIMEOUT, open_events(&*transport, EVENTS_PATH)).await {
                        Ok(Ok(stream)) => {
                            events = Some(stream);
                            relist_at = Some(Instant::now());
                        }
                        Ok(Err(e)) => {
                            debug!(error = %e, "cannot follow dockerd's container events");
                            reconnect_at = Some(Instant::now() + RECONNECT_DELAY);
                        }
                        Err(_) => reconnect_at = Some(Instant::now() + RECONNECT_DELAY),
                    }
                }
                read = read_some(&mut events, &mut buf) => match read {
                    Ok(0) | Err(_) => {
                        events = None;
                        listed_root = None;
                        reconnect_at = Some(Instant::now() + RECONNECT_DELAY);
                    }
                    Ok(_) => {
                        relist_at.get_or_insert_with(|| Instant::now() + RELIST_DELAY);
                    }
                },
                () = at(relist_at) => {
                    relist_at = None;
                    let mount_root = self.host_paths.get().root().as_str().to_owned();
                    listed_root = (session.relist(&mount_root).await && events.is_some())
                        .then_some(mount_root);
                }
                Some(hold) = held.recv() => {
                    let target = hold.container.clone();
                    let mut single = true;
                    let mut done = Vec::new();
                    session.hold(hold, &mut done);
                    while let Ok(hold) = held.try_recv() {
                        single &= hold.container == target;
                        session.hold(hold, &mut done);
                    }
                    let mount_root = self.host_paths.get().root().as_str().to_owned();
                    // Keep the event relist scheduled after a targeted update. Only a
                    // complete listing supersedes pending renames, stops and removals.
                    let current = listed_root.as_deref() == Some(mount_root.as_str());
                    if !(current && single && session.pin_start(&target, &mount_root).await) {
                        listed_root = (session.relist(&mount_root).await && events.is_some())
                            .then_some(mount_root);
                        if listed_root.is_some() {
                            relist_at = None;
                        }
                    }
                    for done in done {
                        let _ = done.send(());
                    }
                }
                Some(notification) = notifications.recv() => {
                    session.notified(notification);
                    if !session.batch.is_empty() {
                        flush_at.get_or_insert_with(|| Instant::now() + FLUSH_DELAY);
                    }
                }
                () = at(flush_at) => {
                    flush_at = None;
                    session.flush().await;
                }
            }
        }
        self.gate.close_session();
        session
            .close(self.engine.state() == EngineState::Running)
            .await;
    }
}

async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn read_some(
    events: &mut Option<BufReader<EngineStream>>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match events {
        Some(stream) => stream.read(buf).await,
        None => std::future::pending().await,
    }
}

struct Session {
    control: Arc<dyn AgentControl>,
    gets: DockerGets,
    sender: mpsc::UnboundedSender<Notification>,
    watcher: Option<RecommendedWatcher>,
    roots: Roots,
    /// False until the agent has acknowledged the currently watched Windows roots.
    pins_current: bool,
    batch: Batch,
    gate: BindGate,
    /// Containers whose start was held, as the client named them, until when they stay pinned.
    starting: HashMap<String, Instant>,
}

impl Session {
    fn hold(&mut self, hold: Hold, done: &mut Vec<tokio::sync::oneshot::Sender<()>>) {
        self.starting
            .insert(hold.container, Instant::now() + STARTING_TTL);
        done.extend(hold.done);
    }

    /// The common create/start sequence addresses the new container by the ID returned
    /// on create. Use its resolved bind sources without rescanning unrelated containers.
    /// Return false if the caller needs an authoritative listing instead.
    async fn pin_start(&mut self, id: &str, mount_root: &str) -> bool {
        if !is_full_id(id) {
            return false;
        }
        let sources = match self.gate.known_sources(id) {
            Some(sources) => sources,
            None => {
                let path = format!("/containers/{id}/json");
                let inspected = match self.gets.json::<Inspected>(&path).await {
                    Ok(inspected) => inspected,
                    Err(e) => {
                        debug!(error = %e, "cannot inspect a starting container's bind mounts");
                        return false;
                    }
                };
                let Some(sources) = inspected.sources_for(id, mount_root) else {
                    return false;
                };
                self.gate.inspected(id, sources.clone());
                sources
            }
        };
        if !sources.is_empty() {
            // WatchMounts replaces the whole set. Only an authoritative listing can
            // retire existing sources that belong to other containers.
            let roots = bind_roots(
                self.roots.values().chain(&sources).map(String::as_str),
                mount_root,
            );
            self.apply_roots(roots).await;
        }
        true
    }

    async fn relist(&mut self, mount_root: &str) -> bool {
        let listed = match self.gets.json::<Vec<Listed>>(LIST_PATH).await {
            Ok(listed) => listed,
            Err(e) => {
                debug!(error = %e, "cannot list the containers' bind mounts");
                return false;
            }
        };
        let sources: Vec<Vec<String>> = listed
            .iter()
            .map(|container| container.drive_sources(mount_root))
            .collect();
        self.gate
            .listed(listed.iter().zip(&sources).map(|(container, sources)| {
                (
                    container.id.clone(),
                    container.names.clone().unwrap_or_default(),
                    sources.clone(),
                )
            }));
        let now = Instant::now();
        self.starting.retain(|_, until| *until > now);
        let starting: HashSet<String> = self
            .starting
            .keys()
            .filter_map(|container| self.gate.resolve(container))
            .collect();
        let roots = bind_roots(
            listed
                .iter()
                .zip(&sources)
                .filter(|(container, _)| container.is_active() || starting.contains(&container.id))
                .flat_map(|(_, sources)| sources.iter().map(String::as_str)),
            mount_root,
        );
        self.apply_roots(roots).await;
        true
    }

    async fn apply_roots(&mut self, roots: Roots) {
        if roots != self.roots {
            self.gate.pinned([]);
            self.pins_current = false;
            self.watch(&roots);
            self.batch.set_roots(roots.clone());
            self.roots = roots;
        }
        if self.pins_current {
            return;
        }
        let sources = self.roots.values().cloned().collect::<Vec<_>>();
        let count = sources.len();
        match timeout(
            WATCH_TIMEOUT,
            self.control
                .request(Request::WatchMounts(MountSources { sources })),
        )
        .await
        {
            Ok(Ok(AgentReply::Mounts(report))) => {
                self.gate.pinned(self.roots.values().cloned());
                self.pins_current = true;
                info!(
                    sources = count,
                    pinned = report.pinned,
                    truncated = report.truncated,
                    "bridging file events for Windows bind mounts",
                );
            }
            Ok(Ok(other)) => warn!(reply = ?other, "unexpected reply to watch_mounts"),
            Ok(Err(e)) => warn!(error = %e, "wisp-agent cannot watch the bind sources"),
            Err(_) => warn!("wisp-agent did not answer watch_mounts in time"),
        }
    }

    /// One recursive `ReadDirectoryChangesW` per source; none at all without sources.
    fn watch(&mut self, roots: &Roots) {
        if roots.is_empty() {
            self.watcher = None;
            return;
        }
        let mut watcher = match self.watcher.take() {
            Some(watcher) => watcher,
            None => {
                let sender = self.sender.clone();
                match notify::recommended_watcher(move |notification| {
                    let _ = sender.send(notification);
                }) {
                    Ok(watcher) => watcher,
                    Err(e) => {
                        warn!(error = %e, "cannot watch the bind sources on Windows");
                        return;
                    }
                }
            }
        };
        for gone in self.roots.keys().filter(|root| !roots.contains_key(*root)) {
            let _ = watcher.unwatch(gone);
        }
        for added in roots.keys().filter(|root| !self.roots.contains_key(*root)) {
            if let Err(e) = watcher.watch(added, RecursiveMode::Recursive) {
                warn!(path = %added.display(), error = %e, "cannot watch a bind source");
            }
        }
        self.watcher = Some(watcher);
    }

    fn notified(&mut self, notification: Notification) {
        let event = match notification {
            Ok(event) => event,
            Err(e) => {
                debug!(error = %e, "a bind source watch failed");
                return;
            }
        };
        if event.need_rescan() {
            warn!("Windows dropped change notifications for a bind source; touching its roots");
            self.batch.rescan();
            return;
        }
        let change = match event.kind {
            EventKind::Access(_) => return,
            EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_)) => Change::Name,
            _ => Change::Content,
        };
        let now = Instant::now().into_std();
        for path in &event.paths {
            self.batch.add(change, path, now, file_state);
        }
    }

    async fn flush(&mut self) {
        let paths = self.batch.take(Instant::now().into_std());
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        match timeout(
            EVENTS_TIMEOUT,
            self.control
                .request(Request::FileEvents(ChangedPaths { paths })),
        )
        .await
        {
            Ok(Ok(AgentReply::FileEvents(report))) => debug!(
                paths = count,
                touched = report.touched,
                skipped = report.skipped,
                failed = report.failed,
                pinned = report.pinned,
                "file events bridged",
            ),
            Ok(Ok(other)) => warn!(reply = ?other, "unexpected reply to file_events"),
            Ok(Err(e)) => debug!(error = %e, "wisp-agent cannot bridge file events"),
            Err(_) => warn!("wisp-agent did not answer file_events in time"),
        }
    }

    async fn close(mut self, engine_running: bool) {
        self.watcher = None;
        if engine_running && !self.roots.is_empty() {
            let request = Request::WatchMounts(MountSources::default());
            if let Ok(Err(e)) = timeout(EVENTS_TIMEOUT, self.control.request(request)).await {
                debug!(error = %e, "cannot release the bind sources");
            }
            info!("stopped bridging file events");
        }
    }
}
