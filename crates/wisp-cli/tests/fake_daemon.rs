#![allow(clippy::unwrap_used)]

use std::{
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use tokio::{sync::oneshot, task::JoinHandle};
use wisp_cli::{
    engine::{self, EngineAction},
    session::Session,
    status::{self, DaemonStatus},
};
use wisp_core::{Config, EngineState, ErrorCode, Paths};
use wisp_ipc::{
    Endpoint, ErrorPayload, Event, EventBus, Handler, Instance, Method, PeerInfo, Reply, Server,
    VersionInfo,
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
            Method::SetConfig(config) => {
                *daemon.config.lock().unwrap() = *config;
                Ok(Reply::Ok)
            }
            Method::GetVersion => Ok(Reply::Version(VersionInfo::current())),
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
    let server = Server::new(listener, Shared(daemon.clone()), events);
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
    wisp_cli::config::run_set(&session, "engine.idle_timeout", "10m")
        .await
        .unwrap();
    let loaded = Config::load(&session.paths.config_file()).unwrap();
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
