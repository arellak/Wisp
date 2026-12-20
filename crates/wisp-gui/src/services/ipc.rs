use std::{
    path::PathBuf,
    sync::{Arc, mpsc::SyncSender},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    sync::{mpsc::UnboundedReceiver, watch},
    time::{Instant, sleep, sleep_until, timeout},
};
use tracing::{debug, info, warn};
use wisp_core::{
    ByteSize, Config, EngineState,
    config::WindowGeometry,
    disk::{CompactMethod, CompactResult, TrimResult},
    metrics::MetricsSample,
    resources::{EngineStats, OomEvent},
};
use wisp_ipc::{
    Client, ClientError, DowngradeUpdate, Endpoint, EngineVersions, Event, InstallUpdate, LogLine,
    PeerInfo, ShowGui, Subscription, Topic, UPDATE_VERSION, UpdateState,
};

use crate::{
    services::{
        compose::ComposeUpdate,
        daemon::DaemonLauncher,
        docker::{ActionUpdate, DetailUpdate},
        troubleshoot::TroubleshootUpdate,
    },
    state::{
        Connection, Offline, OfflineReason,
        resources::{Change, FeedStatus},
        settings::field,
        window,
    },
};

const LAUNCH_WAIT: Duration = Duration::from_secs(5);
const LAUNCH_POLL: Duration = Duration::from_millis(200);
const SAVE_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(60);
const RESTART_PAUSE: Duration = Duration::from_millis(500);
const LAZY_START_RECHECK: Duration = Duration::from_secs(2);
/// Allow two sampling ticks for queued readings, even if the Windows clock moves back.
const METRICS_RESTART_WINDOW: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineAction {
    Start,
    Stop,
    Restart,
}

impl EngineAction {
    pub fn failure_title(self) -> &'static str {
        match self {
            Self::Start => "Could not start the engine",
            Self::Stop => "Could not stop the engine",
            Self::Restart => "Could not restart the engine",
        }
    }
}

/// A config the Settings page saves. With a `base`, only the fields edited since `base` are
/// written over what wispd has then, so changes from other clients survive.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConfigChange {
    pub base: Option<Config>,
    pub edited: Config,
}

impl ConfigChange {
    /// Only a preference edited in this form may override another client's opt-out.
    pub fn telemetry_changed(&self) -> bool {
        self.base
            .as_ref()
            .is_some_and(|base| field::Field::Telemetry.differs(base, &self.edited))
    }

    pub fn onto(&self, current: &Config) -> Config {
        match &self.base {
            Some(base) => field::rebase(base, &self.edited, current),
            None => self.edited.clone(),
        }
    }
}

