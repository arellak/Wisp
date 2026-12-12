//! GH-191: container networking with dockerd's nftables and iptables firewall backends, and
//! after switching between them, in a disposable distro. dockerd's `docker-bridges` nftables
//! tables must exist only while the nftables backend runs.
//!
//! Published ports reach Windows only from the network namespace that WSL distros share, so
//! the engine runs there. The test refuses to start while Docker Desktop's or the `wisp`
//! distro runs, saves the namespace's firewall rules, forwarding switches and `docker0`
//! before the engine starts, and puts them back before it unregisters the distro.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wisp_agent_proto::daemon::FirewallBackend;
use wisp_core::EngineState;
use wisp_ipc::{Client, Endpoint, PeerInfo};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const CONFIG: &str = "[engine]\nidle_timeout = \"0\"\n[resources]\nmemory_max = \"2GiB\"\n";
const IMAGE: &str = "busybox:1.37";
const OUTBOUND: &str = "https://dl-cdn.alpinelinux.org/alpine/";
const FOREIGN_DISTROS: [&str; 3] = ["docker-desktop", "docker-desktop-data", "wisp"];
const SAVE_STATE: &str = "set -u; mkdir -p /root/fw-before; cd /root/fw-before; \
    iptables-save > v4; ip6tables-save > v6; nft list tables > tables; \
    for s in net/ipv4/ip_forward net/ipv6/conf/all/forwarding net/ipv6/conf/default/forwarding; do \
    printf '%s %s\\n' \"$s\" \"$(cat /proc/sys/$s)\"; done > sysctl; \
    if ip link show docker0 >/dev/null 2>&1; then echo yes > docker0; else echo no > docker0; fi; \
    cat tables sysctl docker0";
const RESTORE_STATE: &str = "set -u; cd /root/fw-before; \
    nft list tables | while read -r _ family name; do \
    grep -qx \"table $family $name\" tables || nft delete table \"$family\" \"$name\"; done; \
    iptables-restore < v4; ip6tables-restore < v6; \
    while read -r s v; do echo \"$v\" > /proc/sys/$s; done < sysctl; \
    if [ \"$(cat docker0)\" = no ]; then ip link delete docker0 2>/dev/null; fi; \
    echo restored; nft list tables";

struct Guard {
    child: Option<Child>,
    distro: String,
    saved: bool,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.saved {
            let restored = root_shell(&self.distro, RESTORE_STATE);
            eprintln!(
                "[fw] restore the shared namespace: {}{}",
                String::from_utf8_lossy(&restored.stdout),
                String::from_utf8_lossy(&restored.stderr),
            );
        }
        if distros(false).contains(&self.distro) {
            let _ = wsl(&["--unregister", &self.distro])
                .stdout(Stdio::null())
                .status();
            eprintln!("[fw] unregistered {}", self.distro);
        }
    }
}

fn wsl(args: &[&str]) -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.args(args).env("WSL_UTF8", "1");
    cmd
}

fn distros(running: bool) -> Vec<String> {
    let args: &[&str] = if running {
        &["--list", "--quiet", "--running"]
    } else {
        &["--list", "--quiet"]
    };
    let listed = wsl(args).output().unwrap();
    wisp_platform::wsl::parse_distro_list(&wisp_platform::wsl::decode_output(&listed.stdout))
}

fn root_shell(distro: &str, script: &str) -> Output {
    wsl(&[
        "-d", distro, "-u", "root", "--exec", "/bin/sh", "-c", script,
    ])
    .stdin(Stdio::null())
    .output()
    .unwrap()
}

