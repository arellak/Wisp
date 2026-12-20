#![allow(clippy::unwrap_used)]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::sync_channel,
    },
    time::Duration,
};

use tokio::{
    sync::{
        mpsc::{UnboundedReceiver, unbounded_channel},
        oneshot,
    },
    task::JoinHandle,
    time::timeout,
};
use wisp_core::{
    Config, EngineState, ErrorCode, HasErrorCode, config::WindowGeometry, metrics::MetricsSample,
};
use wisp_gui::{
    services::{
        Command, ConfigChange, EngineAction, IpcOptions, MetricsUpdate, SettingsUpdate, Sink,
        Update, ipc,
    },
    state::{Connection, OfflineReason},
};
use wisp_ipc::{
    Client, Endpoint, ErrorPayload, Event, EventBus, GuiPage, Handler, Instance, LogLevel, LogLine,
    Method, PROTOCOL_VERSION, PeerInfo, ProtocolVersion, Reply, Server, ShowGui, Topic,
    VersionInfo,
};

const WAIT: Duration = Duration::from_secs(10);

fn unique_endpoint() -> Endpoint {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let name = format!(
        "wisp-test-gui-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    );
    Endpoint::named(&name).unwrap()
}

struct FakeDaemon {
    state: Mutex<EngineState>,
    config: Mutex<Config>,
}

impl Handler for FakeDaemon {
    async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
        match method {
            Method::GetState => Ok(Reply::State(self.state.lock().unwrap().clone())),
            Method::GetConfig => Ok(Reply::Config(Box::new(self.config.lock().unwrap().clone()))),
            Method::SetConfig(mut config) => {
                let mut current = self.config.lock().unwrap();
                config.general.telemetry = current.general.telemetry;
                *current = *config;
                Ok(Reply::Ok)
            }
            Method::SetConfigWithTelemetry(config) => {
                *self.config.lock().unwrap() = *config;
                Ok(Reply::Ok)
            }
            Method::GetVersion => Ok(Reply::Version(VersionInfo::current())),
            Method::GetMetrics => Ok(Reply::Metrics(vec![MetricsSample {
                at: 1_000,
                ..MetricsSample::default()
            }])),
            other => Err(ErrorPayload::new(
                ErrorCode::NotImplemented,
                format!("`{}` is not implemented yet", other.name()),
            )),
        }
    }
}

struct Running {
    daemon: Arc<FakeDaemon>,
    events: EventBus,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

struct SharedDaemon(Arc<FakeDaemon>);

impl Handler for SharedDaemon {
    async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
        self.0.handle(method).await
    }
}

async fn serve(endpoint: &Endpoint) -> Running {
    serve_as(endpoint, PROTOCOL_VERSION).await
}

async fn serve_as(endpoint: &Endpoint, version: ProtocolVersion) -> Running {
    let listener = match wisp_ipc::acquire(endpoint, PeerInfo::new("test"))
        .await
        .unwrap()
    {
        Instance::Primary(listener) => listener,
        Instance::Secondary(_) => panic!("the test endpoint is already in use"),
    };
    let daemon = Arc::new(FakeDaemon {
        state: Mutex::new(EngineState::Stopped),
        config: Mutex::new(Config::default()),
    });
    let events = EventBus::new();
    let (stop, stopped) = oneshot::channel();
    let server = Server::new(listener, SharedDaemon(daemon.clone()), events.clone())
        .with_protocol_version(version);
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));
    Running {
        daemon,
        events,
        stop,
        task,
    }
}

fn channel_sink() -> (Sink, UnboundedReceiver<Update>) {
    let (sender, updates) = unbounded_channel();
    let sink: Sink = Arc::new(move |update| {
        let _ = sender.send(update);
    });
    (sink, updates)
}

async fn next(updates: &mut UnboundedReceiver<Update>) -> Update {
    timeout(WAIT, updates.recv()).await.unwrap().unwrap()
}

