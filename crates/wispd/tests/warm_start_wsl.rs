//! GH-36: where the warm start goes. The engine is stopped (VM up, distro terminated), then a
//! `docker ps` starts it; each phase is read from wispd's log, which carries wispd's own lines
//! and the agent's, containerd's and dockerd's forwarded lines.
//!
//! WSL distros share one network namespace, and dockerd writes its firewall rules and
//! `ip_forward` there. The test therefore wraps wisp-agent in `unshare -n`, so the engine and
//! every rule it creates live in a private namespace that vanishes with the distro.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wisp_core::EngineState;
use wisp_ipc::{Client, Endpoint, PeerInfo};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const RUNS_ENV: &str = "WISP_TEST_WARM_RUNS";
/// Appended to config.toml, e.g. `[docker.daemon]\nfirewall-backend = "nftables"`.
const CONFIG_ENV: &str = "WISP_TEST_CONFIG_EXTRA";
const KEEP_LOGS_ENV: &str = "WISP_TEST_KEEP_LOGS";
const AGENT: &str = "/usr/local/bin/wisp-agent";
const SCOPE_AGENT: &str = "set -eu; mv /usr/local/bin/wisp-agent /usr/local/bin/wisp-agent.real; \
    printf '#!/bin/sh\\nexec /usr/bin/unshare -n /usr/local/bin/wisp-agent.real \"$@\"\\n' \
    > /usr/local/bin/wisp-agent; chmod 0755 /usr/local/bin/wisp-agent";

/// Log lines that mark a phase, in start order.
const MARKS: [(&str, &str); 13] = [
    ("lazy start", "a Docker API client is starting the engine"),
    ("handshake", "wisp-agent connected"),
    ("containerd spawn", "started containerd"),
    ("dockerd spawn", "started dockerd"),
    ("dockerd up", "Starting up"),
    ("load start", "Loading containers: start."),
    ("load done", "Loading containers: done."),
    ("api listen", "API listen on"),
    ("agent ready", "engine ready"),
    ("host ready", "the engine is ready"),
    ("transport", "Docker API transport selected"),
    ("running", "engine state state=running"),
    ("first answer", "first Docker API answer"),
];
/// wispd's and the agent's own summaries of each start.
const SUMMARIES: [&str; 3] = [
    "engine started in",
    "first Docker API answer",
    "of engine binaries into the page cache",
];

struct Guard {
    child: Option<Child>,
    distro: String,
    logs: PathBuf,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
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
        let listed = wsl(&["--list", "--quiet"]).output().unwrap();
        let names = wisp_platform::wsl::decode_output(&listed.stdout);
        if wisp_platform::wsl::parse_distro_list(&names).contains(&self.distro) {
            let _ = wsl(&["--unregister", &self.distro])
                .stdout(Stdio::null())
                .status();
            eprintln!("unregistered {}", self.distro);
        }
    }
}

fn wsl(args: &[&str]) -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.args(args).env("WSL_UTF8", "1");
    cmd
}

fn docker_ps(pipe: &str, config: &Path) -> Duration {
    let exe = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist/bin/docker.exe");
    let started = Instant::now();
    let output = Command::new(exe)
        .arg("ps")
        .env("DOCKER_HOST", format!("npipe:////./pipe/{pipe}"))
        .env("DOCKER_CONFIG", config)
        .env_remove("DOCKER_CONTEXT")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "docker ps failed: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    started.elapsed()
}

/// Seconds since midnight UTC, the clock of wispd's log lines.
fn seconds_of_day(time: SystemTime) -> f64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap();
    (since.as_secs() % 86_400) as f64 + f64::from(since.subsec_nanos()) / 1e9
}

