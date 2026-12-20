//! GH-26 end to end: the bundled docker CLI talks to wispd's Docker pipe, which relays to the
//! engine in a disposable distro, over both transports.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

#[path = "relay_wsl/console.rs"]
mod console;
#[path = "../../../tests/integration/run.rs"]
mod integration_run;
#[path = "relay_wsl/network_checks.rs"]
mod network_checks;
#[path = "../../../tests/integration/offline.rs"]
mod offline;
#[path = "relay_wsl/ports.rs"]
mod ports;
#[path = "relay_wsl/runtime.rs"]
mod runtime;
#[path = "relay_wsl/watch_pressure.rs"]
mod watch_pressure;

use std::{
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use network_checks::{NetworkCheck, network_checks, network_result, run_network_checks};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::ClientOptions,
};
use wisp_core::{EngineState, config::EngineTransport};
use wisp_ipc::{Client, Endpoint, PeerInfo};
use wisp_platform::wsl::KillOnCloseJob;

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const OFFLINE_GATEWAY: std::net::Ipv4Addr = std::net::Ipv4Addr::new(192, 0, 2, 1);
const BIG_IMAGE: &str = "wisp-test-relay-big:latest";

fn relay_config(login: bool, offline_aliases: bool) -> String {
    let mut config = format!(
        "[resources]\nmemory_max = \"2GiB\"\n\
         [general]\nstart_at_login = {login}\n\
         [engine]\nstart_at_login = false\nlazy_start = true\ntransport = \"hvsocket\"\n",
    );
    if offline_aliases {
        // The isolated namespace has no Windows route for the agent to discover.
        config.push_str(&format!(
            "[docker.daemon]\nhost-gateway-ip = \"{OFFLINE_GATEWAY}\"\n",
        ));
    }
    config
}

#[test]
fn only_the_offline_alias_fixture_pins_the_gateway() {
    for offline in [false, true] {
        let text = relay_config(false, offline);
        let loaded = wisp_core::Config::parse(&text, Path::new("config.toml")).unwrap();
        assert!(loaded.unknown_keys.is_empty());
        let daemon = loaded.config.docker.daemon;
        assert_eq!(daemon.has_host_gateway(), offline);
        if offline {
            assert_eq!(daemon.extra["host-gateway-ip"], "192.0.2.1");
        }
    }
}

struct Guard {
    child: Child,
    job: Option<KillOnCloseJob>,
    distro: String,
}

impl Drop for Guard {
    fn drop(&mut self) {
        drop(self.job.take());
        let _ = self.child.wait();
        let result = cleanup_distro(
            || {
                let listed = Command::new("wsl.exe")
                    .args(["--list", "--quiet"])
                    .env("WSL_UTF8", "1")
                    .output()?;
                if !listed.status.success() {
                    return Err(std::io::Error::other(format!(
                        "WSL listing failed ({})",
                        listed.status,
                    )));
                }
                let names = wisp_platform::wsl::decode_output(&listed.stdout);
                Ok(wisp_platform::wsl::parse_distro_list(&names).contains(&self.distro))
            },
            || {
                let status = Command::new("wsl.exe")
                    .args(["--unregister", &self.distro])
                    .stdout(Stdio::null())
                    .status()?;
                if !status.success() {
                    return Err(std::io::Error::other(format!(
                        "WSL unregister failed ({status})",
                    )));
                }
                Ok(())
            },
        );
        if let Err(error) = result {
            eprintln!(
                "warning: check for leftover distro {} ({error})",
                self.distro,
            );
        }
    }
}

fn cleanup_distro(
    mut registered: impl FnMut() -> std::io::Result<bool>,
    unregister: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    if registered()? {
        unregister()?;
        if registered()? {
            return Err(std::io::Error::other("still registered after cleanup"));
        }
    }
    Ok(())
}

#[test]
fn cleanup_checks_registration_and_reports_failures() {
    let fail = || std::io::Error::other("simulated WSL error");
    cleanup_distro(|| Ok(false), || panic!("already gone")).unwrap();
    assert!(cleanup_distro(|| Err(fail()), || panic!("listing failed")).is_err());
    assert!(cleanup_distro(|| Ok(true), || Err(fail())).is_err());
    assert!(cleanup_distro(|| Ok(true), || Ok(())).is_err());
    let mut states = [true, false].into_iter();
    cleanup_distro(|| Ok(states.next().unwrap()), || Ok(())).unwrap();
    assert_eq!(states.len(), 0);
}

struct Docker {
    exe: PathBuf,
    host: String,
    config: tempfile::TempDir,
}

fn cli_dist(cpu: &str, override_dir: Option<PathBuf>) -> PathBuf {
    override_dir.unwrap_or_else(|| {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist");
        match cpu {
            "aarch64" => base.join("arm64"),
            "x86_64" => base,
            _ => panic!("unsupported host architecture {cpu}"),
        }
    })
}

#[test]
fn standalone_cli_matches_the_native_bundle_and_respects_overrides() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist");
    assert_eq!(cli_dist("aarch64", None), base.join("arm64"));
    assert_eq!(cli_dist("x86_64", None), base);
    let custom = PathBuf::from("staging/arm64");
    assert_eq!(cli_dist("aarch64", Some(custom.clone())), custom);
}

impl Docker {
    fn new(pipe: &str) -> Self {
        let dist = cli_dist(
            std::env::consts::ARCH,
            std::env::var_os("WISP_TEST_DIST").map(PathBuf::from),
        );
        Self::from_bundle(pipe, &dist.join("bin"), &dist.join("cli-plugins"))
    }

