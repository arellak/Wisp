//! GH-96 TC-3 in a disposable distro: the tasks of a swarm service created through wispd's
//! Docker pipe resolve `host.docker.internal` and `gateway.docker.internal`.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use wisp_ipc::{Client, Endpoint, PeerInfo};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const CONFIG: &str = "[resources]\nmemory_max = \"2GiB\"\n";
const SERVICE: &str = "wisp-test-hosts";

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

    fn output(&self, args: &[&str]) -> Output {
        Command::new(&self.exe)
            .args(args)
            .env("DOCKER_HOST", &self.host)
            .env("DOCKER_CONFIG", self.config.path())
            .env_remove("DOCKER_CONTEXT")
            .stdin(Stdio::null())
            .output()
            .unwrap()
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

/// Leaves the swarm before the engine goes, also when the test fails: swarm mode adds the
/// `docker_gwbridge` bridge to the network namespace that WSL distros share.
struct Swarm<'a>(&'a Docker);

impl Drop for Swarm<'_> {
    fn drop(&mut self) {
        let _ = self.0.output(&["service", "rm", SERVICE]);
        let _ = self.0.output(&["swarm", "leave", "--force"]);
        let _ = self.0.output(&["network", "rm", "docker_gwbridge"]);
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

fn blocking<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

fn task_container(docker: &Docker) -> String {
    let filter = format!("label=com.docker.swarm.service.name={SERVICE}");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let id = docker.run(&["ps", "-q", "--filter", &filter]);
        if let Some(id) = id.lines().next() {
            return id.to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "no task of {SERVICE} runs: {}",
            docker.run(&["service", "ps", "--no-trunc", SERVICE]),
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, dist/bin/docker.exe and network access"]
async fn swarm_tasks_resolve_the_host_names() {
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
    let name = format!("wisp-test-swarm-{suffix}");
    let distro = name.clone();
    let pipe = format!("wisp-test-swarm-docker-{suffix}");
    let endpoint = Endpoint::named(&name).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_wispd"))
        .args(["--endpoint", &name])
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO", &distro)
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .env("WISP_DOCKER_PIPE", &pipe)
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
    client.start_engine().await.unwrap();
    let docker = Docker::new(&pipe);
    blocking(|| docker.run(&["pull", "alpine:3.21"]));

    let swarm = Swarm(&docker);
    let init = blocking(|| {
        docker.output(&[
            "swarm",
            "init",
            "--advertise-addr",
            "127.0.0.1",
            "--listen-addr",
            "127.0.0.1:2377",
            "--data-path-addr",
            "127.0.0.1",
        ])
    });
    assert!(
        init.status.success(),
        "swarm mode does not start in the engine: {}",
        String::from_utf8_lossy(&init.stderr),
    );
    blocking(|| {
        docker.run(&[
            "service",
            "create",
            "--detach",
            "--name",
            SERVICE,
            "--host",
            "db:10.0.0.5",
            "alpine:3.21",
            "sleep",
            "3600",
        ])
    });
    let hosts = blocking(|| {
        docker.run(&[
            "service",
            "inspect",
            "--format",
            "{{json .Spec.TaskTemplate.ContainerSpec.Hosts}}",
            SERVICE,
        ])
    });
    eprintln!("service hosts: {hosts}");
    let hosts: Vec<String> = serde_json::from_str(&hosts).unwrap();
    assert_eq!(
        hosts,
        [
            "10.0.0.5 db",
            "host-gateway host.docker.internal",
            "host-gateway gateway.docker.internal",
        ],
    );

    let task = blocking(|| task_container(&docker));
    for host in ["host.docker.internal", "gateway.docker.internal", "db"] {
        let resolved = blocking(|| docker.run(&["exec", &task, "getent", "hosts", host]));
        eprintln!("{host} in the task: {resolved}");
        let address = resolved.split_whitespace().next().unwrap_or_default();
        assert!(
            address.parse::<std::net::IpAddr>().is_ok(),
            "{host} does not resolve in the task: {resolved:?}",
        );
    }

    blocking(|| docker.run(&["service", "update", "--detach", "--env-add", "X=1", SERVICE]));
    let updated = blocking(|| {
        docker.run(&[
            "service",
            "inspect",
            "--format",
            "{{json .Spec.TaskTemplate.ContainerSpec.Hosts}}",
            SERVICE,
        ])
    });
    let updated: Vec<String> = serde_json::from_str(&updated).unwrap();
    assert_eq!(updated, hosts, "an update adds no second pair");

    blocking(|| drop(swarm));
    client.stop_engine().await.unwrap();
}
