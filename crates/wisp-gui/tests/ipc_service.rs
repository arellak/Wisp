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
use wisp_core::{Config, EngineState, ErrorCode, config::WindowGeometry};
use wisp_gui::{
    services::{Command, EngineAction, IpcOptions, Sink, Update, ipc},
    state::{Connection, OfflineReason},
};
use wisp_ipc::{
    Endpoint, ErrorPayload, Event, EventBus, GuiPage, Handler, Instance, LogLevel, LogLine, Method,
    PeerInfo, Reply, Server, ShowGui, VersionInfo,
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
            Method::SetConfig(config) => {
                *self.config.lock().unwrap() = *config;
                Ok(Reply::Ok)
            }
            Method::GetVersion => Ok(Reply::Version(VersionInfo::current())),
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
    let server = Server::new(listener, SharedDaemon(daemon.clone()), events.clone());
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

fn options(endpoint: Endpoint, dir: &tempfile::TempDir) -> IpcOptions {
    IpcOptions {
        endpoint,
        launcher: None,
        config_file: dir.path().join("config.toml"),
        retry_interval: Duration::from_millis(100),
    }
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