    fn from_bundle(pipe: &str, bin: &Path, source_plugins: &Path) -> Self {
        let config = tempfile::tempdir().unwrap();
        let plugins = config.path().join("cli-plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        for plugin in ["docker-buildx.exe", "docker-compose.exe"] {
            std::fs::copy(source_plugins.join(plugin), plugins.join(plugin)).unwrap();
        }
        Self {
            exe: bin.join("docker.exe"),
            host: format!("npipe:////./pipe/{pipe}"),
            config,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.exe);
        if args.first() == Some(&"build") {
            cmd.env("DOCKER_BUILDKIT", "1");
        }
        cmd.args(args)
            .env("DOCKER_HOST", &self.host)
            .env("DOCKER_CONFIG", self.config.path())
            .env_remove("DOCKER_CONTEXT")
            .env_remove("BUILDX_BUILDER")
            .env_remove("BUILDKIT_HOST")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        self.run_with_input(args, None)
    }

    fn run_with_input(&self, args: &[&str], input: Option<&[u8]>) -> String {
        let mut cmd = self.command(args);
        if input.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let output = wait_with_input(cmd, input, Duration::from_secs(600)).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "docker {args:?} failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        stdout
    }
}

fn wait(command: Command, limit: Duration) -> Output {
    wait_with_input(command, None, limit).unwrap()
}

fn wait_with_input(
    command: Command,
    input: Option<&[u8]>,
    limit: Duration,
) -> std::io::Result<Output> {
    let (mut child, job) = KillOnCloseJob::spawn(command)?;
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        // A client can fill stdout before it has consumed all of stdin.
        let writer = input.map(|bytes| {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            scope.spawn(move || stdin.write_all(bytes))
        });
        scope.spawn(move || {
            let _ = done.send(child.wait_with_output());
        });
        let result = finished.recv_timeout(limit);
        // Close before joining the reader. A plugin can outlive docker.exe and
        // hold its output pipes open, even when the direct child has exited.
        drop(job);
        match result {
            Ok(output) => {
                if let Some(writer) = writer {
                    writer.join().unwrap()?;
                }
                output
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("a docker command did not finish within {limit:?}"),
            )),
            Err(_) => Err(std::io::Error::other("docker output reader stopped")),
        }
    })
}

#[test]
fn relay_timeout_closes_output_held_by_a_grandchild() {
    // Re-enter this test in two child processes so the direct process can
    // exit while a helper still owns the redirected stdout and stderr.
    const ROLE: &str = "WISP_TEST_RELAY_JOB_ROLE";
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "relay_timeout_closes_output_held_by_a_grandchild",
        "--nocapture",
    ]);
    match std::env::var(ROLE).as_deref() {
        Ok("helper") => {
            std::fs::File::create_new("ready").unwrap();
            std::thread::sleep(Duration::from_secs(30));
        }
        Ok("client") => {
            // The outer job is responsible for this helper after the client exits.
            drop(command.env(ROLE, "helper").spawn().unwrap());
            std::fs::File::create_new("started").unwrap();
        }
        _ => {
            let home = tempfile::tempdir().unwrap();
            command
                .current_dir(home.path())
                .env("WISP_HOME", home.path())
                .env(ROLE, "client")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let started = Instant::now();
            let error = wait_with_input(command, None, Duration::from_secs(3)).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            assert!(home.path().join("started").is_file());
            assert!(home.path().join("ready").is_file());
            assert!(started.elapsed() < Duration::from_secs(15));
        }
    }
}

#[test]
fn relay_client_keeps_redirected_input_and_output() {
    let mut command = Command::new("sort.exe");
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = wait_with_input(command, Some(b"z\r\na\r\n"), Duration::from_secs(10)).unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["a", "z"],
    );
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

async fn ping_p50(pipe: &str, count: usize) -> Duration {
    let mut client = follow_until_ready(pipe).await;
    let mut samples = Vec::with_capacity(count);
    let mut buf = vec![0; 4096];
    for _ in 0..count {
        let started = Instant::now();
        client
            .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
            .await
            .unwrap();
        let mut read = 0;
        loop {
            let count = client.read(&mut buf[read..]).await.unwrap();
            assert!(count > 0, "ping ended without a complete response");
            read += count;
            let text = String::from_utf8_lossy(&buf[..read]);
            if text.contains("\r\n\r\n") && text.ends_with("OK") {
                break;
            }
        }
        samples.push(started.elapsed());
    }
    samples.sort();
    samples[count / 2]
}

fn check_bind_forms(docker: &Docker, source: &Path) {
    let source = source.to_str().unwrap();
    let readonly = format!(
        "type=bind,source={},target=/data,readonly",
        source.replace('\\', "/"),
    );
    let probe = "cat /data/file.txt && ! touch /data/should-not-exist";
    let out = docker.run(&[
        "run", "--rm", "--mount", &readonly, "alpine", "sh", "-c", probe,
    ]);
    assert_eq!(out.trim(), "from windows");
    assert!(
        !Path::new(source)
            .join("should-not-exist")
            .try_exists()
            .unwrap(),
    );

    let inline = format!("wisp-test-inline-{}", std::process::id());
    let mount = format!(
        "type=volume,source={inline},target=/data,volume-nocopy,volume-driver=local,volume-opt=type=none,volume-opt=o=bind,volume-opt=device={source}",
    );
    let out = docker.run(&[
        "run",
        "--rm",
        "--mount",
        &mount,
        "alpine",
        "cat",
        "/data/file.txt",
    ]);
    assert_eq!(out.trim(), "from windows");
    docker.run(&["volume", "rm", &inline]);

    let named = format!("wisp-test-named-{}", std::process::id());
    docker.run(&[
        "volume",
        "create",
        "--driver",
        "local",
        "--opt",
        "type=none",
        "--opt",
        "o=bind",
        "--opt",
        &format!("device={source}"),
        &named,
    ]);
    let out = docker.run(&[
        "run",
        "--rm",
        "-v",
        &format!("{named}:/data:ro"),
        "alpine",
        "sh",
        "-c",
        probe,
    ]);
    assert_eq!(out.trim(), "from windows");
    docker.run(&["volume", "rm", &named]);
}

