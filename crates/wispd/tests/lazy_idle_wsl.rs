//! GH-36 and GH-37 end to end: the first Docker API request starts a stopped engine, an unused
//! engine stops after `engine.idle_timeout`, and what must keep it running does.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::ClientOptions,
};
use wisp_core::EngineState;
use wisp_ipc::{Client, Endpoint, Event, PeerInfo, Topic};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
/// Copy wispd's log files here at the end, for the start-time breakdown.
const KEEP_LOGS_ENV: &str = "WISP_TEST_KEEP_LOGS";
const IDLE: Duration = Duration::from_secs(15);
/// The poll interval for a 15 s timeout is 3 s; one more poll for the final container check.
const IDLE_SLACK: Duration = Duration::from_secs(8);

struct Guard {
    child: Child,
    distro: String,
    logs: PathBuf,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(keep) = std::env::var_os(KEEP_LOGS_ENV) {
            let _ = std::fs::create_dir_all(&keep);
            for entry in std::fs::read_dir(&self.logs)
                .into_iter()
                .flatten()
                .flatten()
            {
                let _ = std::fs::copy(entry.path(), Path::new(&keep).join(entry.file_name()));
            }
        }
        let listed = Command::new("wsl.exe")
            .args(["--list", "--quiet"])
            .env("WSL_UTF8", "1")
            .output()
            .unwrap();
        let names = wisp_platform::wsl::decode_output(&listed.stdout);
        if wisp_platform::wsl::parse_distro_list(&names).contains(&self.distro) {
            let _ = Command::new("wsl.exe")
                .args(["--unregister", &self.distro])
                .stdout(Stdio::null())
                .status();
            eprintln!("unregistered {}", self.distro);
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
        let dist = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist");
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
        let output = wait(
            self.command(args).spawn().unwrap(),
            Duration::from_secs(300),
        );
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

fn wait(child: Child, limit: Duration) -> Output {
    let id = child.id();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(child.wait_with_output());
    });
    match finished.recv_timeout(limit) {
        Ok(output) => output.unwrap(),
        Err(_) => {
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &id.to_string()])
                .status();
            panic!("a docker command did not finish within {limit:?}");
        }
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

async fn ping_status(pipe: &str) -> String {
    let mut client = ClientOptions::new()
        .open(format!(r"\\.\pipe\{pipe}"))
        .unwrap();
    client
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, dist/bin/docker.exe and network access"]
async fn lazy_start_and_idle_shutdown() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/config.toml"),
        format!(
            "[engine]\nidle_timeout = \"{}s\"\n[resources]\nmemory_max = \"2GiB\"\n",
            IDLE.as_secs(),
        ),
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
    let child = Command::new(env!("CARGO_BIN_EXE_wispd"))
        .args(["--endpoint", &name])
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO", &distro)
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .env("WISP_DOCKER_PIPE", &pipe)
        .env("WISP_LOG", "info,wisp_agent=info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let _guard = Guard {
        child,
        distro: distro.clone(),
        logs: home.path().join("data/logs"),
    };
    let client = connect(&endpoint).await;
    let states = record_states(&client).await;
    wait_for_pipe(&pipe).await;
    let docker = Docker::new(&pipe);
    let docker = &docker;

    let install = blocking(|| docker.timed(&["ps"]));
    eprintln!("[lazy] install + first start, docker ps: {install:?}");
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
    blocking(|| docker.run(&["pull", "alpine"]));

    let mut warm = Vec::new();
    for _ in 0..3 {
        client.stop_engine().await.unwrap();
        warm.push(blocking(|| docker.timed(&["ps"])));
    }
    eprintln!("[lazy] distro stopped, VM up, docker ps: {warm:?}");

    client.stop_engine().await.unwrap();
    let burst = Instant::now();
    let parallel: Vec<_> = (0..20)
        .map(|_| docker.command(&["ps"]).spawn().unwrap())
        .collect();
    let outputs = blocking(|| {
        parallel
            .into_iter()
            .map(|child| wait(child, Duration::from_secs(120)))
            .collect::<Vec<_>>()
    });
    for output in &outputs {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr),
        );
    }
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
            for _ in 0..30 {
                statuses.push(ping_status(&pipe).await);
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
    let mut logs = docker.command(&["logs", "-f", &follow]).spawn().unwrap();
    let mut events = docker.command(&["events"]).spawn().unwrap();
    blocking(|| docker.run(&["rm", "-f", &follow]));
    let _ = blocking(|| logs.wait());
    stays_running(
        &client,
        IDLE + IDLE_SLACK,
        "docker events keeps the engine running",
    )
    .await;
    events.kill().unwrap();
    events.wait().unwrap();
    let ended = Instant::now();
    let stopped = wait_for_state(&client, &EngineState::Stopped, IDLE + IDLE_SLACK).await;
    eprintln!(
        "[idle] stopped {:?} after docker events ended",
        stopped - ended,
    );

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

    client.shutdown().await.unwrap();
}
