//! GH-36 and GH-37 end to end: the first Docker API request starts a stopped engine, an unused
//! engine stops after `engine.idle_timeout`, and what must keep it running does.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

#[path = "support/daemon.rs"]
mod daemon;
#[path = "../../../tests/integration/offline.rs"]
mod offline;

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use daemon::{TestDaemon, cli_dist, wait_with_input};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::ClientOptions,
};
use wisp_core::EngineState;
use wisp_ipc::{Client, Endpoint, Event, PeerInfo, Topic};
use wisp_platform::wsl::KillOnCloseJob;

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
/// Copy wispd's log files here at the end, for the start-time breakdown.
const KEEP_LOGS_ENV: &str = "WISP_TEST_KEEP_LOGS";
const IDLE: Duration = Duration::from_secs(15);
/// The poll interval for a 15 s timeout is 3 s; one more poll for the final container check.
const IDLE_SLACK: Duration = Duration::from_secs(8);

struct KeepLogs(PathBuf);

impl Drop for KeepLogs {
    fn drop(&mut self) {
        if let Some(keep) = std::env::var_os(KEEP_LOGS_ENV) {
            let _ = std::fs::create_dir_all(&keep);
            for entry in std::fs::read_dir(&self.0).into_iter().flatten().flatten() {
                let _ = std::fs::copy(entry.path(), Path::new(&keep).join(entry.file_name()));
            }
        }
    }
}

struct Docker {
    exe: PathBuf,
    host: String,
    config: tempfile::TempDir,
}

