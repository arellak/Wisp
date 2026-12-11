//! GH-38 and GH-39 end to end in a disposable distro: live memory and CPU caps, OOM events,
//! and the reclaim after a build.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use wisp_core::{
    ByteSize, Config,
    resources::{EngineStats, OomEvent},
};
use wisp_ipc::{Client, Endpoint, Event, PeerInfo, Topic};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const CONFIG: &str = "[resources]\nmemory_max = \"2GiB\"\n";
const MIB: u64 = 1 << 20;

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
        let config = tempfile::tempdir().unwrap();
        let plugins = config.path().join("cli-plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::copy(
            dist.join("cli-plugins/docker-buildx.exe"),
            plugins.join("docker-buildx.exe"),
        )
        .unwrap();
        Self {
            exe: dist.join("bin/docker.exe"),
            host: format!("npipe:////./pipe/{pipe}"),
            config,
        }
    }

    fn output(&self, args: &[&str]) -> Output {
        let child = Command::new(&self.exe)
            .args(args)
            .env("DOCKER_HOST", &self.host)
            .env("DOCKER_CONFIG", self.config.path())
            .env_remove("DOCKER_CONTEXT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait(child, Duration::from_secs(600))
    }

    fn run(&self, args: &[&str]) -> String {
        let output = self.output(args);
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        assert!(
            output.status.success(),
            "docker {args:?} failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        stdout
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

async fn change_config(client: &Client, change: impl FnOnce(&mut Config)) {
    let mut config = client.get_config().await.unwrap();
    change(&mut config);
    client.set_config(config).await.unwrap();
}

/// wispd applies a change asynchronously; waits until the agent reports `memory_max`.
async fn wait_for_memory_max(client: &Client, expected: u64) -> EngineStats {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stats = client.get_stats().await.unwrap();
        if stats.memory_max == Some(expected) {
            return stats;
        }
        assert!(
            Instant::now() < deadline,
            "memory_max stayed {:?}",
            stats.memory_max,
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn mib(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "n/a".to_owned(), |b| format!("{} MiB", b / MIB))
}

fn blocking<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, dist/bin/docker.exe and network access"]
async fn caps_apply_live_and_reclaim_follows_a_build() {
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
    let name = format!("wisp-test-caps-{suffix}");
    let distro = format!("wisp-test-caps-{}", std::process::id());
    let pipe = format!("wisp-test-caps-docker-{suffix}");
    let endpoint = Endpoint::named(&name).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_wispd"))
        .args(["--endpoint", &name])
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO", &distro)
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .env("WISP_DOCKER_PIPE", &pipe)
        .env("WISP_LOG", "info,wispd=debug")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = Guard {
        child,
        distro: distro.clone(),
    };
    let client = connect(&endpoint).await;
    let mut ooms = client.subscribe(Topic::Oom).await.unwrap();
    client.start_engine().await.unwrap();
    let docker = Docker::new(&pipe);

    let stats = wait_for_memory_max(&client, 2 << 30).await;
    eprintln!(
        "started: memory.current {}, memory.max {}, VM {}",
        mib(Some(stats.memory_current)),
        mib(stats.memory_max),
        mib(stats.vm_memory),
    );
    let parent = docker.run(&["info", "--format", "{{.CgroupDriver}} {{.CgroupVersion}}"]);
    eprintln!("dockerd cgroup driver and version: {parent}");
    blocking(|| docker.run(&["pull", "alpine:3.21"]));

    change_config(&client, |c| {
        c.resources.memory_max = Some(ByteSize::mib(512).into());
    })
    .await;
    wait_for_memory_max(&client, 512 * MIB).await;
    let started = Instant::now();
    let hog = blocking(|| {
        docker.output(&[
            "run",
            "--name",
            "wisp-test-hog",
            "alpine:3.21",
            "dd",
            "if=/dev/zero",
            "of=/dev/null",
            "bs=1024M",
            "count=1",
        ])
    });
    eprintln!(
        "a container allocating 1 GiB under memory_max=512MiB exited with {:?} after {:?}",
        hog.status.code(),
        started.elapsed(),
    );
    assert_eq!(hog.status.code(), Some(137), "the container must be killed");
    let oom_killed = blocking(|| {
        docker.run(&[
            "inspect",
            "--format",
            "{{.State.OOMKilled}}",
            "wisp-test-hog",
        ])
    });
    eprintln!("docker inspect: OOMKilled={oom_killed}");
    let event = tokio::time::timeout(Duration::from_secs(30), ooms.recv())
        .await
        .expect("an oom event within 30 s");
    let Some(Event::Oom(OomEvent { kills, total, .. })) = event else {
        panic!("expected an oom event, got {event:?}");
    };
    eprintln!("oom event: {kills} kills, {total} in total");
    assert!(kills >= 1);
    let version = blocking(|| docker.run(&["version", "--format", "{{.Server.Version}}"]));
    eprintln!("the engine survived: dockerd {version}");
    assert!(client.get_stats().await.unwrap().oom_kills >= 1);
    blocking(|| docker.run(&["rm", "wisp-test-hog"]));

    change_config(&client, |c| {
        c.resources.memory_max = Some(ByteSize::gib(2).into());
        c.resources.cpus = Some(1.0);
    })
    .await;
    wait_for_memory_max(&client, 2 << 30).await;
    let before = client.get_stats().await.unwrap();
    let busy = Duration::from_secs(20);
    let started = Instant::now();
    blocking(|| {
        docker.run(&[
            "run",
            "--rm",
            "alpine:3.21",
            "sh",
            "-c",
            "for i in 1 2 3; do timeout 20 sh -c 'while :; do :; done' & done; wait",
        ])
    });
    let elapsed = started.elapsed();
    let after = client.get_stats().await.unwrap();
    let used = Duration::from_micros(after.cpu_usage_usec - before.cpu_usage_usec);
    let throttled = Duration::from_micros(after.cpu_throttled_usec - before.cpu_throttled_usec);
    let cores = used.as_secs_f64() / elapsed.as_secs_f64();
    eprintln!(
        "3 busy loops for {busy:?} under cpus=1: {used:?} CPU in {elapsed:?} ({cores:.2} cores), \
         throttled {throttled:?}",
    );
    assert!(cores < 1.15, "cpus=1 must cap the engine near 1 core");
    assert!(throttled > Duration::from_secs(5));
    change_config(&client, |c| c.resources.cpus = None).await;

    blocking(|| {
        docker.run(&[
            "run",
            "-d",
            "--name",
            "wisp-test-sleeper",
            "alpine:3.21",
            "sleep",
            "3600",
        ])
    });
    let context = tempfile::tempdir().unwrap();
    std::fs::write(
        context.path().join("Dockerfile"),
        "FROM alpine:3.21\nRUN dd if=/dev/urandom of=/big bs=1M count=400\n",
    )
    .unwrap();
    let vm_before = blocking(|| wisp_platform::vm_memory::vm_working_set().unwrap());
    let started = Instant::now();
    blocking(|| {
        docker.run(&[
            "build",
            "--progress",
            "plain",
            "-t",
            "wisp-test-caps-big",
            context.path().to_str().unwrap(),
        ])
    });
    let built = Instant::now();
    let after_build = client.get_stats().await.unwrap();
    let vm_after_build = blocking(|| wisp_platform::vm_memory::vm_working_set().unwrap());
    eprintln!(
        "build took {:?}: memory.current {}, page cache {}, vmmemWSL {} -> {}",
        built - started,
        mib(Some(after_build.memory_current)),
        mib(Some(after_build.memory_file)),
        mib(vm_before),
        mib(vm_after_build),
    );
    let deadline = built + Duration::from_secs(150);
    let record = loop {
        let stats = client.get_stats().await.unwrap();
        if let Some(record) = stats.last_reclaim
            && record.vm_working_set_after.is_some()
        {
            break record;
        }
        assert!(
            Instant::now() < deadline,
            "no reclaim within 150 s of the build",
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    let stats = client.get_stats().await.unwrap();
    eprintln!(
        "reclaim {:?} after the build: memory.current {} -> {} ({} freed), vmmemWSL {} -> {} \
         (shared with other distros); now memory.current {}",
        Instant::now() - built,
        mib(Some(record.memory_before)),
        mib(Some(record.memory_after)),
        mib(Some(record.reclaimed())),
        mib(record.vm_working_set_before),
        mib(record.vm_working_set_after),
        mib(Some(stats.memory_current)),
    );
    assert!(record.reclaimed() > 200 * MIB, "{record:?}");
    tokio::time::sleep(Duration::from_secs(60)).await;
    let vm_idle = blocking(|| wisp_platform::vm_memory::vm_working_set().unwrap());
    eprintln!(
        "after 2 min idle with a container running: vmmemWSL {} (before the build {})",
        mib(vm_idle),
        mib(vm_before),
    );
    blocking(|| docker.run(&["rm", "-f", "wisp-test-sleeper"]));
    client.stop_engine().await.unwrap();
    for entry in std::fs::read_dir(home.path().join("data/logs")).unwrap() {
        let log = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
        for line in log.lines().filter(|l| {
            ["limits", "reclaim", "vmmemWSL", "killed"]
                .iter()
                .any(|word| l.contains(word))
        }) {
            eprintln!("wispd: {line}");
        }
    }
}