fn log_time(line: &str) -> Option<f64> {
    let time = line.split_whitespace().next()?;
    let clock = time.split_once('T')?.1.strip_suffix('Z')?;
    let mut parts = clock.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

/// Milliseconds from `since` to the first line of each mark after it.
fn phases(log: &str, since: f64) -> Vec<Option<u32>> {
    let lines: Vec<(f64, &str)> = log
        .lines()
        .filter_map(|line| Some((log_time(line)?, line)))
        .filter(|(time, _)| *time >= since)
        .collect();
    MARKS
        .iter()
        .map(|(_, needle)| {
            lines
                .iter()
                .find(|(_, line)| line.contains(needle))
                .map(|(time, _)| ((time - since) * 1000.0).round() as u32)
        })
        .collect()
}

fn read_logs(dir: &Path) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        text.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
    }
    text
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL and dist/bin/docker.exe"]
async fn warm_start_phases() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let runs: usize = std::env::var(RUNS_ENV)
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(5);
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/config.toml"),
        format!(
            "[engine]\nidle_timeout = \"0\"\n[resources]\nmemory_max = \"2GiB\"\n{}\n",
            std::env::var(CONFIG_ENV).unwrap_or_default(),
        ),
    )
    .unwrap();
    let suffix = format!(
        "{}-{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos(),
    );
    let distro = format!("wisp-test-warm-{suffix}");
    let pipe = format!("wisp-test-warm-{suffix}");
    let name = format!("wisp-test-warm-ipc-{suffix}");
    let logs = home.path().join("data/logs");
    let mut guard = Guard {
        child: None,
        distro: distro.clone(),
        logs: logs.clone(),
    };

    let install_dir = home.path().join("data/distro");
    std::fs::create_dir_all(&install_dir).unwrap();
    let imported = wsl(&["--import", &distro])
        .arg(&install_dir)
        .arg(&tarball)
        .args(["--version", "2"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(imported.success(), "wsl --import failed");
    let scoped = wsl(&[
        "-d",
        &distro,
        "-u",
        "root",
        "--exec",
        "/bin/sh",
        "-c",
        SCOPE_AGENT,
    ])
    .status()
    .unwrap();
    assert!(scoped.success(), "cannot wrap {AGENT} in unshare -n");
    let terminated = wsl(&["--terminate", &distro]).status().unwrap();
    assert!(terminated.success());

    let endpoint = Endpoint::named(&name).unwrap();
    guard.child = Some(
        Command::new(env!("CARGO_BIN_EXE_wispd"))
            .args(["--endpoint", &name])
            .env("WISP_HOME", home.path())
            .env("WISP_DISTRO", &distro)
            .env("WISP_DISTRO_BUNDLE", &tarball)
            .env("WISP_DOCKER_PIPE", &pipe)
            .env("WISP_LOG", "info,wisp_agent=info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = connect(&endpoint).await;
    let docker_config = tempfile::tempdir().unwrap();

    let first = tokio::task::block_in_place(|| docker_ps(&pipe, docker_config.path()));
    eprintln!("[warm] first start (cold page cache for the distro), docker ps: {first:?}");
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);

    let mut rows = Vec::new();
    for _ in 0..runs {
        client.stop_engine().await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let since = seconds_of_day(SystemTime::now());
        let total = tokio::task::block_in_place(|| docker_ps(&pipe, docker_config.path()));
        rows.push((since, total));
    }
    client.shutdown().await.unwrap();
    if let Some(mut child) = guard.child.take() {
        let _ = child.wait();
    }

    let log = read_logs(&logs);
    let header: Vec<&str> = MARKS.iter().map(|(name, _)| *name).collect();
    eprintln!(
        "[warm] ms after `docker ps` started | {} | docker ps",
        header.join(" | "),
    );
    let mut totals = Vec::new();
    for (since, total) in rows {
        let cells: Vec<String> = phases(&log, since)
            .into_iter()
            .map(|ms| ms.map_or_else(|| "-".to_owned(), |ms| ms.to_string()))
            .collect();
        eprintln!("[warm] | {} | {}", cells.join(" | "), total.as_millis());
        totals.push(total);
    }
    totals.sort();
    for line in log
        .lines()
        .filter(|line| SUMMARIES.iter().any(|summary| line.contains(summary)))
    {
        eprintln!("[warm] {line}");
    }
    eprintln!(
        "[warm] docker ps from a stopped distro: min {:?}, median {:?}, max {:?} (budget 1.5 s, ADR-009)",
        totals[0],
        totals[totals.len() / 2],
        totals[totals.len() - 1],
    );
    assert!(
        !log.contains("engine state state=failed"),
        "the engine failed during the run",
    );
}

#[test]
fn reads_log_times() {
    let line = "2026-12-11T17:50:01.250000Z  INFO wisp_platform::engine::supervisor: engine state state=running";
    assert_eq!(log_time(line), Some(17.0 * 3600.0 + 50.0 * 60.0 + 1.25));
    let log = "2026-12-11T00:00:01.000000Z  INFO x: wisp-agent connected\n\
         2026-12-11T00:00:02.000000Z  INFO x: wisp-agent connected\n\
         2026-12-11T00:00:02.500000Z  INFO x: engine state state=running\n";
    let found = phases(log, 1.5);
    assert_eq!(found[1], Some(500));
    assert_eq!(found[MARKS.len() - 2], Some(1000));
    assert_eq!(found[0], None);
}