fn root_run(distro: &str, script: &str) -> String {
    let output = root_shell(distro, script);
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(
        output.status.success(),
        "{script} failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    stdout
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
            dist.join("cli-plugins/docker-compose.exe"),
            plugins.join("docker-compose.exe"),
        )
        .unwrap();
        Self {
            exe: dist.join("bin/docker.exe"),
            host: format!("npipe:////./pipe/{pipe}"),
            config,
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

    /// Retries while a server in a just-started container comes up.
    fn run_until(&self, args: &[&str], expected: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let output = self.output(args);
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if output.status.success() && stdout.contains(expected) {
                return stdout;
            }
            assert!(
                Instant::now() < deadline,
                "docker {args:?} never printed {expected:?}: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr),
            );
            std::thread::sleep(Duration::from_millis(500));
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

async fn running(client: &Client) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = client.get_state().await.unwrap();
        if state == EngineState::Running {
            return;
        }
        assert!(Instant::now() < deadline, "the engine is {state:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn blocking<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

fn backend_name(backend: FirewallBackend) -> &'static str {
    match backend {
        FirewallBackend::Iptables => "iptables",
        FirewallBackend::Nftables => "nftables",
    }
}

fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// What Windows gets from the published port, once WSL forwards it.
fn http_from_windows(port: u16) -> String {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let attempt =
            TcpStream::connect_timeout(&address, Duration::from_secs(2)).and_then(|mut stream| {
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
                let mut body = String::new();
                stream.read_to_string(&mut body)?;
                Ok(body)
            });
        match attempt {
            Ok(body) if body.contains("200 OK") => return body,
            other => assert!(
                Instant::now() < deadline,
                "port {port} is not reachable from Windows: {other:?}",
            ),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn web_command(marker: &str) -> String {
    format!("mkdir -p /www && echo {marker} > /www/index.html && exec httpd -f -p 80 -h /www")
}

fn compose_file(dir: &Path, marker: &str) -> PathBuf {
    let file = dir.join("compose.yaml");
    std::fs::write(
        &file,
        format!(
            "services:\n  web:\n    image: {IMAGE}\n    command: [\"sh\", \"-c\", \"{}\"]\n  client:\n    image: {IMAGE}\n    command: [\"wget\", \"-q\", \"-T\", \"5\", \"-O-\", \"http://web/\"]\n    depends_on: [web]\n",
            web_command(marker),
        ),
    )
    .unwrap();
    file
}

/// Every check of one engine start; the names carry the phase so a leftover from an earlier
/// phase cannot answer for this one.
fn check_networking(docker: &Docker, distro: &str, backend: FirewallBackend, phase: usize) {
    let name = backend_name(backend);
    let tag = format!("wisp-test-fw-{phase}");
    let marker = format!("{tag}-{name}");

    let info = docker.run(&["info", "--format", "{{json .FirewallBackend}}"]);
    eprintln!("[fw {phase}] docker info firewall backend: {info}");
    assert!(info.contains(name), "dockerd runs {info}, not {name}");

    docker.run(&["pull", "-q", IMAGE]);
    let fetched = docker.run(&[
        "run",
        "--rm",
        IMAGE,
        "wget",
        "-q",
        "-T",
        "15",
        "-O",
        "/dev/null",
        "-S",
        OUTBOUND,
    ]);
    eprintln!("[fw {phase}] outbound from a container: ok {fetched}");

    let port = free_port();
    let publish = format!("{port}:80");
    let web = format!("{tag}-web");
    docker.run(&[
        "run",
        "-d",
        "--name",
        &web,
        "-p",
        &publish,
        IMAGE,
        "sh",
        "-c",
        &web_command(&marker),
    ]);
    let body = http_from_windows(port);
    assert!(body.contains(&marker), "port {port} answered {body:?}");
    eprintln!("[fw {phase}] published port {port} from Windows localhost: ok");

    let net = format!("{tag}-net");
    let server = format!("{tag}-srv");
    docker.run(&["network", "create", &net]);
    docker.run(&[
        "run",
        "-d",
        "--name",
        &server,
        "--network",
        &net,
        IMAGE,
        "sh",
        "-c",
        &web_command(&marker),
    ]);
    let url = format!("http://{server}/");
    docker.run_until(
        &[
            "run",
            "--rm",
            "--network",
            &net,
            IMAGE,
            "wget",
            "-q",
            "-T",
            "5",
            "-O-",
            &url,
        ],
        &marker,
    );
    eprintln!("[fw {phase}] container to container on a user network: ok");

    let hosts = docker.run(&[
        "run",
        "--rm",
        IMAGE,
        "sh",
        "-c",
        "grep -m 1 host.docker.internal /etc/hosts; ping -c 1 -W 3 host.docker.internal >/dev/null && echo ping-ok || echo ping-failed",
    ]);
    eprintln!("[fw {phase}] host.docker.internal: {hosts}");
    let address = hosts.split_whitespace().next().unwrap_or_default();
    assert!(
        address.parse::<std::net::IpAddr>().is_ok(),
        "host.docker.internal does not resolve: {hosts:?}",
    );

    let project = tempfile::tempdir().unwrap();
    let file = compose_file(project.path(), &marker);
    let file = file.to_str().unwrap();
    let compose = format!("{tag}-compose");
    docker.run(&["compose", "-p", &compose, "-f", file, "up", "-d", "web"]);
    docker.run_until(
        &[
            "compose", "-p", &compose, "-f", file, "run", "--rm", "client",
        ],
        &marker,
    );
    eprintln!("[fw {phase}] compose default network: ok");

    let v6 = format!("{tag}-v6");
    let subnet = format!("fd00:191:{phase}::/64");
    let created = docker.output(&["network", "create", "--ipv6", "--subnet", &subnet, &v6]);
    assert!(
        created.status.success(),
        "an IPv6 network cannot be created with {name}: {}",
        String::from_utf8_lossy(&created.stderr),
    );
    let peer = format!("{tag}-v6peer");
    docker.run(&[
        "run",
        "-d",
        "--name",
        &peer,
        "--network",
        &v6,
        IMAGE,
        "sleep",
        "300",
    ]);
    let pinged = docker.run(&[
        "run",
        "--rm",
        "--network",
        &v6,
        IMAGE,
        "ping",
        "-6",
        "-c",
        "1",
        "-W",
        "5",
        &peer,
    ]);
    assert!(pinged.contains("1 packets received"), "{pinged}");
    eprintln!("[fw {phase}] IPv6 network {subnet}, container to container: ok");

    let tables = root_run(distro, "nft list tables");
    eprintln!("[fw {phase}] nft tables: {}", tables.replace('\n', ", "));
    for family in ["ip", "ip6"] {
        let table = format!("table {family} docker-bridges");
        assert_eq!(
            tables.lines().any(|line| line == table),
            backend == FirewallBackend::Nftables,
            "{table} with {name}: {tables}",
        );
    }
    let forwarding = root_run(
        distro,
        "cat /proc/sys/net/ipv4/ip_forward /proc/sys/net/ipv6/conf/all/forwarding /proc/sys/net/ipv6/conf/default/forwarding",
    );
    eprintln!(
        "[fw {phase}] forwarding v4, v6 all, v6 default: {}",
        forwarding.replace('\n', " "),
    );

    docker.run(&["compose", "-p", &compose, "-f", file, "down", "-t", "1"]);
    docker.run(&["rm", "-f", &web, &server, &peer]);
    docker.run(&["network", "rm", &net, &v6]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, dist/bin/docker.exe, dist/cli-plugins and network access"]
async fn both_firewall_backends_and_the_switches_between_them() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let others = distros(true);
    let foreign: Vec<&String> = others
        .iter()
        .filter(|name| FOREIGN_DISTROS.contains(&name.as_str()) || name.starts_with("wisp-test-"))
        .collect();
    assert!(
        foreign.is_empty(),
        "{foreign:?} run in the shared network namespace; stop them first",
    );

    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/config.toml"),
        format!("{CONFIG}[docker.daemon]\nfirewall-backend = \"nftables\"\n"),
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
    let distro = format!("wisp-test-fw-{suffix}");
    let pipe = format!("wisp-test-fw-docker-{suffix}");
    let name = format!("wisp-test-fw-ipc-{suffix}");
    let mut guard = Guard {
        child: None,
        distro: distro.clone(),
        saved: false,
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
    let before = root_run(&distro, SAVE_STATE);
    guard.saved = true;
    eprintln!(
        "[fw] shared namespace before the engine: {}",
        before.replace('\n', ", "),
    );

    let endpoint = Endpoint::named(&name).unwrap();
    guard.child = Some(
        Command::new(env!("CARGO_BIN_EXE_wispd"))
            .args(["--endpoint", &name])
            .env("WISP_HOME", home.path())
            .env("WISP_DISTRO", &distro)
            .env("WISP_DISTRO_BUNDLE", &tarball)
            .env("WISP_DOCKER_PIPE", &pipe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = connect(&endpoint).await;
    let docker = Docker::new(&pipe);

    let phases = [
        FirewallBackend::Nftables,
        FirewallBackend::Iptables,
        FirewallBackend::Nftables,
        FirewallBackend::Iptables,
    ];
    for (phase, backend) in phases.into_iter().enumerate() {
        if phase == 0 {
            client.start_engine().await.unwrap();
        } else {
            let mut config = client.get_config().await.unwrap();
            config.docker.daemon.firewall_backend = match backend {
                FirewallBackend::Iptables => None,
                FirewallBackend::Nftables => Some(backend),
            };
            client.set_config(config).await.unwrap();
            client.restart_engine().await.unwrap();
        }
        running(&client).await;
        eprintln!("[fw {phase}] engine runs with {}", backend_name(backend));
        blocking(|| check_networking(&docker, &distro, backend, phase));
    }

    client.stop_engine().await.unwrap();
    client.shutdown().await.unwrap();
    if let Some(mut child) = guard.child.take() {
        let _ = child.wait();
    }
}