fn binds_and_streams(docker: &Docker, transport: EngineTransport, integration: bool) {
    let parent = tempfile::tempdir().unwrap();
    let shared = tempfile::Builder::new()
        .prefix("Wisp bind ü ")
        .tempdir_in(parent.path())
        .unwrap();
    std::fs::write(shared.path().join("file.txt"), "from windows").unwrap();
    let mount = format!("{}:/data", shared.path().display());
    let read = docker.run(&[
        "run",
        "--rm",
        "-v",
        &mount,
        "alpine",
        "cat",
        "/data/file.txt",
    ]);
    assert_eq!(read.trim(), "from windows");
    let written = docker.run(&[
        "run",
        "--rm",
        "--mount",
        &format!("type=bind,source={},target=/out", shared.path().display()),
        "alpine",
        "sh",
        "-c",
        "echo from linux > /out/back.txt && echo done",
    ]);
    assert_eq!(written.trim(), "done");
    assert_eq!(
        std::fs::read_to_string(shared.path().join("back.txt"))
            .unwrap()
            .trim(),
        "from linux",
    );

    if integration {
        check_bind_forms(docker, shared.path());
    }

    let started = Instant::now();
    let echoed = docker.run_with_input(&["run", "--rm", "-i", "alpine", "cat"], Some(b"hi\n"));
    assert_eq!(echoed, "hi\n");
    eprintln!("[{transport:?}] stdin round trip {:?}", started.elapsed());

    let name = format!("wisp-test-logs-{}", std::process::id());
    docker.run(&[
        "run",
        "-d",
        "--name",
        &name,
        "alpine",
        "sh",
        "-c",
        "while :; do echo tick; sleep 0.2; done",
    ]);
    let (mut follow, follow_job) =
        KillOnCloseJob::spawn(docker.command(&["logs", "-f", &name])).unwrap();
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(follow.stdout.take().unwrap()));
    for _ in 0..3 {
        assert_eq!(lines.next().unwrap().unwrap(), "tick");
    }
    drop(follow_job);
    follow.wait().unwrap();
    let listed = docker.run(&[
        "ps",
        "--filter",
        &format!("name={name}"),
        "--format",
        "{{.Names}}",
    ]);
    assert_eq!(
        listed.trim(),
        name,
        "the relay still works after a cancelled logs -f",
    );
    docker.run(&["rm", "-f", &name]);
}

fn exec_and_compose(docker: &Docker) {
    let sleeper = format!("wisp-test-exec-{}", std::process::id());
    docker.run(&["run", "-d", "--name", &sleeper, "alpine", "sleep", "300"]);
    let echoed = docker.run_with_input(&["exec", "-i", &sleeper, "cat"], Some(b"exec\n"));
    assert_eq!(echoed, "exec\n");
    let tty = docker.run(&["run", "--rm", "-t", "alpine", "echo", "tty"]);
    assert_eq!(tty, "tty\r\n");
    docker.run(&["rm", "-f", &sleeper]);

    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("compose.yaml");
    std::fs::write(project.path().join("fixture.txt"), "from compose").unwrap();
    std::fs::write(
        &file,
        "services:\n  web:\n    image: alpine\n    command: sleep 300\n    volumes:\n      - ./fixture.txt:/fixture.txt:ro\n",
    )
    .unwrap();
    let file = file.to_str().unwrap();
    let name = format!("wisp-test-compose-{}", std::process::id());
    docker.run(&["compose", "-p", &name, "-f", file, "up", "-d"]);
    let services = docker.run(&["compose", "-p", &name, "-f", file, "ps", "--services"]);
    assert_eq!(services.trim(), "web");
    let contents = docker.run(&[
        "compose",
        "-p",
        &name,
        "-f",
        file,
        "exec",
        "-T",
        "web",
        "cat",
        "/fixture.txt",
    ]);
    assert_eq!(contents.trim(), "from compose");
    docker.run(&["compose", "-p", &name, "-f", file, "down", "-t", "1"]);
}

fn suite(docker: &Docker, transport: EngineTransport, integration: bool) {
    let started = Instant::now();
    let version = docker.run(&[
        "version",
        "--format",
        "{{.Server.Version}} {{.Server.APIVersion}}",
    ]);
    eprintln!(
        "[{transport:?}] docker version: {} ({:?})",
        version.trim(),
        started.elapsed(),
    );

    let hello = docker.run(&["run", "--rm", "hello-world"]);
    assert!(hello.contains("Hello from Docker!"), "{hello}");

    binds_and_streams(docker, transport, integration);
    check_build_aliases(docker, transport);
    exec_and_compose(docker);
    check_transfer(docker, transport, integration);
}

