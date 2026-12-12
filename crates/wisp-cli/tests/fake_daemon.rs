#![allow(clippy::unwrap_used)]

use std::{
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Duration, timeout},
};
use wisp_cli::{
    engine::{self, EngineAction},
    output::Painter,
    session::Session,
    status::{self, DaemonStatus},
};
use wisp_core::{Config, EngineState, ErrorCode, Paths};
use wisp_ipc::{
    Endpoint, EngineVersions, ErrorPayload, Event, EventBus, Handler, Instance, Method, PeerInfo,
    ProtocolVersion, Reply, Server, VersionInfo,
};
use wisp_platform::wsl::DistroName;

fn unique_name() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!(
        "wisp-test-cli-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    )
}

struct FakeDaemon {
    state: Mutex<EngineState>,
    config: Mutex<Config>,
    events: EventBus,
    calls: Mutex<Vec<&'static str>>,
}

struct Shared(Arc<FakeDaemon>);

impl Handler for Shared {
    async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
        let daemon = &self.0;
        daemon.calls.lock().unwrap().push(method.name());
        let set = |state: EngineState| {
            *daemon.state.lock().unwrap() = state.clone();
            daemon.events.publish(Event::EngineState(state));
        };
        match method {
            Method::GetState => Ok(Reply::State(daemon.state.lock().unwrap().clone())),
            Method::GetConfig => Ok(Reply::Config(Box::new(
                daemon.config.lock().unwrap().clone(),
            ))),
            Method::SetConfig(config) | Method::SetConfigWithTelemetry(config) => {
                *daemon.config.lock().unwrap() = *config;
                Ok(Reply::Ok)
            }
            Method::GetVersion => Ok(Reply::Version(VersionInfo::current())),
            Method::GetEngineVersions => Ok(Reply::EngineVersions(
                (*daemon.state.lock().unwrap() == EngineState::Running).then(|| EngineVersions {
                    transport: Some("hvsocket".to_owned()),
                    agent: "0.1.0".to_owned(),
                    dockerd: Some("29.1.3".to_owned()),
                    containerd: Some("v2.2.1".to_owned()),
                }),
            )),
            Method::StartEngine => {
                set(EngineState::Starting);
                set(EngineState::Running);
                Ok(Reply::Ok)
            }
            Method::StopEngine => {
                set(EngineState::Stopping);
                set(EngineState::Stopped);
                Ok(Reply::Ok)
            }
            other => Err(ErrorPayload::new(
                ErrorCode::NotImplemented,
                format!("`{}` is not implemented", other.name()),
            )),
        }
    }
}

struct Running {
    name: String,
    daemon: Arc<FakeDaemon>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Running {
    async fn stop(self) {
        let _ = self.stop.send(());
        self.task.await.unwrap();
    }
}

async fn serve() -> Running {
    serve_as(None).await
}

/// `version` makes the fake answer like an older wispd.
async fn serve_as(version: Option<ProtocolVersion>) -> Running {
    let name = unique_name();
    let endpoint = Endpoint::named(&name).unwrap();
    let Instance::Primary(listener) = wisp_ipc::acquire(&endpoint, PeerInfo::new("test"))
        .await
        .unwrap()
    else {
        panic!("the test endpoint is already in use");
    };
    let events = EventBus::new();
    let daemon = Arc::new(FakeDaemon {
        state: Mutex::new(EngineState::Stopped),
        config: Mutex::new(Config::default()),
        events: events.clone(),
        calls: Mutex::default(),
    });
    let (stop, stopped) = oneshot::channel();
    let mut server = Server::new(listener, Shared(daemon.clone()), events);
    if let Some(version) = version {
        server = server.with_protocol_version(version);
    }
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));
    Running {
        name,
        daemon,
        stop,
        task,
    }
}