async fn next_connection(updates: &mut UnboundedReceiver<Update>) -> Connection {
    loop {
        if let Update::Connection(connection) = next(updates).await {
            return connection;
        }
    }
}

async fn next_metrics(updates: &mut UnboundedReceiver<Update>) -> MetricsUpdate {
    loop {
        if let Update::Metrics(update) = next(updates).await {
            return update;
        }
    }
}

fn options(endpoint: Endpoint, dir: &tempfile::TempDir) -> IpcOptions {
    IpcOptions {
        endpoint,
        launcher: None,
        config_file: dir.path().join("config.toml"),
        retry_interval: Duration::from_millis(100),
    }
}

#[tokio::test]
async fn a_running_event_advances_the_engine_session_but_a_state_snapshot_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = unique_endpoint();
    let server = serve(&endpoint).await;
    *server.daemon.state.lock().unwrap() = EngineState::Running;
    let (sink, mut updates) = channel_sink();
    let (commands, receiver) = unbounded_channel();
    let (sender, mut running) = tokio::sync::watch::channel(false);
    let client = tokio::spawn(ipc::run_with_engine(
        options(endpoint, &dir),
        receiver,
        sink,
        sender,
    ));
    assert_eq!(next_connection(&mut updates).await, Connection::Connecting);
    assert_eq!(
        next_connection(&mut updates).await.engine(),
        Some(&EngineState::Running),
    );
    assert!(*running.borrow_and_update());
    commands.send(Command::WatchMetrics(true)).unwrap();
    assert!(matches!(
        next_metrics(&mut updates).await,
        MetricsUpdate::History(_),
    ));
    let mut sample = MetricsSample {
        at: 2_000,
        engine: Some(Default::default()),
        ..MetricsSample::default()
    };
    server
        .events
        .publish(Event::Metrics(Box::new(sample.clone())));
    assert_eq!(
        next_metrics(&mut updates).await,
        MetricsUpdate::Sample(Box::new(sample.clone())),
    );
    commands.send(Command::Reconnect).unwrap();
    loop {
        match next(&mut updates).await {
            Update::Connection(connection) => {
                assert_eq!(connection.engine(), Some(&EngineState::Running));
                break;
            }
            Update::Metrics(update) => panic!("a refresh changed the live readings: {update:?}"),
            _ => {}
        }
    }
    assert!(
        !running.has_changed().unwrap(),
        "a refresh leaves active work alone",
    );
    server
        .events
        .publish(Event::EngineState(EngineState::Running));
    loop {
        match next(&mut updates).await {
            Update::Metrics(update) => {
                assert_eq!(update, MetricsUpdate::Unavailable);
                break;
            }
            Update::Connection(_) => panic!("a restart kept the previous engine's readings"),
            _ => {}
        }
    }
    assert_eq!(
        next_connection(&mut updates).await.engine(),
        Some(&EngineState::Running),
    );
    assert!(
        running.has_changed().unwrap(),
        "a coalesced restart invalidates old work",
    );
    // The independent metrics queue can still deliver a point from the previous engine.
    sample.at += 1;
    server
        .events
        .publish(Event::Metrics(Box::new(sample.clone())));
    sample.at = u64::MAX;
    server
        .events
        .publish(Event::Metrics(Box::new(sample.clone())));
    assert_eq!(
        next_metrics(&mut updates).await,
        MetricsUpdate::Sample(Box::new(sample)),
    );
    drop(commands);
    timeout(WAIT, client).await.unwrap().unwrap();
    server.stop.send(()).unwrap();
    timeout(WAIT, server.task).await.unwrap().unwrap();
}