fn check_build_aliases(docker: &Docker, transport: EngineTransport) -> std::net::Ipv4Addr {
    let context = tempfile::tempdir().unwrap();
    std::fs::write(
        context.path().join("Dockerfile"),
        "FROM alpine\nRUN echo built > /built && cat /etc/hosts > /build-hosts\n",
    )
    .unwrap();
    let tag = format!("wisp-test-build-{}:latest", std::process::id());
    let started = Instant::now();
    docker.run(&[
        "build",
        "--add-host",
        "host.docker.internal:host-gateway",
        "--add-host",
        "gateway.docker.internal:host-gateway",
        "--no-cache",
        "-t",
        &tag,
        context.path().to_str().unwrap(),
    ]);
    eprintln!("[{transport:?}] docker build {:?}", started.elapsed());
    let built = docker.run(&["run", "--rm", &tag, "cat", "/built"]);
    assert_eq!(built.trim(), "built");
    let during_build = list_hosts(docker, &tag, "/build-hosts");
    let runtime = list_hosts(docker, &tag, "/etc/hosts");
    docker.run(&["rmi", &tag]);
    network_checks::compare_build_aliases(&during_build.unwrap(), &runtime.unwrap()).unwrap()
}

fn check_transfer(docker: &Docker, transport: EngineTransport, integration: bool) {
    let started = Instant::now();
    if !integration {
        let mut saved = docker.command(&["save", BIG_IMAGE]);
        saved.stdout(Stdio::null());
        let output = wait(saved, Duration::from_secs(600));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr),
        );
        eprintln!(
            "[{transport:?}] docker save to NUL in {:?}",
            started.elapsed(),
        );
    }
    let size: f64 = docker
        .run(&["image", "inspect", BIG_IMAGE, "--format", "{{.Size}}"])
        .trim()
        .parse()
        .unwrap();
    assert!(size >= 500e6, "expected at least 500 MB, got {size} bytes");

    let identity = || docker.run(&["image", "inspect", BIG_IMAGE, "--format", "{{.Id}}"]);
    let before = identity();
    assert!(before.trim().starts_with("sha256:"), "{before}");
    let archive = tempfile::tempdir().unwrap();
    let tar = archive.path().join("big.tar");
    let tar = tar.to_str().unwrap();
    let started = Instant::now();
    docker.run(&["save", "-o", tar, BIG_IMAGE]);
    let saved = started.elapsed();
    docker.run(&["rmi", BIG_IMAGE]);
    let started = Instant::now();
    let loaded = docker.run(&["load", "-i", tar]);
    let load = started.elapsed();
    assert!(loaded.contains(BIG_IMAGE), "{loaded}");
    assert_eq!(identity(), before, "loaded image differs from the original");
    eprintln!(
        "[{transport:?}] docker save -o {saved:?} ({:.0} MB/s), docker load {load:?} ({:.0} MB/s)",
        size / 1e6 / saved.as_secs_f64(),
        size / 1e6 / load.as_secs_f64(),
    );
}

