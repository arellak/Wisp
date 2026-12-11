//! GH-41 end to end in a disposable distro: metrics only while someone subscribes, numbers
//! that match `docker stats`, and what the collection costs wispd.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use wisp_core::metrics::{ContainerUsage, MetricsSample};
use wisp_ipc::{Client, Endpoint, Event, PeerInfo, Subscription, Topic};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const CLI_ENV: &str = "WISP_TEST_CLI";
const CONFIG: &str = "[resources]\nmemory_max = \"2GiB\"\n";
const MIB: f64 = (1u64 << 20) as f64;
const WINDOW: Duration = Duration::from_secs(60);

struct Guard {
    child: Child,
    distro: String,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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

    fn run(&self, args: &[&str]) -> String {
        let output = Command::new(&self.exe)
            .args(args)
            .env("DOCKER_HOST", &self.host)
            .env("DOCKER_CONFIG", self.config.path())
            .env_remove("DOCKER_CONTEXT")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        assert!(
            output.status.success(),
            "docker {args:?} failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        stdout
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DockerStat {
    #[serde(rename = "ID")]
    id: String,
    name: String,
    #[serde(rename = "CPUPerc")]
    cpu_perc: String,
    mem_usage: String,
    #[serde(rename = "PIDs")]
    pids: String,
    #[serde(rename = "NetIO")]
    net_io: String,
    #[serde(rename = "BlockIO")]
    block_io: String,
}

/// `12.5MiB`, `1.2GiB`, `648B`, `1.3kB`, `2MB` as docker prints them.
fn docker_bytes(text: &str) -> f64 {
    let text = text.trim();
    let split = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let factor = match unit {
        "B" => 1.0,
        "kB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "KiB" => 1024.0,
        "MiB" => MIB,
        "GiB" => MIB * 1024.0,
        other => panic!("unknown unit {other:?} in {text:?}"),
    };
    number.parse::<f64>().unwrap() * factor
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

async fn next_sample(samples: &mut Subscription) -> MetricsSample {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), samples.recv())
            .await
            .expect("a metrics sample within 10 s")
            .expect("the subscription stays open");
        if let Event::Metrics(sample) = event {
            return *sample;
        }
    }
}

fn cpu_time(pid: u32) -> Duration {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            &format!("(Get-Process -Id {pid}).TotalProcessorTime.TotalMilliseconds"),
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    Duration::from_secs_f64(text.trim().replace(',', ".").parse::<f64>().unwrap() / 1000.0)
}

fn sample_lines(logs: &Path) -> usize {
    std::fs::read_dir(logs)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default())
        .map(|log| log.lines().filter(|l| l.contains("metrics sample")).count())
        .sum()
}

/// The `elapsed_us` of every log line with `message`, sorted.
fn elapsed_us(logs: &Path, message: &str) -> Vec<u64> {
    let mut elapsed: Vec<u64> = std::fs::read_dir(logs)
        .unwrap()
        .flat_map(|entry| {
            let log = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
            log.lines()
                .filter(|l| l.contains(message))
                .filter_map(|l| {
                    let (_, rest) = l.split_once("elapsed_us=")?;
                    rest.split_whitespace().next()?.parse().ok()
                })
                .collect::<Vec<_>>()
        })
        .collect();
    elapsed.sort_unstable();
    elapsed
}

fn find<'a>(sample: &'a MetricsSample, name: &str) -> &'a ContainerUsage {
    sample
        .containers
        .iter()
        .find(|c| c.name.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("{name} is missing from {sample:#?}"))
}