#[tokio::test]
async fn follows_engine_state_and_reports_failed_actions() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = unique_endpoint();
    let server = serve(&endpoint).await;
    let (sink, mut updates) = channel_sink();
    let (commands, receiver) = unbounded_channel();
    let client = tokio::spawn(ipc::run(options(endpoint, &dir), receiver, sink));

    assert_eq!(next_connection(&mut updates).await, Connection::Connecting);
    let online = next_connection(&mut updates).await;
    assert_eq!(online.engine(), Some(&EngineState::Stopped));
    assert_eq!(online.daemon_version(), Some(wisp_core::VERSION));

    server
        .events
        .publish(Event::EngineState(EngineState::Running));
    assert_eq!(
        next_connection(&mut updates).await.engine(),
        Some(&EngineState::Running),
    );

    let line = LogLine {
        level: LogLevel::Info,
        target: "wispd".to_owned(),
        message: "hello".to_owned(),
    };
    server.events.publish(Event::Log(line.clone()));
    assert_eq!(next(&mut updates).await, Update::Log(line));

    let show = ShowGui::page(GuiPage::Troubleshoot);
    assert_eq!(
        server.events.publish(Event::ShowGui(show)),
        1,
        "an online GUI listens for show_gui, so wispd raises it instead of starting another",
    );
    assert_eq!(next(&mut updates).await, Update::Show(show));

    commands.send(Command::Engine(EngineAction::Start)).unwrap();
    match next(&mut updates).await {
        Update::ActionFailed { action, message } => {
            assert_eq!(action, EngineAction::Start);
            assert!(message.contains("not implemented"), "{message}");
        }
        other => panic!("expected a failed action, got {other:?}"),
    }

    let geometry = WindowGeometry {
        x: 10,
        y: 20,
        width: 1000,
        height: 700,
    };
    let (done, saved) = sync_channel(1);
    commands
        .send(Command::SaveWindow { geometry, done })
        .unwrap();
    tokio::task::spawn_blocking(move || saved.recv_timeout(WAIT))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        server.daemon.config.lock().unwrap().ui.window,
        Some(geometry),
    );

    let _ = server.stop.send(());
    timeout(WAIT, server.task).await.unwrap().unwrap();
    match next_connection(&mut updates).await {
        Connection::Offline(offline) => assert_eq!(offline.reason, OfflineReason::NotRunning),
        other => panic!("expected offline, got {other:?}"),
    }

    drop(commands);
    timeout(WAIT, client).await.unwrap().unwrap();
}

#[tokio::test]
async fn a_quit_from_the_tray_closes_the_app() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = unique_endpoint();
    let server = serve(&endpoint).await;
    let (sink, mut updates) = channel_sink();
    let (_commands, receiver) = unbounded_channel();
    let client = tokio::spawn(ipc::run(options(endpoint, &dir), receiver, sink));
    assert_eq!(next_connection(&mut updates).await, Connection::Connecting);
    next_connection(&mut updates).await;

    timeout(WAIT, server.events.wait_for_subscriber(Topic::Quit))
        .await
        .unwrap();
    assert_eq!(server.events.publish(Event::Quit), 1);
    while next(&mut updates).await != Update::Quit {}
    timeout(WAIT, client).await.unwrap().unwrap();

    let _ = server.stop.send(());
    timeout(WAIT, server.task).await.unwrap().unwrap();
}