async fn check_dockerd_continuity(distro: &wisp_platform::wsl::DistroName, work: impl FnOnce()) {
    // A successful API request alone can hide a supervisor restart. Compare
    // dockerd's PID and process start ticks (fields 1 and 22) around the workload.
    let identity = async || {
        let stamp = wisp_platform::wsl::cli::exec(
            distro,
            "/bin/sh",
            &[
                "-ec",
                r#"pid=$(cat /var/run/docker.pid); cut -d ' ' -f1,22 "/proc/$pid/stat""#,
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            stamp.split_whitespace().count(),
            2,
            "missing dockerd identity",
        );
        stamp
    };
    let before = identity().await;
    tokio::task::block_in_place(work);
    assert_eq!(
        identity().await,
        before,
        "dockerd restarted during the workload",
    );
}

fn list_hosts(docker: &Docker, image: &str, path: &str) -> Result<String, String> {
    network_checks::host_listing(wait_with_input(
        docker.command(&["run", "--rm", image, "cat", path]),
        None,
        Duration::from_secs(600),
    ))
}

fn runtime_gateway(docker: &Docker) -> Result<std::net::Ipv4Addr, String> {
    let hosts = tokio::task::block_in_place(|| list_hosts(docker, "alpine", "/etc/hosts"))?;
    network_checks::gateway(&hosts)
}

async fn check_host_http(docker: &Docker, port: u16, mode: &str) -> Result<(), String> {
    let address = runtime_gateway(docker).map_err(|error| format!("{mode} {error}"))?;
    let listener = tokio::net::TcpListener::bind((address, port))
        .await
        .map_err(|error| format!("{mode} cannot bind {address}:{port}: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| format!("{mode} cannot read the bound address: {error}"))?;
    eprintln!("checking the {mode} host gateway at {bound}");
    let mut failures = Vec::new();
    let listener = std::sync::Arc::new(listener);
    for alias in ["host.docker.internal", "gateway.docker.internal"] {
        let server = tokio::spawn(serve_alias(listener.clone(), alias));
        let url = format!("http://{alias}:{}/wisp-check/{alias}", bound.port());
        let output = tokio::task::block_in_place(|| {
            wait_with_input(
                docker.command(&[
                    "run", "--rm", "alpine", "wget", "-Y", "off", "-T", "10", "-qO-", &url,
                ]),
                None,
                Duration::from_secs(25),
            )
        });
        let served = server
            .await
            .map_err(|_| io::ErrorKind::Other)
            .and_then(|result| result.map_err(|error| error.kind()));
        match output {
            Ok(out) if served.is_ok() && out.status.success() && out.stdout == alias.as_bytes() => {
                eprintln!("{mode} {alias} PASS via {bound}");
            }
            Ok(out) => failures.push(format!(
                "{mode} cannot verify {url} through {bound}. Server {served:?}, wget {}. Check the Windows inbound firewall rule and, for mirrored mode, hostAddressLoopback.",
                out.status,
            )),
            Err(error) => failures.push(format!("{mode} {alias} client failed: {:?}", error.kind())),
        }
    }
    network_result(&failures)
}

async fn serve_alias(
    listener: std::sync::Arc<tokio::net::TcpListener>,
    alias: &'static str,
) -> io::Result<()> {
    tokio::time::timeout(Duration::from_secs(20), async {
        let (socket, _) = listener.accept().await?;
        let mut reader = BufReader::new(socket.take(8192));
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        if !line.starts_with(&format!("GET /wisp-check/{alias} HTTP/")) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if line == "\r\n" {
                break;
            }
        }
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{alias}",
            alias.len(),
        );
        reader
            .into_inner()
            .into_inner()
            .write_all(reply.as_bytes())
            .await
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)?
}

#[tokio::test]
async fn unexpected_host_request_fails_without_echoing_the_request() {
    let listener = std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    client
        .write_all(b"GET /private-marker HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let error = serve_alias(listener, "host.docker.internal")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!error.to_string().contains("private-marker"));
}

#[tokio::test]
async fn host_endpoint_reuses_one_port_for_both_aliases() {
    let listener = std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    for alias in ["host.docker.internal", "gateway.docker.internal"] {
        let server = tokio::spawn(serve_alias(listener.clone(), alias));
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let request = format!("GET /wisp-check/{alias} HTTP/1.1\r\nHost: {alias}\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        server.await.unwrap().unwrap();
        assert_eq!(reply.split_once("\r\n\r\n").unwrap().1, alias);
    }
}

async fn check_reset(client: &Client, docker: &Docker, distro: &str) {
    assert!(distro.starts_with("wisp-test-relay-"));
    let name = wisp_platform::wsl::DistroName::new(distro).unwrap();
    assert!(wisp_platform::wsl::cli::is_registered(&name).await.unwrap());
    let run = |args: &[&str]| tokio::task::block_in_place(|| docker.run(args));
    let volume = "wisp-test-before-reset";
    let container = "wisp-test-reset-container";
    tokio::task::block_in_place(|| {
        let mut out = tar::Builder::new(Vec::new());
        offline::append(&mut out, "marker", b"before reset");
        docker.run_with_input(
            &["import", "-", "wisp-test-reset:local"],
            Some(&out.into_inner().unwrap()),
        );
    });
    run(&["volume", "create", volume]);
    run(&[
        "create",
        "--name",
        container,
        "-v",
        &format!("{volume}:/data"),
        "wisp-test-reset:local",
        "true",
    ]);

    assert!(client.reset_engine("PURGE WISP".into()).await.is_err());
    assert!(client.purge_engine("RESET WISP".into()).await.is_err());
    run(&["container", "inspect", "--format", "{{.Id}}", container]);
    run(&["volume", "inspect", "--format", "{{.Name}}", volume]);

    client.reset_engine("RESET WISP".into()).await.unwrap();
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
    for args in [
        &["ps", "--all", "--quiet"][..],
        &["image", "ls", "--all", "--quiet"],
        &["volume", "ls", "--quiet"],
    ] {
        let listing = run(args);
        assert!(listing.trim().is_empty(), "{args:?} after reset: {listing}");
    }
    run(&["volume", "create", volume]);
    assert!(
        run(&["volume", "ls", "--quiet"])
            .lines()
            .any(|v| v == volume),
    );
    client.purge_engine("PURGE WISP".into()).await.unwrap();
    assert_eq!(client.get_state().await.unwrap(), EngineState::NotInstalled);
    assert!(!wisp_platform::wsl::cli::is_registered(&name).await.unwrap());
}

fn build_big_image(docker: &Docker, integration: bool) {
    let bytes = if integration { 536870912 } else { 1073741824 };
    let context = tempfile::tempdir().unwrap();
    std::fs::write(
        context.path().join("Dockerfile"),
        format!("FROM alpine\nRUN head -c {bytes} /dev/urandom > /blob\n"),
    )
    .unwrap();
    docker.run(&["build", "-t", BIG_IMAGE, context.path().to_str().unwrap()]);
}

async fn follow_until_ready(pipe: &str) -> tokio::net::windows::named_pipe::NamedPipeClient {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match ClientOptions::new().open(format!(r"\\.\pipe\{pipe}")) {
            Ok(client) => return client,
            Err(e) => assert!(
                Instant::now() < deadline,
                "the Docker pipe did not appear: {e}",
            ),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn wsl(distro: &str, script: &str) -> Output {
    Command::new("wsl.exe")
        .args(["-d", distro, "-u", "root", "--exec", "sh", "-c", script])
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn linux_path(path: &Path) -> String {
    let path = std::fs::canonicalize(path).unwrap();
    let text = path.to_str().unwrap().trim_start_matches(r"\\?\");
    let (drive, rest) = text.split_once(':').unwrap();
    format!(
        "/mnt/{}{}",
        drive.to_ascii_lowercase(),
        rest.replace('\\', "/"),
    )
}

struct BridgeDistro(String);

impl Drop for BridgeDistro {
    fn drop(&mut self) {
        let _ = Command::new("wsl.exe")
            .args(["--terminate", &self.0])
            .stdout(Stdio::null())
            .status();
        let status = Command::new("wsl.exe")
            .args(["--unregister", &self.0])
            .stdout(Stdio::null())
            .status();
        if !status.is_ok_and(|s| s.success()) {
            eprintln!("warning: check for leftover distro {}", self.0);
        }
    }
}

/// GH-225: a Linux docker client in a second distro reaches the engine through
/// `wisp-agent wsl-bridge`, and its private binds are refused.
fn check_wsl_bridge(tarball: &Path, home: &Path, pipe: &str) {
    let name = format!("wisp-test-bridge-{}", std::process::id());
    let install = home.join("bridge-distro");
    let imported = Command::new("wsl.exe")
        .args(["--import", &name])
        .arg(&install)
        .arg(tarball)
        .args(["--version", "2"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    let distro = BridgeDistro(name);
    assert!(imported.success(), "importing the bridge distro failed");
    let enable = wsl(
        &distro.0,
        r"sed -i '/^\[interop\]/,/^\[/ s/^enabled = false/enabled = true/' /etc/wsl.conf",
    );
    assert!(enable.status.success());
    Command::new("wsl.exe")
        .args(["--terminate", &distro.0])
        .status()
        .unwrap();
    let dist = cli_dist(
        std::env::consts::ARCH,
        std::env::var_os("WISP_TEST_DIST").map(PathBuf::from),
    );
    let config = tempfile::tempdir().unwrap();
    let mut bridge = Command::new("wsl.exe")
        .args(["-d", &distro.0, "-u", "root", "--", "sh", "-c"])
        .arg(format!(
            "mkdir -m 700 /run/wisp-bridge && DOCKER_CONFIG='{}' WSLENV=DOCKER_CONFIG \
             exec /usr/local/bin/wisp-agent wsl-bridge --docker-exe '{}' \
             --socket /run/wisp-bridge/docker.sock --pipe '{}'",
            config.path().display(),
            linux_path(&dist.join("bin/docker.exe")),
            wisp_ipc::wsl_docker_pipe(pipe),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let client = "DOCKER_HOST=unix:///run/wisp-bridge/docker.sock /usr/local/bin/docker";
    let deadline = Instant::now() + Duration::from_secs(60);
    let version = loop {
        let output = wsl(
            &distro.0,
            &format!("{client} version --format '{{{{.Server.Version}}}}'"),
        );
        if output.status.success() || Instant::now() > deadline {
            break output;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let refused = wsl(
        &distro.0,
        &format!("{client} create -v /root/app:/app {BIG_IMAGE} true"),
    );
    let _ = bridge.kill();
    let _ = bridge.wait();
    assert!(
        version.status.success(),
        "docker version through the bridge failed: {}",
        String::from_utf8_lossy(&version.stderr),
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "the bridge accepted a private bind",
    );
    assert!(
        stderr.contains("inside your WSL distro"),
        "unexpected refusal: {stderr}",
    );
    println!(
        "WSL bridge serves engine {} and refuses private binds",
        String::from_utf8_lossy(&version.stdout).trim(),
    );
}

/// GH-225: the pipe the WSL bridge dials refuses binds private to a Linux client's distro,
/// while the engine socket and named volumes keep working.
fn check_wsl_client_pipe(pipe: &str) {
    let wsl = Docker::new(&wisp_ipc::wsl_docker_pipe(pipe));
    let output = wsl
        .command(&[
            "create",
            "-v",
            "/home/wisp-test/app:/app",
            BIG_IMAGE,
            "true",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "a private bind was accepted");
    assert!(
        stderr.contains("inside your WSL distro"),
        "unexpected refusal: {stderr}",
    );
    let id = wsl.run(&[
        "create",
        "-v",
        "/var/run/docker.sock:/var/run/docker.sock",
        "-v",
        "wisp-test-wsl-client:/data",
        BIG_IMAGE,
        "true",
    ]);
    wsl.run(&["rm", id.trim()]);
    wsl.run(&["volume", "rm", "wisp-test-wsl-client"]);
    println!("WSL client pipe refuses private binds and keeps the engine socket");
}

/// GH-231: needs an NVIDIA GPU with its Windows driver. `--gpus all` reaches the agent's CDI
/// device through the relay, and a container without a request gets no GPU.
fn check_gpu(docker: &Docker) {
    let devices = docker.run(&["info", "--format", "{{json .DiscoveredDevices}}"]);
    assert!(
        devices.contains("nvidia.com/gpu=all"),
        "no WSL GPU: {devices}",
    );
    docker.run(&["pull", "-q", "ubuntu:24.04"]);
    let listed = docker.run(&[
        "run",
        "--rm",
        "--gpus",
        "all",
        "ubuntu:24.04",
        "/usr/lib/wsl/lib/nvidia-smi",
        "-L",
    ]);
    assert!(
        listed.starts_with("GPU 0:"),
        "unexpected nvidia-smi output: {listed}",
    );
    docker.run(&["run", "--rm", "ubuntu:24.04", "test", "!", "-e", "/dev/dxg"]);
    println!(
        "GPU through --gpus all: {}",
        listed.lines().next().unwrap_or_default(),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, dist/bin/docker.exe and network access or an offline fixture"]
async fn docker_cli_through_the_relay_on_both_transports() {
    relay_scenario(Fixture::Relay).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires WSL 2, a bundled distro and a pinned offline rootfs"]
async fn docker_cli_wisp_runtime_in_disposable_distro() {
    assert!(std::env::var_os(TARBALL_ENV).is_some());
    relay_scenario(Fixture::Runtime).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires WSL 2, the new fast distro bundle and a pinned offline rootfs"]
async fn fast_profile_in_disposable_distro() {
    assert!(std::env::var_os(TARBALL_ENV).is_some());
    relay_scenario(Fixture::Fast).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires WISP_TEST_MSI_BIN from an administrative extraction and a pinned offline rootfs"]
async fn docker_cli_wisp_runtime_from_msi() {
    let bin = PathBuf::from(std::env::var_os("WISP_TEST_MSI_BIN").unwrap());
    assert!(bin.is_absolute());
    relay_scenario(Fixture::PackagedRuntime(bin)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires WSL 2, the offline rootfs and a distro or WISP_TEST_MSI_BIN"]
async fn compose_stop_under_windows_watch_pressure() {
    let bin = std::env::var_os("WISP_TEST_MSI_BIN").map(PathBuf::from);
    assert!(bin.as_ref().is_none_or(|path| path.is_absolute()));
    assert!(bin.is_some() || std::env::var_os(TARBALL_ENV).is_some());
    relay_scenario(Fixture::WatchPressure(bin)).await;
}

enum Fixture {
    Relay,
    Runtime,
    Fast,
    PackagedRuntime(PathBuf),
    WatchPressure(Option<PathBuf>),
}

async fn relay_scenario(fixture: Fixture) {
    let runtime_only = !matches!(fixture, Fixture::Relay);
    let fast = matches!(fixture, Fixture::Fast);
    let bin = match &fixture {
        Fixture::PackagedRuntime(bin) | Fixture::WatchPressure(Some(bin)) => Some(bin),
        _ => None,
    };
    // Keep the daemon, distro, CLI and plugins from the same package.
    let tarball = match bin {
        Some(bin) => Some(bin.join(wisp_platform::wsl::BUNDLE_FILE)),
        None => std::env::var_os(TARBALL_ENV).map(PathBuf::from),
    };
    let Some(tarball) = tarball else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let run_id = integration_run::suffix();
    let integration = run_id.is_some();
    let login = !integration && std::env::var("WISP_TEST_LOGIN").as_deref() == Ok("1");
    let reset = !integration && std::env::var("WISP_TEST_RESET").as_deref() == Ok("1");
    let home = tempfile::tempdir().unwrap();
    let rootfs = offline::rootfs();
    let interactive = !integration && console::requested();
    if runtime_only {
        assert!(
            rootfs.is_some() && !interactive,
            "set the offline rootfs and checksum",
        );
    }
    if interactive {
        assert!(rootfs.is_some(), "set the offline rootfs and checksum");
    }
    if rootfs.is_some() {
        assert!(
            (!integration || runtime_only) && !login && !reset,
            "select one relay scenario",
        );
    }
    let tarball = if !fast && (login || reset || rootfs.is_some()) {
        assert!(!(login && reset), "select one lifecycle test at a time");
        assert!(std::env::var_os("WISP_TEST_PORT_MATRIX").is_none());
        assert!(std::env::var_os("WISP_TEST_HOST_HTTP_PORT").is_none());
        let copy = home.path().join("isolated.tar.gz");
        offline::isolate(&tarball, &copy);
        copy
    } else {
        tarball
    };
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    let mut settings = relay_config(login, rootfs.is_some() && !interactive && !fast);
    if fast {
        settings.push_str(
            "[docker.daemon]\ndefault-runtime = \"wisp-crun\"\nfirewall-backend = \"nftables\"\n\
             [docker.daemon.runtimes.wisp-crun]\nruntimeType = \"io.containerd.wisp-crun.v2\"\n",
        );
    }
    std::fs::write(home.path().join("config/config.toml"), settings).unwrap();
    let suffix = run_id.unwrap_or_else(|| {
        format!(
            "{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos(),
        )
    });
    let (distro, name, pipe) = if fast {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let distro = format!(
            "wisp-test-fast-{:032x}",
            (stamp << 32) | u128::from(std::process::id()),
        );
        let marker = serde_json::json!({
            "root": home.path(),
            "id": distro.strip_prefix("wisp-test-fast-").unwrap(),
            "egress": false,
        });
        std::fs::write(home.path().join("fast-profile.json"), marker.to_string()).unwrap();
        (
            distro.clone(),
            format!("{distro}-control"),
            format!("{distro}-docker"),
        )
    } else {
        let pipe = format!("wisp-test-relay-{suffix}");
        (pipe.clone(), format!("wisp-test-relay-ipc-{suffix}"), pipe)
    };
    let endpoint = Endpoint::named(&name).unwrap();
    let test_distro = wisp_platform::wsl::DistroName::new(&distro).unwrap();
    assert!(
        !wisp_platform::wsl::cli::is_registered(&test_distro)
            .await
            .unwrap(),
    );
    let executable = bin.map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_wispd")),
        |bin| bin.join("wispd.exe"),
    );
    let mut daemon = Command::new(executable);
    daemon
        .args(login.then_some("--background"))
        .args(fast.then_some("--fast-profile"))
        .args(["--endpoint", &name])
        .env_remove("WISP_AUTOSTART_NAME")
        .env_remove("WISP_FAST_EGRESS")
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO", &distro)
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .env("WISP_DOCKER_PIPE", &pipe)
        .env("WISP_LOG", "info,wisp_agent=warn")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let (child, job) = KillOnCloseJob::spawn(daemon).unwrap();
    let guard = Guard {
        child,
        job: Some(job),
        distro,
    };
    let client = connect(&endpoint).await;

    let mut probe = follow_until_ready(&pipe).await;
    if login {
        drop(probe);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let state = client.get_state().await.unwrap();
            if state == EngineState::NotInstalled {
                break;
            }
            assert_eq!(state, EngineState::Stopped, "login started the engine");
            assert!(
                Instant::now() < deadline,
                "wispd did not finish its initial state check",
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let distro = wisp_platform::wsl::DistroName::new(&guard.distro).unwrap();
        assert!(
            !wisp_platform::wsl::cli::is_registered(&distro)
                .await
                .unwrap(),
        );
        let docker = Docker::new(&pipe);
        let containers = tokio::task::block_in_place(|| docker.run(&["ps", "--quiet"]));
        assert!(containers.trim().is_empty(), "{containers}");
        assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
        client.shutdown().await.unwrap();
        return;
    }
    let started = Instant::now();
    probe
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
        .await
        .unwrap();
    let mut status = String::new();
    BufReader::new(&mut probe)
        .read_line(&mut status)
        .await
        .unwrap();
    assert_eq!(
        status.trim(),
        "HTTP/1.1 200 OK",
        "the first request starts the engine",
    );
    eprintln!(
        "lazy start (install included) answered after {:?}",
        started.elapsed(),
    );
    drop(probe);
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);

    let docker = match bin {
        Some(bin) => Docker::from_bundle(&pipe, bin, &bin.join("cli-plugins")),
        None => Docker::new(&pipe),
    };
    if !runtime_only && (integration || rootfs.is_some()) {
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let pipe = pipe.clone();
            requests.spawn(async move { ping_p50(&pipe, 2).await });
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(result) = requests.join_next().await {
                result.unwrap();
            }
        })
        .await
        .unwrap();
    }
    if let Some(data) = rootfs {
        tokio::task::block_in_place(|| {
            docker.run_with_input(&["import", "-", "alpine:latest"], Some(&data));
            if runtime_only {
                return;
            }
            if interactive {
                console::run(&docker);
                return;
            }
            binds_and_streams(&docker, EngineTransport::Hvsocket, true);
            exec_and_compose(&docker);
            assert_eq!(
                check_build_aliases(&docker, EngineTransport::Hvsocket),
                OFFLINE_GATEWAY,
            );
        });
        if matches!(fixture, Fixture::WatchPressure(_)) {
            watch_pressure::run(&client, &docker, home.path()).await;
        } else if fast {
            runtime::fast_tasks(&client, &docker, &guard.distro).await;
        } else if runtime_only {
            runtime::run(&client, &docker, &guard.distro, &pipe).await;
        }
        if !runtime_only
            && !interactive
            && std::env::var("WISP_TEST_OFFLINE_TRANSFER").as_deref() == Ok("1")
        {
            check_dockerd_continuity(&test_distro, || {
                build_big_image(&docker, true);
                check_transfer(&docker, EngineTransport::Hvsocket, true);
            })
            .await;
        }
        client.shutdown().await.unwrap();
        if runtime_only {
            integration_run::complete();
        }
        return;
    }
    let checks = network_checks(
        integration,
        std::env::var("WISP_TEST_PORT_MATRIX").ok(),
        std::env::var("WISP_TEST_HOST_HTTP_PORT").ok().as_deref(),
    );
    run_network_checks(&checks, async |check| match check {
        NetworkCheck::Aliases => runtime_gateway(&docker).map(|_| ()),
        NetworkCheck::Loopback => ports::loopback(&docker).await,
        NetworkCheck::Matrix(requested) => {
            let mode = ports::active_mode(&test_distro, Some(requested)).await?;
            ports::check(&docker, &mode).await
        }
        NetworkCheck::HostHttp(port) => {
            let mode = ports::active_mode(&test_distro, None).await?;
            check_host_http(&docker, *port, &mode).await
        }
        NetworkCheck::InvalidHostPort => {
            Err("WISP_TEST_HOST_HTTP_PORT must be a port number from 0 to 65535".into())
        }
    })
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    if reset {
        check_reset(&client, &docker, &guard.distro).await;
    }
    if reset || (!integration && !checks.is_empty()) {
        client.shutdown().await.unwrap();
        return;
    }
    let docker_ref = &docker;
    if integration && std::env::var("WISP_TEST_GPU").as_deref() == Ok("1") {
        tokio::task::block_in_place(|| check_gpu(docker_ref));
    }
    if integration {
        check_dockerd_continuity(&test_distro, || {
            build_big_image(docker_ref, true);
            check_wsl_client_pipe(&pipe);
            suite(docker_ref, EngineTransport::Hvsocket, true);
        })
        .await;
        tokio::task::block_in_place(|| check_wsl_bridge(&tarball, home.path(), &pipe));
        client.shutdown().await.unwrap();
        integration_run::complete();
        return;
    }
    tokio::task::block_in_place(|| build_big_image(docker_ref, false));

    let debug = || {
        tokio::task::block_in_place(|| docker_ref.run(&["info", "--format", "{{.Debug}}"]))
            .trim()
            .to_owned()
    };
    assert_eq!(debug(), "false");
    let mut config = client.get_config().await.unwrap();
    config.docker.daemon.debug = Some(true);
    client.set_config(config).await.unwrap();
    let applied = Instant::now();
    while debug() != "true" {
        assert!(
            applied.elapsed() < Duration::from_secs(20),
            "a reloadable daemon.json change reaches the running engine",
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eprintln!("debug=true applied live after {:?}", applied.elapsed());

    for transport in [EngineTransport::Hvsocket, EngineTransport::Stdio] {
        let mut config = client.get_config().await.unwrap();
        if config.engine.transport != transport {
            config.engine.transport = transport;
            client.set_config(config).await.unwrap();
            client.restart_engine().await.unwrap();
        }
        tokio::task::block_in_place(|| suite(docker_ref, transport, false));
        let p50 = ping_p50(&pipe, 500).await;
        eprintln!("[{transport:?}] GET /_ping keep-alive p50 through the relay: {p50:?}");
    }
    tokio::task::block_in_place(|| docker_ref.run(&["rmi", BIG_IMAGE]));
    client.shutdown().await.unwrap();
}