fn blocking<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, dist/bin/docker.exe and network access"]
async fn metrics_match_docker_stats_and_cost_little() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(home.path().join("config/config.toml"), CONFIG).unwrap();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let suffix = format!("{}-{nanos}", std::process::id());
    let name = format!("wisp-test-stats-{suffix}");
    let distro = name.clone();
    let pipe = format!("wisp-test-stats-docker-{suffix}");
    let endpoint = Endpoint::named(&name).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_wispd"))
        .args(["--endpoint", &name])
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO", &distro)
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .env("WISP_DOCKER_PIPE", &pipe)
        .env(
            "WISP_LOG",
            "info,wispd::metrics=trace,wispd::resources=trace",
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let _guard = Guard {
        child,
        distro: distro.clone(),
    };
    let logs = home.path().join("data/logs");
    let client = connect(&endpoint).await;
    client.start_engine().await.unwrap();
    let docker = Docker::new(&pipe);
    blocking(|| docker.run(&["pull", "alpine:3.21"]));
    blocking(|| {
        docker.run(&[
            "run",
            "-d",
            "--name",
            "wisp-test-busy",
            "--cpus",
            "0.5",
            "alpine:3.21",
            "sh",
            "-c",
            "while :; do :; done",
        ])
    });
    blocking(|| {
        docker.run(&[
            "run",
            "-d",
            "--name",
            "wisp-test-mem",
            "-m",
            "256m",
            "--tmpfs",
            "/data:size=200m",
            "alpine:3.21",
            "sh",
            "-c",
            "dd if=/dev/urandom of=/data/blob bs=1M count=100 && \
             wget -q -O /dev/null http://dl-cdn.alpinelinux.org/alpine/v3.21/main/x86_64/APKINDEX.tar.gz; \
             sleep 3600",
        ])
    });
    tokio::time::sleep(Duration::from_secs(10)).await;

    let idle_lines = sample_lines(&logs);
    let idle_before = blocking(|| cpu_time(pid));
    let idle_started = Instant::now();
    tokio::time::sleep(WINDOW).await;
    let idle_cpu = blocking(|| cpu_time(pid)) - idle_before;
    let idle_elapsed = idle_started.elapsed();
    let idle_after = sample_lines(&logs);
    let polls = elapsed_us(&logs, "engine poll");
    eprintln!(
        "no subscriber: wispd used {idle_cpu:?} CPU in {idle_elapsed:?} ({:.3}% of a core), \
         {} metrics samples logged; {} engine polls so far, round trip median {} us, max {} us",
        idle_cpu.as_secs_f64() * 100.0 / idle_elapsed.as_secs_f64(),
        idle_after - idle_lines,
        polls.len(),
        polls.get(polls.len() / 2).copied().unwrap_or(0),
        polls.last().copied().unwrap_or(0),
    );
    assert!(
        !polls.is_empty(),
        "the engine poll runs without subscribers",
    );
    assert_eq!(idle_after, idle_lines, "no samples without a subscriber");
    assert!(client.get_metrics().await.unwrap().is_empty());

    let mut samples = client.subscribe(Topic::Metrics).await.unwrap();
    let first = next_sample(&mut samples).await;
    assert!(first.engine.is_some_and(|e| e.cpu_percent.is_none()));
    let watched_before = blocking(|| cpu_time(pid));
    let watched_started = Instant::now();
    let mut reported = Vec::new();
    let mut ticks = 0;
    while watched_started.elapsed() < WINDOW {
        let sample = next_sample(&mut samples).await;
        if let Some(wispd) = sample.host.wispd {
            reported.push((wispd.cpu_percent.unwrap_or(0.0), wispd.working_set));
        }
        ticks += 1;
    }
    let watched_cpu = blocking(|| cpu_time(pid)) - watched_before;
    let watched_elapsed = watched_started.elapsed();
    let watched_percent = watched_cpu.as_secs_f64() * 100.0 / watched_elapsed.as_secs_f64();
    let self_reported = reported.iter().map(|(cpu, _)| cpu).sum::<f64>() / reported.len() as f64;
    let working_set = reported.iter().map(|(_, ws)| *ws).max().unwrap_or(0);
    eprintln!(
        "one subscriber: {ticks} samples; wispd used {watched_cpu:?} CPU in {watched_elapsed:?} \
         ({watched_percent:.3}% of a core; self-reported mean {self_reported:.3}%), \
         working set up to {:.1} MiB",
        working_set as f64 / MIB,
    );
    assert!(
        watched_percent < 1.0,
        "wispd must stay below 1% of a core with one subscriber",
    );
    let sorted = elapsed_us(&logs, "metrics sample");
    if !sorted.is_empty() {
        eprintln!(
            "time per sample (host probes + agent round trip): median {} us, max {} us",
            sorted[sorted.len() / 2],
            sorted[sorted.len() - 1],
        );
    }

    let stats_json = blocking(|| docker.run(&["stats", "--no-stream", "--format", "{{json .}}"]));
    let ours = next_sample(&mut samples).await;
    let mut checked = 0;
    for line in stats_json.lines() {
        let theirs: DockerStat = serde_json::from_str(line).unwrap();
        let ours = find(&ours, &theirs.name);
        assert!(ours.id.starts_with(&theirs.id));
        let their_cpu: f64 = theirs.cpu_perc.trim_end_matches('%').parse().unwrap();
        let their_mem = docker_bytes(theirs.mem_usage.split('/').next().unwrap());
        let our_cpu = ours.cpu_percent.unwrap();
        let our_mem = ours.memory.used as f64;
        eprintln!(
            "{}: CPU docker {their_cpu:.2}% / wisp {our_cpu:.2}%, memory docker {:.1} MiB / \
             wisp {:.1} MiB, PIDs docker {} / wisp {}, net docker {} / wisp {:?}, block I/O \
             docker {} / wisp {:?}",
            theirs.name,
            their_mem / MIB,
            our_mem / MIB,
            theirs.pids,
            ours.pids,
            theirs.net_io,
            ours.net,
            theirs.block_io,
            ours.block_io,
        );
        assert!(
            (their_cpu - our_cpu).abs() < 10.0,
            "CPU differs by more than 10 points",
        );
        assert!(
            (their_mem - our_mem).abs() < (their_mem * 0.05).max(2.0 * MIB),
            "memory differs by more than 5%",
        );
        assert_eq!(theirs.pids, ours.pids.to_string());
        let their_rx = docker_bytes(theirs.net_io.split('/').next().unwrap());
        let our_rx = ours.net.map_or(0, |n| n.rx_bytes) as f64;
        assert!(
            (their_rx - our_rx).abs() <= (their_rx * 0.05).max(2000.0),
            "received bytes differ",
        );
        checked += 1;
    }
    assert_eq!(checked, 2);
    let busy = find(&ours, "wisp-test-busy");
    assert!(
        (40.0..60.0).contains(&busy.cpu_percent.unwrap()),
        "--cpus 0.5 shows about 50%",
    );
    let mem = find(&ours, "wisp-test-mem");
    assert!(mem.memory.used > 100 << 20);
    assert_eq!(mem.memory.max, Some(256 << 20));

    blocking(|| docker.run(&["restart", "-t", "0", "wisp-test-busy"]));
    let mut after_restart = Vec::new();
    while after_restart.len() < 3 {
        let sample = next_sample(&mut samples).await;
        if let Some(busy) = sample
            .containers
            .iter()
            .find(|c| c.name.as_deref() == Some("wisp-test-busy"))
        {
            after_restart.push(busy.cpu_percent);
        }
    }
    eprintln!("after a restart: busy CPU {after_restart:?}");
    assert!(
        after_restart
            .iter()
            .all(|cpu| cpu.is_none_or(|cpu| (0.0..=100.0).contains(&cpu))),
    );
    assert!(
        after_restart.contains(&None),
        "the first sample of the new cgroup has no rate (GH-96 TC-1)",
    );

    if let Some(cli) = std::env::var_os(CLI_ENV) {
        let output: Output = blocking(|| {
            Command::new(cli)
                .args(["stats", "--no-stream"])
                .env("WISP_IPC_ENDPOINT", &name)
                .env("WISP_HOME", home.path())
                .output()
                .unwrap()
        });
        eprintln!(
            "wisp stats --no-stream:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(output.status.success());
    }

    let history = client.get_metrics().await.unwrap();
    eprintln!("get_metrics: {} samples kept", history.len());
    assert!(history.len() > 20);

    drop(samples);
    tokio::time::sleep(Duration::from_secs(5)).await;
    let stopped = sample_lines(&logs);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(
        sample_lines(&logs),
        stopped,
        "collection stops with the last subscriber",
    );
    blocking(|| docker.run(&["rm", "-f", "wisp-test-busy", "wisp-test-mem"]));
    client.stop_engine().await.unwrap();
}