/// What the Settings page asks of wispd.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsRequest {
    Apply(Box<ConfigChange>),
    RestartEngine,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsUpdate {
    /// wispd validated and saved this config.
    Applied(Box<Config>),
    Rejected(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskAction {
    Trim,
    Compact,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCommand {
    Check,
    Install {
        version: String,
        stop_containers: bool,
    },
    Downgrade {
        version: String,
    },
}

#[derive(Debug)]
pub enum Command {
    Reconnect,
    Engine(EngineAction),
    /// Hand space freed in the engine back to Windows (#40), best effort.
    TrimDisk,
    /// Trim or compact on request, with the result as a toast.
    Disk(DiskAction),
    /// Follow the `metrics` topic, which the dashboard's charts and the status bar show.
    WatchMetrics(bool),
    /// Shut wispd down and start it again.
    RestartDaemon,
    /// Write the defaults, keeping the window geometry and telemetry preference.
    ResetSettings,
    EraseEngine {
        reinstall: bool,
        confirmation: String,
    },
    /// Save the Settings page's edits.
    ApplyConfig(Box<ConfigChange>),
    Update(UpdateCommand),
    SaveWindow {
        geometry: WindowGeometry,
        done: SyncSender<()>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum MetricsUpdate {
    /// What wispd kept, oldest first; replaces what the app has.
    History(Vec<MetricsSample>),
    Sample(Box<MetricsSample>),
    /// There is no live reading for the current engine.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Connection(Connection),
    ActionFailed {
        action: EngineAction,
        message: String,
    },
    Log(LogLine),
    Feed(FeedStatus),
    Resources(Vec<Change>),
    Show(ShowGui),
    Action(ActionUpdate),
    Detail(DetailUpdate),
    Compose(ComposeUpdate),
    Stats(Box<EngineStats>),
    Oom(OomEvent),
    Metrics(MetricsUpdate),
    EngineVersions(Option<EngineVersions>),
    DiskBusy(bool),
    Config(Box<Config>),
    Settings(SettingsUpdate),
    Troubleshoot(TroubleshootUpdate),
    /// `None` when wispd is too old to update itself.
    UpdateState(Option<Box<UpdateState>>),
    /// Wisp was quit from the tray (GH-288).
    Quit,
}

impl From<SettingsRequest> for Command {
    fn from(request: SettingsRequest) -> Self {
        match request {
            SettingsRequest::Apply(change) => Self::ApplyConfig(change),
            SettingsRequest::RestartEngine => Self::Engine(EngineAction::Restart),
        }
    }
}

pub type Sink = Arc<dyn Fn(Update) + Send + Sync>;

pub struct IpcOptions {
    pub endpoint: Endpoint,
    pub launcher: Option<DaemonLauncher>,
    pub config_file: PathBuf,
    pub retry_interval: Duration,
}

enum SessionEnd {
    Exit,
    Disconnected(Option<ClientError>),
    Restart,
}

enum Wake {
    Exit,
    Manual,
    Timer,
}

pub async fn run(options: IpcOptions, commands: UnboundedReceiver<Command>, sink: Sink) {
    let (running, _) = watch::channel(false);
    run_with_engine(options, commands, sink, running).await;
}

fn publish_connection(
    sink: &Sink,
    running: &watch::Sender<bool>,
    connection: Connection,
    notification: bool,
) {
    let now = connection.engine() == Some(&EngineState::Running);
    // wispd can coalesce a stop and restart into one Running notification.
    // A get_state snapshot, including a manual refresh, carries no such signal.
    running.send_if_modified(|was| std::mem::replace(was, now) != now || (notification && now));
    sink(Update::Connection(connection));
}

pub async fn run_with_engine(
    options: IpcOptions,
    mut commands: UnboundedReceiver<Command>,
    sink: Sink,
    running: watch::Sender<bool>,
) {
    let mut launch = options.launcher.is_some();
    let mut announce = true;
    let mut metrics_wanted = false;
    loop {
        if announce {
            publish_connection(&sink, &running, Connection::Connecting, false);
        }
        let error = match connect(&options, launch).await {
            Ok(client) => {
                match session(client, &mut commands, &sink, &running, &mut metrics_wanted).await {
                    SessionEnd::Exit => return,
                    SessionEnd::Restart => {
                        info!("restarting wispd");
                        launch = options.launcher.is_some();
                        announce = true;
                        continue;
                    }
                    SessionEnd::Disconnected(error) => {
                        info!("the connection to wispd ended");
                        error
                    }
                }
            }
            Err(error) => Some(error),
        };
        launch = false;
        let offline = match &error {
            Some(error) => Offline::from(error),
            None => Offline {
                reason: OfflineReason::NotRunning,
                message: "the connection to wispd was closed".to_owned(),
            },
        };
        debug!(reason = ?offline.reason, message = %offline.message, "wispd is offline");
        publish_connection(&sink, &running, Connection::Offline(offline), false);
        match wait_offline(&options, &mut commands, &sink, &mut metrics_wanted).await {
            Wake::Exit => return,
            Wake::Manual => {
                launch = options.launcher.is_some();
                announce = true;
            }
            Wake::Timer => announce = false,
        }
    }
}

async fn connect(options: &IpcOptions, launch: bool) -> Result<Client, ClientError> {
    let error = match open(&options.endpoint).await {
        Ok(client) => return Ok(client),
        Err(error) => error,
    };
    let launcher = match (&options.launcher, &error) {
        (Some(launcher), ClientError::Unavailable { .. }) if launch => launcher,
        _ => return Err(error),
    };
    info!(program = %launcher.program().display(), "starting wispd");
    if let Err(e) = launcher.launch() {
        warn!(error = %e, "cannot start wispd");
        return Err(error);
    }
    let deadline = Instant::now() + LAUNCH_WAIT;
    loop {
        sleep(LAUNCH_POLL).await;
        match open(&options.endpoint).await {
            Ok(client) => return Ok(client),
            Err(e @ ClientError::Unavailable { .. }) if Instant::now() < deadline => {
                debug!(error = %e, "waiting for wispd");
            }
            Err(e) => return Err(e),
        }
    }
}

async fn open(endpoint: &Endpoint) -> Result<Client, ClientError> {
    Client::connect(endpoint, PeerInfo::new("wisp-gui")).await
}

async fn session(
    client: Client,
    commands: &mut UnboundedReceiver<Command>,
    sink: &Sink,
    running: &watch::Sender<bool>,
    metrics_wanted: &mut bool,
) -> SessionEnd {
    let client = Arc::new(client);
    let daemon_version = client.server().server.version.clone();
    let subscribed = async {
        let states = client.subscribe(Topic::EngineState).await?;
        let logs = client.subscribe(Topic::Log).await?;
        let engine = client.get_state().await?;
        Ok::<_, ClientError>((states, logs, engine))
    };
    let (mut states, mut logs, engine) = match subscribed.await {
        Ok(subscribed) => subscribed,
        Err(error) => return SessionEnd::Disconnected(Some(error)),
    };
    let mut ooms = optional_subscription(&client, Topic::Oom).await;
    let mut show_requests = optional_subscription(&client, Topic::ShowGui).await;
    let mut quits = optional_subscription(&client, Topic::Quit).await;
    let mut updates = watch_updates(&client, sink).await;
    let mut metrics = if *metrics_wanted {
        watch_metrics(&client, sink).await
    } else {
        None
    };
    info!(version = %daemon_version, state = %engine, "connected to wispd");
    let online = |engine: EngineState, notification| {
        if engine == EngineState::Running {
            spawn_start_stats(client.clone(), sink.clone());
            spawn_versions(client.clone(), sink.clone());
        }
        let connection = Connection::Online {
            daemon_version: daemon_version.clone(),
            engine,
        };
        publish_connection(sink, running, connection, notification);
    };
    // The config file read at start may be older than what wispd has.
    match client.get_config().await {
        Ok(config) => sink(Update::Config(Box::new(config))),
        Err(error) => warn!(error = %error, "cannot read the config from wispd"),
    }
    online(engine, false);
    let mut metrics_after = None;
    loop {
        tokio::select! {
            event = states.recv() => match event {
                Some(Event::EngineState(engine)) => {
                    if engine == EngineState::Running && *running.borrow() && metrics.is_some() {
                        // A coalesced restart has no Stopping event to clear the UI.
                        sink(Update::Metrics(MetricsUpdate::Unavailable));
                        // The metrics queue can still hold samples wispd began before
                        // this restart. Both processes timestamp on the same host.
                        let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
                        metrics_after = Some((at.as_millis(), Instant::now()));
                    }
                    online(engine, true);
                }
                Some(_) => {}
                None => return SessionEnd::Disconnected(None),
            },
            event = next_event(&mut ooms) => match event {
                Some(Event::Oom(oom)) => {
                    sink(Update::Oom(oom));
                    spawn_stats(client.clone(), sink.clone());
                }
                Some(_) => {}
                None => ooms = None,
            },
            event = logs.recv() => match event {
                Some(Event::Log(line)) => sink(Update::Log(line)),
                Some(_) => {}
                None => return SessionEnd::Disconnected(None),
            },
            event = next_event(&mut show_requests) => match event {
                Some(Event::ShowGui(request)) => sink(Update::Show(request)),
                Some(_) => {}
                None => show_requests = None,
            },
            event = next_event(&mut quits) => match event {
                Some(Event::Quit) => {
                    info!("Wisp was quit from the tray; the app closes");
                    sink(Update::Quit);
                    return SessionEnd::Exit;
                }
                Some(_) => {}
                None => quits = None,
            },
            event = next_event(&mut updates) => match event {
                Some(Event::Update(state)) => sink(Update::UpdateState(Some(state))),
                Some(_) => {}
                None => updates = None,
            },
            event = next_event(&mut metrics) => match event {
                Some(Event::Metrics(sample)) => {
                    if metrics_after.is_some_and(|(cutoff, since)| {
                        u128::from(sample.at) <= cutoff && since.elapsed() < METRICS_RESTART_WINDOW
                    }) {
                        continue;
                    }
                    metrics_after = None;
                    sink(Update::Metrics(MetricsUpdate::Sample(sample)));
                }
                Some(_) => {}
                None => {
                    metrics = None;
                    sink(Update::Metrics(MetricsUpdate::Unavailable));
                }
            },
            command = commands.recv() => match command {
                None => return SessionEnd::Exit,
                Some(Command::Reconnect) => match client.get_state().await {
                    Ok(engine) => online(engine, false),
                    Err(error) => return SessionEnd::Disconnected(Some(error)),
                },
                Some(Command::Engine(action)) => spawn_action(client.clone(), action, sink.clone()),
                Some(Command::TrimDisk) => spawn_trim(client.clone()),
                Some(Command::Disk(action)) => spawn_disk(client.clone(), action, sink.clone()),
                Some(Command::WatchMetrics(wanted)) => {
                    *metrics_wanted = wanted;
                    if !wanted {
                        metrics = None;
                        metrics_after = None;
                        sink(Update::Metrics(MetricsUpdate::Unavailable));
                    } else if metrics.is_none() {
                        metrics = watch_metrics(&client, sink).await;
                    }
                }
                Some(Command::RestartDaemon) => {
                    drop(metrics);
                    return restart_daemon(&client, &mut states, sink, running).await;
                }
                Some(Command::ResetSettings) => spawn_reset(client.clone(), sink.clone()),
                Some(Command::EraseEngine { reinstall, confirmation }) => {
                    spawn_erase(client.clone(), sink.clone(), reinstall, confirmation);
                }
                Some(Command::ApplyConfig(change)) => spawn_apply(client.clone(), *change, sink.clone()),
                Some(Command::Update(command)) => spawn_update(client.clone(), command, sink.clone()),
                Some(Command::SaveWindow { geometry, done }) => {
                    if let Err(error) = save_over_ipc(&client, geometry).await {
                        warn!(error = %error, "cannot save the window geometry");
                    }
                    let _ = done.try_send(());
                }
            },
        }
    }
}

/// A topic added after 1.0: an older wispd rejects it, which must not end the session.
async fn optional_subscription(client: &Client, topic: Topic) -> Option<Subscription> {
    let version = client.server().protocol_version;
    if version < topic.since() {
        info!(%version, ?topic, "wispd is too old for this topic");
        return None;
    }
    match client.subscribe(topic).await {
        Ok(subscription) => Some(subscription),
        Err(error) => {
            warn!(error = %error, ?topic, "cannot subscribe to a wispd topic");
            None
        }
    }
}

/// Subscribes before reading, so no change falls between the state and the first event.
async fn watch_updates(client: &Client, sink: &Sink) -> Option<Subscription> {
    let subscription = optional_subscription(client, Topic::Update).await;
    if subscription.is_none() {
        sink(Update::UpdateState(None));
        return None;
    }
    match client.get_update().await {
        Ok(state) => sink(Update::UpdateState(Some(Box::new(state)))),
        Err(error) => warn!(error = %error, "cannot read the update state"),
    }
    subscription
}

fn spawn_update(client: Arc<Client>, command: UpdateCommand, sink: Sink) {
    if client.server().protocol_version < UPDATE_VERSION {
        sink(Update::Action(ActionUpdate::Failed {
            title: "This wispd cannot update itself".to_owned(),
            message: "Restart Wisp to use the installed version.".to_owned(),
        }));
        return;
    }
    tokio::spawn(async move {
        let (title, result) = match command {
            UpdateCommand::Check => (
                "Could not check for updates",
                client.check_update().await.map(|_| ()),
            ),
            UpdateCommand::Install {
                version,
                stop_containers,
            } => (
                "Could not install the update",
                client
                    .install_update(InstallUpdate {
                        version,
                        stop_containers,
                    })
                    .await,
            ),
            UpdateCommand::Downgrade { version } => (
                "Could not go back to the earlier version",
                client.downgrade_update(DowngradeUpdate { version }).await,
            ),
        };
        if let Err(error) = result {
            warn!(error = %error, "the update request failed");
            sink(Update::Action(ActionUpdate::Failed {
                title: title.to_owned(),
                message: error.to_string(),
            }));
        }
    });
}

async fn next_event(subscription: &mut Option<Subscription>) -> Option<Event> {
    match subscription {
        Some(subscription) => subscription.recv().await,
        None => std::future::pending().await,
    }
}

/// Subscribes first, so no sample falls between the history and the first event; the
/// dashboard can promote an overlapping point to a live reading without duplicating it.
async fn watch_metrics(client: &Client, sink: &Sink) -> Option<Subscription> {
    let subscription = optional_subscription(client, Topic::Metrics).await?;
    match client.get_metrics().await {
        Ok(history) => sink(Update::Metrics(MetricsUpdate::History(history))),
        Err(error) => debug!(error = %error, "cannot read the metrics history"),
    }
    Some(subscription)
}

async fn restart_daemon(
    client: &Client,
    states: &mut Subscription,
    sink: &Sink,
    running: &watch::Sender<bool>,
) -> SessionEnd {
    if let Err(error) = client.shutdown().await {
        warn!(error = %error, "cannot shut wispd down");
        sink(Update::Action(ActionUpdate::Failed {
            title: "Could not restart wispd".to_owned(),
            message: error.to_string(),
        }));
        return SessionEnd::Disconnected(Some(error));
    }
    publish_connection(sink, running, Connection::Connecting, false);
    let closed = async { while states.recv().await.is_some() {} };
    if timeout(SHUTDOWN_WAIT, closed).await.is_err() {
        warn!("wispd did not close the connection after shutdown");
    }
    sleep(RESTART_PAUSE).await;
    SessionEnd::Restart
}

fn spawn_versions(client: Arc<Client>, sink: Sink) {
    tokio::spawn(async move {
        match client.get_engine_versions().await {
            Ok(versions) => sink(Update::EngineVersions(versions)),
            Err(error) => debug!(error = %error, "cannot read the engine versions"),
        }
    });
}

fn trim_message(trim: &TrimResult) -> String {
    format!(
        "Windows got {} back from the engine disk.",
        ByteSize(trim.allocated_before.saturating_sub(trim.allocated_after)).approx(),
    )
}

fn compact_message(result: &CompactResult) -> String {
    let freed = ByteSize(
        result
            .allocated_before
            .saturating_sub(result.allocated_after),
    )
    .approx();
    match result.method {
        CompactMethod::Trim => format!("Windows got {freed} back from the engine disk."),
        CompactMethod::WslCompact => {
            format!("The engine disk is sparse now and {freed} smaller.")
        }
    }
}

fn spawn_disk(client: Arc<Client>, action: DiskAction, sink: Sink) {
    tokio::spawn(async move {
        sink(Update::DiskBusy(true));
        let update = match action {
            DiskAction::Trim => match client.disk_trim().await {
                Ok(trim) => ActionUpdate::Succeeded {
                    title: "Disk trimmed".to_owned(),
                    message: trim_message(&trim),
                },
                Err(error) => ActionUpdate::Failed {
                    title: "Could not trim the disk".to_owned(),
                    message: error.to_string(),
                },
            },
            DiskAction::Compact => match client.disk_compact().await {
                Ok(result) => ActionUpdate::Succeeded {
                    title: "Disk space reclaimed".to_owned(),
                    message: compact_message(&result),
                },
                Err(error) => ActionUpdate::Failed {
                    title: "Could not reclaim disk space".to_owned(),
                    message: error.to_string(),
                },
            },
        };
        sink(Update::DiskBusy(false));
        sink(Update::Action(update));
    });
}

fn spawn_erase(client: Arc<Client>, sink: Sink, reinstall: bool, confirmation: String) {
    tokio::spawn(async move {
        sink(Update::DiskBusy(true));
        let result = if reinstall {
            client.reset_engine(confirmation).await
        } else {
            client.purge_engine(confirmation).await
        };
        let update = match result {
            Ok(()) if reinstall => ActionUpdate::Succeeded {
                title: "Engine reset".to_owned(),
                message: "A fresh engine is running.".to_owned(),
            },
            Ok(()) => ActionUpdate::Succeeded {
                title: "Engine data purged".to_owned(),
                message: "The next start installs a fresh engine.".to_owned(),
            },
            Err(error) => ActionUpdate::Failed {
                title: "Engine operation failed".to_owned(),
                message: error.to_string(),
            },
        };
        sink(Update::DiskBusy(false));
        sink(Update::Action(update));
    });
}

fn spawn_reset(client: Arc<Client>, sink: Sink) {
    tokio::spawn(async move {
        let reset = async {
            let current = client.get_config().await?;
            let mut config = Config::default();
            config.ui.window = current.ui.window;
            config.general.telemetry = current.general.telemetry;
            save_settings(&client, config, false).await
        };
        match reset.await {
            Ok(config) => {
                sink(Update::Config(Box::new(config)));
                sink(Update::Action(ActionUpdate::Succeeded {
                    title: "Settings reset".to_owned(),
                    message: "Your telemetry preference is unchanged.".to_owned(),
                }));
            }
            Err(error) => sink(Update::Action(ActionUpdate::Failed {
                title: "Could not reset the settings".to_owned(),
                message: error.to_string(),
            })),
        }
    });
}

async fn save_settings(
    client: &Client,
    config: Config,
    telemetry_changed: bool,
) -> Result<Config, ClientError> {
    if telemetry_changed {
        client.set_config_with_telemetry(config.clone()).await?;
    } else {
        client.set_config(config.clone()).await?;
        // The daemon preserves its current telemetry preference on unrelated saves.
        match client.get_config().await {
            Ok(saved) => return Ok(saved),
            Err(error) => warn!(%error, "cannot refresh settings after saving"),
        }
    }
    Ok(config)
}

fn spawn_apply(client: Arc<Client>, change: ConfigChange, sink: Sink) {
    tokio::spawn(async move {
        let save = async {
            let telemetry_changed = change.telemetry_changed();
            let config = match change.base {
                Some(_) => change.onto(&client.get_config().await?),
                None => change.edited,
            };
            save_settings(&client, config, telemetry_changed).await
        };
        let update = match save.await {
            Ok(config) => {
                info!("saved the settings");
                SettingsUpdate::Applied(Box::new(config))
            }
            Err(error) => {
                warn!(error = %error, "wispd rejected the settings");
                SettingsUpdate::Rejected(error.to_string())
            }
        };
        sink(Update::Settings(update));
    });
}

/// The stats when the engine turns running. wispd may name the client that started the engine
/// lazily only just after that (GH-171), so a start without one is read again once.
fn spawn_start_stats(client: Arc<Client>, sink: Sink) {
    tokio::spawn(async move {
        match client.get_stats().await {
            Ok(stats) => {
                let named = stats.lazy_start.is_some();
                sink(Update::Stats(Box::new(stats)));
                if named {
                    return;
                }
            }
            Err(error) => debug!(error = %error, "cannot read the engine stats"),
        }
        sleep(LAZY_START_RECHECK).await;
        spawn_stats(client, sink);
    });
}

/// The effective limits, for the settings that leave them at their defaults.
fn spawn_stats(client: Arc<Client>, sink: Sink) {
    tokio::spawn(async move {
        match client.get_stats().await {
            Ok(stats) => sink(Update::Stats(Box::new(stats))),
            Err(error) => debug!(error = %error, "cannot read the engine stats"),
        }
    });
}

fn spawn_trim(client: Arc<Client>) {
    tokio::spawn(async move {
        match client.disk_trim().await {
            Ok(trim) => info!(
                discarded = trim.discarded_bytes,
                elapsed_ms = trim.elapsed_ms,
                "trimmed the engine disk",
            ),
            Err(error) => warn!(error = %error, "cannot trim the engine disk"),
        }
    });
}

fn spawn_action(client: Arc<Client>, action: EngineAction, sink: Sink) {
    tokio::spawn(async move {
        let result = match action {
            EngineAction::Start => client.start_engine().await,
            EngineAction::Stop => client.stop_engine().await,
            EngineAction::Restart => client.restart_engine().await,
        };
        if let Err(error) = result {
            warn!(?action, error = %error, "engine action failed");
            sink(Update::ActionFailed {
                action,
                message: error.to_string(),
            });
        }
    });
}

async fn save_over_ipc(client: &Client, geometry: WindowGeometry) -> Result<(), ClientError> {
    let save = async {
        let mut config = client.get_config().await?;
        if window::apply_geometry(&mut config, geometry) {
            client.set_config(config).await?;
        }
        Ok(())
    };
    timeout(SAVE_TIMEOUT, save)
        .await
        .unwrap_or(Err(ClientError::Timeout {
            method: "set_config",
            after: SAVE_TIMEOUT,
        }))
}

async fn wait_offline(
    options: &IpcOptions,
    commands: &mut UnboundedReceiver<Command>,
    sink: &Sink,
    metrics_wanted: &mut bool,
) -> Wake {
    let until = Instant::now() + options.retry_interval;
    loop {
        tokio::select! {
            () = sleep_until(until) => return Wake::Timer,
            command = commands.recv() => match command {
                None => return Wake::Exit,
                Some(Command::Reconnect) => return Wake::Manual,
                Some(Command::Engine(action)) => sink(Update::ActionFailed {
                    action,
                    message: "wispd is not running".to_owned(),
                }),
                Some(Command::TrimDisk) => debug!("wispd is not running, not trimming the disk"),
                Some(Command::WatchMetrics(wanted)) => *metrics_wanted = wanted,
                Some(Command::RestartDaemon) => return Wake::Manual,
                Some(Command::ApplyConfig(_)) => sink(Update::Settings(SettingsUpdate::Rejected(
                    "wispd is not running. Reconnect to start it, then apply again.".to_owned(),
                ))),
                Some(
                    Command::Disk(_)
                    | Command::ResetSettings
                    | Command::EraseEngine { .. }
                    | Command::Update(_),
                ) => {
                    sink(Update::Action(ActionUpdate::Failed {
                        title: "wispd is not running".to_owned(),
                        message: "Reconnect to start it, then try again.".to_owned(),
                    }));
                }
                Some(Command::SaveWindow { geometry, done }) => {
                    if let Err(error) = window::save_geometry_to_file(&options.config_file, geometry) {
                        warn!(error = %error, "cannot save the window geometry");
                    }
                    let _ = done.try_send(());
                }
            },
        }
    }
}