impl Docker {
    fn new(pipe: &str) -> Self {
        let dist = cli_dist(
            std::env::consts::ARCH,
            std::env::var_os("WISP_TEST_DIST").map(PathBuf::from),
        );
        Self {
            exe: dist.join("bin/docker.exe"),
            host: format!("npipe:////./pipe/{pipe}"),
            config: tempfile::tempdir().unwrap(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args(args)
            .env("DOCKER_HOST", &self.host)
            .env("DOCKER_CONFIG", self.config.path())
            .env_remove("DOCKER_CONTEXT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        self.run_with_input(args, None)
    }

    fn run_with_input(&self, args: &[&str], input: Option<&[u8]>) -> String {
        let mut command = self.command(args);
        if input.is_some() {
            command.stdin(Stdio::piped());
        }
        let output = wait_with_input(command, input, Duration::from_secs(120)).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "docker {args:?} failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        stdout
    }

    fn timed(&self, args: &[&str]) -> Duration {
        let started = Instant::now();
        self.run(args);
        started.elapsed()
    }
}

async fn connect(endpoint: &Endpoint) -> Client {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match Client::connect(endpoint, PeerInfo::new("test")).await {
            Ok(client) => return client,
            Err(e) => assert!(Instant::now() < deadline, "wispd did not come up: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

type StateLog = Arc<Mutex<Vec<(Instant, EngineState)>>>;

async fn record_states(client: &Client) -> StateLog {
    let mut events = client.subscribe(Topic::EngineState).await.unwrap();
    let log: StateLog = Arc::default();
    tokio::spawn({
        let log = log.clone();
        async move {
            while let Some(Event::EngineState(state)) = events.recv().await {
                log.lock().unwrap().push((Instant::now(), state));
            }
        }
    });
    log
}

fn count(log: &StateLog, state: &EngineState, after: Instant) -> usize {
    log.lock()
        .unwrap()
        .iter()
        .filter(|(at, s)| s == state && *at >= after)
        .count()
}

async fn wait_for_state(client: &Client, state: &EngineState, limit: Duration) -> Instant {
    let deadline = Instant::now() + limit;
    loop {
        if client.get_state().await.unwrap() == *state {
            return Instant::now();
        }
        assert!(
            Instant::now() < deadline,
            "the engine did not reach {state} within {limit:?}",
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Asserts the engine stays running for `period`.
async fn stays_running(client: &Client, period: Duration, why: &str) {
    let until = Instant::now() + period;
    while Instant::now() < until {
        assert_eq!(
            client.get_state().await.unwrap(),
            EngineState::Running,
            "{why}",
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn ping_status(pipe: &str, method: &str) -> String {
    let mut client = ClientOptions::new()
        .open(format!(r"\\.\pipe\{pipe}"))
        .unwrap();
    client
        .write_all(format!("{method} /_ping HTTP/1.1\r\nHost: docker\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut status = String::new();
    BufReader::new(&mut client)
        .read_line(&mut status)
        .await
        .unwrap();
    status.trim().to_owned()
}

async fn wait_for_pipe(pipe: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while ClientOptions::new()
        .open(format!(r"\\.\pipe\{pipe}"))
        .is_err()
    {
        assert!(Instant::now() < deadline, "the Docker pipe did not appear");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn vmmem_working_set() -> Option<u64> {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-Process vmmemWSL -ErrorAction SilentlyContinue | Measure-Object WorkingSet64 -Sum).Sum",
        ])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

fn distro_memory(distro: &str) -> Option<u64> {
    let output = Command::new("wsl.exe")
        .args([
            "-d",
            distro,
            "--exec",
            "/bin/cat",
            "/sys/fs/cgroup/wisp/memory.current",
        ])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

fn mib(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "n/a".to_owned(), |b| format!("{} MiB", b >> 20))
}

fn blocking<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

fn idle_settings(offline: bool) -> String {
    let mut settings = format!(
        "[engine]\nidle_timeout = \"{}s\"\n[resources]\nmemory_max = \"2GiB\"\n\
         [general]\ntelemetry = false\n[ui]\ntray = false\n[updates]\ncheck = false\n\
         [docker]\nmanage_context = false\nforward_udp = false\ninject_host_docker_internal = false\n",
        IDLE.as_secs(),
    );
    if offline {
        settings.push_str("[docker.daemon]\nhost-gateway-ip = \"192.0.2.1\"\n");
    }
    settings
}

#[test]
fn idle_fixture_uses_private_endpoints_and_pins_only_the_offline_gateway() {
    for offline in [true, false] {
        let settings =
            wisp_core::Config::parse(&idle_settings(offline), Path::new("config.toml")).unwrap();
        assert!(settings.unknown_keys.is_empty());
        let config = settings.config;
        assert_eq!(config.engine.idle_timeout, IDLE);
        assert!(config.engine.lazy_start);
        assert!(!config.engine.start_at_login);
        assert!(!config.docker.manage_context);
        assert!(!config.docker.serve_default_pipe);
        assert!(!config.docker.forward_udp);
        assert!(!config.general.telemetry);
        assert!(!config.ui.tray);
        assert!(!config.updates.check);
        assert_eq!(config.docker.daemon.has_host_gateway(), offline);
        if offline {
            assert_eq!(config.docker.daemon.extra["host-gateway-ip"], "192.0.2.1");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL 2, a distro tarball, docker.exe and a pinned offline rootfs or network access"]
async fn lazy_start_and_idle_shutdown() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let rootfs = offline::rootfs();
    let tarball = PathBuf::from(tarball);
    let tarball = if daemon::use_private_network(rootfs.is_some(), false) {
        let isolated = home.path().join("isolated.tar.gz");
        offline::isolate(&tarball, &isolated);
        isolated
    } else {
        tarball
    };
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/config.toml"),
        idle_settings(rootfs.is_some()),
    )
    .unwrap();
    let suffix = format!(
        "{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos(),
    );
    let name = format!("wisp-test-idle-ipc-{suffix}");
    let pipe = format!("wisp-test-idle-{suffix}");
    let distro = format!("wisp-test-idle-{suffix}");
    let endpoint = Endpoint::named(&name).unwrap();
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_wispd"));
    daemon
        .args(["--endpoint", &name])
        .env_remove("WISP_AUTOSTART_NAME")
        .env_remove("WISP_FAST_EGRESS")
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .env("WISP_DOCKER_PIPE", &pipe)
        .env("WISP_LOG", "info,wisp_agent=info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let _logs = KeepLogs(home.path().join("data/logs"));
    let guard = TestDaemon::start(daemon, distro.clone()).await;
    let client = connect(&endpoint).await;
    let states = record_states(&client).await;
    wait_for_pipe(&pipe).await;
    let docker = Docker::new(&pipe);
    let docker = &docker;

    let install = blocking(|| docker.timed(&["ps"]));
    eprintln!("[lazy] install + first start, docker ps: {install:?}");
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
    if let Some(bytes) = rootfs {
        blocking(|| docker.run_with_input(&["import", "-", "alpine:latest"], Some(&bytes)));
    } else {
        blocking(|| docker.run(&["pull", "alpine"]));
    }

    let mut warm = Vec::new();
    for _ in 0..3 {
        client.stop_engine().await.unwrap();
        warm.push(blocking(|| docker.timed(&["ps"])));
    }
    eprintln!("[lazy] distro stopped, VM up, docker ps: {warm:?}");
    warm.sort_unstable();
    assert!(
        warm[1] <= Duration::from_secs(3),
        "ADR-009 warm median: {warm:?}",
    );

    client.stop_engine().await.unwrap();
    let burst = Instant::now();
    blocking(|| {
        std::thread::scope(|scope| {
            for _ in 0..20 {
                scope.spawn(|| docker.run(&["ps"]));
            }
        });
    });
    let quiet = Instant::now();
    eprintln!(
        "[lazy] 20 parallel docker ps from stopped: all succeeded after {:?}",
        burst.elapsed(),
    );
    assert_eq!(
        count(&states, &EngineState::Starting, burst),
        1,
        "only one start for 20 clients",
    );

    let pinger = tokio::spawn({
        let pipe = pipe.clone();
        async move {
            let mut statuses = Vec::new();
            for i in 0..30 {
                let method = if i % 2 == 0 { "GET" } else { "HEAD" };
                let status =
                    tokio::time::timeout(Duration::from_secs(5), ping_status(&pipe, method))
                        .await
                        .expect("Docker ping timed out");
                statuses.push(status);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            statuses
        }
    });
    let running_ws = blocking(vmmem_working_set);
    let running_distro = blocking(|| distro_memory(&distro));
    let stopped = wait_for_state(&client, &EngineState::Stopped, IDLE + IDLE_SLACK).await;
    let idle_after = stopped - quiet;
    eprintln!("[idle] stopped {idle_after:?} after the last request, with a ping every second");
    assert!(
        idle_after >= IDLE - Duration::from_secs(1),
        "{idle_after:?}",
    );
    tokio::time::sleep(Duration::from_secs(5)).await;
    let stopped_ws = blocking(vmmem_working_set);
    eprintln!(
        "[memory] vmmemWSL running {} -> stopped {}; /wisp cgroup while running {}",
        mib(running_ws),
        mib(stopped_ws),
        mib(running_distro),
    );
    let statuses = pinger.await.unwrap();
    assert!(
        statuses.iter().all(|s| s == "HTTP/1.1 200 OK"),
        "pings are answered before and after the stop: {statuses:?}",
    );
    assert_eq!(
        client.get_state().await.unwrap(),
        EngineState::Stopped,
        "pings did not start the engine again",
    );
    assert_eq!(
        count(&states, &EngineState::Starting, quiet),
        0,
        "GET and HEAD pings must stay passive across an idle stop",
    );

    let restart = blocking(|| docker.timed(&["ps"]));
    eprintln!("[lazy] docker ps after the idle stop: {restart:?}");

    let container = format!("wisp-test-idle-sleep-{suffix}");
    blocking(|| docker.run(&["run", "-d", "--name", &container, "alpine", "sleep", "25"]));
    stays_running(&client, Duration::from_secs(22), "a container runs").await;
    let exited = Instant::now() + Duration::from_secs(3);
    let stopped = wait_for_state(&client, &EngineState::Stopped, IDLE * 2 + IDLE_SLACK).await;
    eprintln!(
        "[idle] stopped about {:?} after the container exited",
        stopped.saturating_duration_since(exited),
    );
    assert!(stopped >= exited + IDLE - Duration::from_secs(3));

    let follow = format!("wisp-test-idle-logs-{suffix}");
    blocking(|| {
        docker.run(&[
            "run",
            "-d",
            "--name",
            &follow,
            "alpine",
            "sh",
            "-c",
            "while :; do echo tick; sleep 1; done",
        ])
    });
    let (mut logs, logs_job) =
        KillOnCloseJob::spawn(docker.command(&["logs", "-f", &follow])).unwrap();
    let (mut events, events_job) = KillOnCloseJob::spawn(docker.command(&["events"])).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(logs.try_wait().unwrap().is_none());
    assert!(events.try_wait().unwrap().is_none());
    blocking(|| docker.run(&["rm", "-f", &follow]));
    let deadline = Instant::now() + IDLE;
    while logs.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "docker logs did not close");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(logs_job);
    let ended = Instant::now();
    let stopped = wait_for_state(&client, &EngineState::Stopped, IDLE + IDLE_SLACK).await;
    eprintln!(
        "[idle] stopped {:?} after docker logs ended with a passive event subscriber",
        stopped - ended,
    );
    drop(events_job);
    let _ = events.wait();

    let flaky = format!("wisp-test-idle-restarting-{suffix}");
    blocking(|| {
        docker.run(&[
            "run",
            "-d",
            "--restart",
            "always",
            "--name",
            &flaky,
            "alpine",
            "sh",
            "-c",
            "sleep 1; exit 1",
        ])
    });
    stays_running(
        &client,
        IDLE + IDLE_SLACK,
        "a restarting container keeps the engine running",
    )
    .await;
    let status = blocking(|| docker.run(&["inspect", "--format", "{{.State.Status}}", &flaky]));
    eprintln!("[idle] restart-policy container is {}", status.trim());
    let memo =
        std::fs::read_to_string(home.path().join("data/state/engine.json")).unwrap_or_default();
    eprintln!("[idle] engine memo: {memo}");
    blocking(|| docker.run(&["rm", "-f", &flaky]));
    assert!(
        !states
            .lock()
            .unwrap()
            .iter()
            .any(|(_, s)| matches!(s, EngineState::Failed { .. })),
        "{:?}",
        states.lock().unwrap(),
    );

    client.stop_engine().await.unwrap();
    guard.shutdown(&client).await;
}