fn session(name: &str, home: &std::path::Path) -> Session {
    Session {
        endpoint: Endpoint::named(name).unwrap(),
        endpoint_name: Some(name.to_owned()),
        docker_pipe: format!("{name}-docker"),
        distro: DistroName::new("wisp-test-cli-unused").unwrap(),
        paths: Paths::under(home.to_path_buf(), home.to_path_buf()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_reads_state_and_settings_from_wispd() {
    let daemon = serve().await;
    let home = tempfile::tempdir().unwrap();
    let report = status::gather(&session(&daemon.name, home.path())).await;
    assert!(
        matches!(report.daemon, DaemonStatus::Running { .. }),
        "{report:?}",
    );
    assert_eq!(report.engine, Some(EngineState::Stopped));
    assert_eq!(report.docker, None);
    let settings = report.settings.unwrap();
    assert!(settings.lazy_start);
    assert_eq!(settings.idle_timeout, "5m");
    daemon.stop().await;
}

/// GH-83: a Docker API request would count as engine use, so a status bar that runs `wisp status`
/// more often than `idle_timeout` would keep the engine running for good.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_of_a_running_engine_sends_no_docker_api_request() {
    let daemon = serve().await;
    *daemon.daemon.state.lock().unwrap() = EngineState::Running;
    let home = tempfile::tempdir().unwrap();
    let session = session(&daemon.name, home.path());
    let mut pipe = wisp_ipc::docker_pipe::DockerPipeListener::bind(&session.docker_pipe).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = tokio::spawn({
        let requests = requests.clone();
        async move {
            while pipe.accept().await.is_ok() {
                requests.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let report = status::gather(&session).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    counter.abort();
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "status must not use the Docker API",
    );
    assert_eq!(report.docker_error, None);
    assert_eq!(report.active_transport.as_deref(), Some("hvsocket"));
    let docker = report.docker.unwrap();
    assert_eq!(docker.version, "29.1.3");
    assert_eq!(docker.containerd.as_deref(), Some("v2.2.1"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_without_wispd_says_so() {
    let home = tempfile::tempdir().unwrap();
    let report = status::gather(&session(&unique_name(), home.path())).await;
    assert_eq!(report.daemon, DaemonStatus::NotRunning);
    assert_eq!(report.engine, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_and_stop_drive_the_engine_over_ipc() {
    let daemon = serve().await;
    let home = tempfile::tempdir().unwrap();
    let session = session(&daemon.name, home.path());
    engine::run(&session, EngineAction::Start).await.unwrap();
    assert_eq!(*daemon.daemon.state.lock().unwrap(), EngineState::Running);
    engine::run(&session, EngineAction::Start).await.unwrap();
    engine::run(&session, EngineAction::Stop).await.unwrap();
    assert_eq!(*daemon.daemon.state.lock().unwrap(), EngineState::Stopped);
    let calls = daemon.daemon.calls.lock().unwrap().clone();
    assert_eq!(
        calls.iter().filter(|c| **c == "start_engine").count(),
        1,
        "a running engine is not started again: {calls:?}",
    );
    assert!(calls.contains(&"stop_engine"));
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_set_goes_through_wispd_when_it_runs() {
    let daemon = serve().await;
    let home = tempfile::tempdir().unwrap();
    let session = session(&daemon.name, home.path());
    wisp_cli::config::run_set(&session, "general.telemetry", "false")
        .await
        .unwrap();
    assert!(!daemon.daemon.config.lock().unwrap().general.telemetry);
    assert!(
        daemon
            .daemon
            .calls
            .lock()
            .unwrap()
            .contains(&"set_config_with_telemetry"),
    );
    wisp_cli::config::run_set(&session, "resources.memory_max", "3GiB")
        .await
        .unwrap();
    assert_eq!(
        daemon.daemon.config.lock().unwrap().resources.memory_max,
        Some(wisp_core::ByteSize::gib(3).into()),
    );
    assert!(
        !session.paths.config_file().exists(),
        "wispd owns the file while it runs",
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_set_writes_the_file_without_wispd() {
    let home = tempfile::tempdir().unwrap();
    let session = session(&unique_name(), home.path());
    wisp_cli::config::run_set(&session, "general.telemetry", "false")
        .await
        .unwrap();
    wisp_cli::config::run_set(&session, "engine.idle_timeout", "10m")
        .await
        .unwrap();
    let loaded = Config::load(&session.paths.config_file()).unwrap();
    assert!(!loaded.config.general.telemetry);
    assert_eq!(
        loaded.config.engine.idle_timeout,
        std::time::Duration::from_secs(600),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_binary_prints_status_json_and_exits_cleanly() {
    let daemon = serve().await;
    let home = tempfile::tempdir().unwrap();
    let name = daemon.name.clone();
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_wisp"))
            .args(["status", "--json"])
            .env("WISP_IPC_ENDPOINT", &name)
            .env("WISP_DOCKER_PIPE", format!("{name}-docker"))
            .env("WISP_HOME", home.path())
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["daemon"]["status"], "running");
    assert_eq!(json["engine"]["status"], "stopped");
    assert_eq!(json["settings"]["transport"], "auto");
    daemon.stop().await;
}

/// GH-195: without wispd, on an empty WISP_HOME.
#[test]
fn the_binary_reads_sets_and_clears_an_optional_cpu_limit() {
    let home = tempfile::tempdir().unwrap();
    let name = unique_name();
    let wisp = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_wisp"))
            .args([
                "--endpoint",
                &name,
                "--docker-pipe",
                &format!("{name}-docker"),
            ])
            .args(args)
            .env("WISP_HOME", home.path())
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    };
    let stdout =
        |output: &std::process::Output| String::from_utf8_lossy(&output.stdout).into_owned();
    let config_file = home.path().join("config").join("config.toml");

    let unset = wisp(&["config", "get", "resources.cpus"]);
    assert!(unset.status.success(), "{unset:?}");
    assert_eq!(stdout(&unset), "null\n");

    let limited = wisp(&["config", "set", "resources.cpus", "2"]);
    assert!(limited.status.success(), "{limited:?}");
    assert_eq!(stdout(&limited), "resources.cpus = 2.0\n");
    assert!(fs_text(&config_file).contains("cpus = 2"));

    let cleared = wisp(&["config", "set", "resources.cpus", "null"]);
    assert!(cleared.status.success(), "{cleared:?}");
    assert_eq!(stdout(&cleared), "resources.cpus = null\n");
    assert!(!fs_text(&config_file).contains("cpus"));
    let unset = wisp(&["config", "get", "resources.cpus"]);
    assert!(unset.status.success(), "{unset:?}");
    assert_eq!(stdout(&unset), "null\n");

    let before = fs_text(&config_file);
    let unknown = wisp(&["config", "set", "resources.cpu", "2"]);
    assert!(!unknown.status.success(), "{unknown:?}");
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("unknown setting `resources.cpu`"),
        "{unknown:?}",
    );
    assert_eq!(fs_text(&config_file), before, "nothing is written");
}

fn fs_text(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn the_binary_reports_a_missing_daemon_on_stop() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_wisp"))
        .arg("stop")
        .env("WISP_IPC_ENDPOINT", unique_name())
        .env("WISP_HOME", home.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "wispd is not running, so the engine is stopped.\n",
    );
}

fn watch(
    session: Session,
) -> (
    JoinHandle<anyhow::Result<()>>,
    mpsc::UnboundedReceiver<String>,
) {
    let (frames, received) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        status::watch_into(&session, Painter::plain(), move |text| {
            let _ = frames.send(text);
        })
        .await
    });
    (task, received)
}

/// Publishes samples until the watch has subscribed and drawn one, then drops frames still on
/// their way, so the next frame is drawn from a sample published after this returns.
async fn first_frame(daemon: &Running, frames: &mut mpsc::UnboundedReceiver<String>) -> String {
    let frame = timeout(Duration::from_secs(10), async {
        loop {
            daemon.daemon.events.publish(Event::Metrics(Box::default()));
            if let Ok(Some(frame)) = timeout(Duration::from_millis(100), frames.recv()).await {
                return frame;
            }
        }
    })
    .await
    .unwrap();
    while let Ok(Some(_)) = timeout(Duration::from_millis(300), frames.recv()).await {}
    frame
}

/// TC-2 of GH-96.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_watch_drops_the_docker_rows_once_the_engine_stops() {
    let daemon = serve().await;
    *daemon.daemon.state.lock().unwrap() = EngineState::Running;
    let home = tempfile::tempdir().unwrap();
    let (task, mut frames) = watch(session(&daemon.name, home.path()));
    let running = first_frame(&daemon, &mut frames).await;
    assert!(running.contains("docker     29.1.3"), "{running}");
    assert!(running.contains("engine     running"), "{running}");

    *daemon.daemon.state.lock().unwrap() = EngineState::Stopped;
    daemon.daemon.events.publish(Event::Metrics(Box::default()));
    let stopped = timeout(Duration::from_secs(10), frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(stopped.contains("engine     stopped"), "{stopped}");
    assert!(!stopped.contains("29.1.3"), "stale docker row: {stopped}");
    let calls = daemon.daemon.calls.lock().unwrap().clone();
    assert!(
        !calls.contains(&"get_stats"),
        "the watch shows live use, not get_stats: {calls:?}",
    );
    task.abort();
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_watch_against_a_wispd_without_metrics_shows_the_status_first() {
    let daemon = serve_as(Some(ProtocolVersion { major: 1, minor: 2 })).await;
    let home = tempfile::tempdir().unwrap();
    let (task, mut frames) = watch(session(&daemon.name, home.path()));
    let error = timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(
        error.to_string().contains("does not publish metrics"),
        "{error}",
    );
    let shown = frames.recv().await.unwrap();
    assert!(shown.contains("protocol 1.2"), "{shown}");
    assert!(shown.contains("engine     stopped"), "{shown}");
    daemon.stop().await;
}