async fn metrics_subscribers(server: &Running, wanted: usize) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while server.events.subscribers(Topic::Metrics) != wanted {
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {wanted} metrics subscribers",
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// GH-47: the dashboard follows `metrics` only while it is visible, so wispd's sampler stops.
#[tokio::test]
async fn metrics_are_followed_only_while_wanted() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = unique_endpoint();
    let server = serve(&endpoint).await;
    let (sink, mut updates) = channel_sink();
    let (commands, receiver) = unbounded_channel();
    let client = tokio::spawn(ipc::run(options(endpoint, &dir), receiver, sink));
    assert_eq!(next_connection(&mut updates).await, Connection::Connecting);
    next_connection(&mut updates).await;
    assert_eq!(server.events.subscribers(Topic::Metrics), 0);

    commands.send(Command::WatchMetrics(true)).unwrap();
    loop {
        if let Update::Metrics(MetricsUpdate::History(history)) = next(&mut updates).await {
            assert_eq!(history.len(), 1);
            break;
        }
    }
    metrics_subscribers(&server, 1).await;
    let sample = MetricsSample {
        at: 3_000,
        ..MetricsSample::default()
    };
    server
        .events
        .publish(Event::Metrics(Box::new(sample.clone())));
    loop {
        if let Update::Metrics(MetricsUpdate::Sample(got)) = next(&mut updates).await {
            assert_eq!(*got, sample);
            break;
        }
    }

    commands.send(Command::WatchMetrics(false)).unwrap();
    metrics_subscribers(&server, 0).await;
    loop {
        if let Update::Metrics(update) = next(&mut updates).await {
            assert_eq!(update, MetricsUpdate::Unavailable);
            break;
        }
    }

    commands.send(Command::WatchMetrics(true)).unwrap();
    metrics_subscribers(&server, 1).await;
    let _ = server.stop.send(());
    timeout(WAIT, server.task).await.unwrap().unwrap();
    drop(commands);
    timeout(WAIT, client).await.unwrap().unwrap();
}

/// TC-1 of GH-92: a 1.0 wispd rejects the `oom` and `show_gui` topics.
#[tokio::test]
async fn an_older_wispd_without_the_newer_topics_keeps_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = unique_endpoint();
    let server = serve_as(&endpoint, ProtocolVersion { major: 1, minor: 0 }).await;
    let probe = Client::connect(&endpoint, PeerInfo::new("probe"))
        .await
        .unwrap();
    let rejected = probe.subscribe(Topic::Oom).await.err().map(|e| e.code());
    assert_eq!(
        rejected,
        Some(ErrorCode::InvalidArgument),
        "the emulated wispd rejects oom like a 1.0 one",
    );
    drop(probe);

    let (sink, mut updates) = channel_sink();
    let (commands, receiver) = unbounded_channel();
    let client = tokio::spawn(ipc::run(options(endpoint, &dir), receiver, sink));
    assert_eq!(next_connection(&mut updates).await, Connection::Connecting);
    assert_eq!(
        next_connection(&mut updates).await.engine(),
        Some(&EngineState::Stopped),
    );
    server
        .events
        .publish(Event::EngineState(EngineState::Running));
    assert_eq!(
        next_connection(&mut updates).await.engine(),
        Some(&EngineState::Running),
        "the session stays up and follows the engine",
    );
    let line = LogLine {
        level: LogLevel::Info,
        target: "wispd".to_owned(),
        message: "still here".to_owned(),
    };
    server.events.publish(Event::Log(line.clone()));
    assert_eq!(next(&mut updates).await, Update::Log(line));

    drop(commands);
    timeout(WAIT, client).await.unwrap().unwrap();
    let _ = server.stop.send(());
}

#[tokio::test]
async fn reports_a_missing_daemon_and_recovers_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = unique_endpoint();
    let (sink, mut updates) = channel_sink();
    let (commands, receiver) = unbounded_channel();
    let mut options = options(endpoint.clone(), &dir);
    options.retry_interval = Duration::from_secs(60);
    let client = tokio::spawn(ipc::run(options, receiver, sink));

    assert_eq!(next_connection(&mut updates).await, Connection::Connecting);
    match next_connection(&mut updates).await {
        Connection::Offline(offline) => assert_eq!(offline.reason, OfflineReason::NotRunning),
        other => panic!("expected offline, got {other:?}"),
    }

    commands.send(Command::Engine(EngineAction::Stop)).unwrap();
    assert!(matches!(
        next(&mut updates).await,
        Update::ActionFailed {
            action: EngineAction::Stop,
            ..
        },
    ));

    let geometry = WindowGeometry {
        x: 1,
        y: 2,
        width: 1200,
        height: 800,
    };
    let (done, saved) = sync_channel(1);
    commands
        .send(Command::SaveWindow { geometry, done })
        .unwrap();
    tokio::task::spawn_blocking(move || saved.recv_timeout(WAIT))
        .await
        .unwrap()
        .unwrap();
    let saved = Config::load(&dir.path().join("config.toml"))
        .unwrap()
        .config;
    assert_eq!(saved.ui.window, Some(geometry));

    let server = serve(&endpoint).await;
    commands.send(Command::Reconnect).unwrap();
    assert_eq!(next_connection(&mut updates).await, Connection::Connecting);
    assert_eq!(
        next_connection(&mut updates).await.engine(),
        Some(&EngineState::Stopped),
    );

    drop(commands);
    timeout(WAIT, client).await.unwrap().unwrap();
    let _ = server.stop.send(());
    timeout(WAIT, server.task).await.unwrap().unwrap();
}

/// GH-53: the Settings page reads wispd's config on connect and saves through `set_config`.
#[tokio::test]
async fn settings_are_read_on_connect_and_saved_over_ipc() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = unique_endpoint();
    let server = serve(&endpoint).await;
    server.daemon.config.lock().unwrap().resources.cpus = Some(3.0);
    let (sink, mut updates) = channel_sink();
    let (commands, receiver) = unbounded_channel();
    let client = tokio::spawn(ipc::run(options(endpoint, &dir), receiver, sink));
    assert_eq!(next_connection(&mut updates).await, Connection::Connecting);
    let read = match next(&mut updates).await {
        Update::Config(config) => *config,
        other => panic!("expected the config before going online, got {other:?}"),
    };
    assert_eq!(read.resources.cpus, Some(3.0));
    next_connection(&mut updates).await;

    // Another client opted out and changed the idle timeout while this GUI was open.
    let idle = Duration::from_secs(25 * 60);
    server.daemon.config.lock().unwrap().engine.idle_timeout = idle;
    server.daemon.config.lock().unwrap().general.telemetry = false;
    let mut edited = read.clone();
    edited.engine.lazy_start = false;
    commands
        .send(Command::ApplyConfig(Box::new(ConfigChange {
            base: Some(read.clone()),
            edited,
        })))
        .unwrap();
    let mut expected = read.clone();
    expected.engine.lazy_start = false;
    expected.engine.idle_timeout = idle;
    expected.general.telemetry = false;
    loop {
        if let Update::Settings(update) = next(&mut updates).await {
            assert_eq!(update, SettingsUpdate::Applied(Box::new(expected.clone())));
            break;
        }
    }
    assert_eq!(
        *server.daemon.config.lock().unwrap(),
        expected,
        "GH-193: a change from another client survives",
    );

    commands.send(Command::ResetSettings).unwrap();
    let reset = loop {
        if let Update::Config(reset) = next(&mut updates).await {
            assert!(reset.engine.lazy_start);
            assert!(!reset.general.telemetry);
            break *reset;
        }
    };
    commands
        .send(Command::ApplyConfig(Box::new(ConfigChange {
            base: Some(reset),
            edited: Config::default(),
        })))
        .unwrap();
    loop {
        if let Update::Settings(update) = next(&mut updates).await {
            assert_eq!(update, SettingsUpdate::Applied(Box::default()));
            break;
        }
    }
    assert!(server.daemon.config.lock().unwrap().general.telemetry);

    let _ = server.stop.send(());
    timeout(WAIT, server.task).await.unwrap().unwrap();
    next_connection(&mut updates).await;
    commands.send(Command::ApplyConfig(Box::default())).unwrap();
    loop {
        if let Update::Settings(update) = next(&mut updates).await {
            assert!(
                matches!(update, SettingsUpdate::Rejected(message) if message.contains("not running")),
            );
            break;
        }
    }
    drop(commands);
    timeout(WAIT, client).await.unwrap().unwrap();
}
