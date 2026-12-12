//! GH-26 end to end: the bundled docker CLI talks to wispd's Docker pipe, which relays to the
//! engine in a disposable distro, over both transports.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

#[path = "relay_wsl/console.rs"]
mod console;
#[path = "../../../tests/integration/run.rs"]
mod integration_run;
#[path = "../../../tests/integration/offline.rs"]
mod offline;
#[path = "relay_wsl/ports.rs"]
mod ports;

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::ClientOptions,
};
use wisp_core::{EngineState, config::EngineTransport};
use wisp_ipc::{Client, Endpoint, PeerInfo};
use wisp_platform::wsl::KillOnCloseJob;

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const CONFIG: &str = "[resources]\nmemory_max = \"2GiB\"\n";
const BIG_IMAGE: &str = "wisp-test-relay-big:latest";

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
        let config = tempfile::tempdir().unwrap();
        let plugins = config.path().join("cli-plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        for plugin in ["docker-buildx.exe", "docker-compose.exe"] {
            std::fs::copy(dist.join("cli-plugins").join(plugin), plugins.join(plugin)).unwrap();
        }
        Self {
            exe: dist.join("bin/docker.exe"),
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

fn check_build_aliases(docker: &Docker, transport: EngineTransport) {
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
    let during_build = docker.run(&["run", "--rm", &tag, "cat", "/build-hosts"]);
    let runtime = docker.run(&["run", "--rm", &tag, "cat", "/etc/hosts"]);
    for alias in ["host.docker.internal", "gateway.docker.internal"] {
        assert_eq!(
            mapped_host(&during_build, alias),
            mapped_host(&runtime, alias),
            "{alias}",
        );
    }
    docker.run(&["rmi", &tag]);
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

fn mapped_host(hosts: &str, name: &str) -> std::net::Ipv4Addr {
    hosts
        .lines()
        .find_map(|line| {
            let mut fields = line.split('#').next()?.split_whitespace();
            let address = fields.next()?;
            if fields.any(|field| field == name) {
                address.parse().ok()
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("missing IPv4 mapping for {name} in {hosts}"))
}

#[test]
fn host_mapping_matches_a_whole_alias() {
    let hosts = "10.1.1.9 host.docker.internal.test # host.docker.internal\n192.168.3.1\tgateway.docker.internal host.docker.internal\n";
    for alias in ["host.docker.internal", "gateway.docker.internal"] {
        assert_eq!(mapped_host(hosts, alias).octets(), [192, 168, 3, 1]);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum NetworkCheck {
    Loopback,
    Matrix(String),
    HostHttp(u16),
}

fn network_checks(integration: bool, mode: Option<String>, port: Option<u16>) -> Vec<NetworkCheck> {
    let mut checks = Vec::new();
    if let Some(mode) = mode {
        checks.push(NetworkCheck::Matrix(mode));
    } else if integration {
        checks.push(NetworkCheck::Loopback);
    }
    if let Some(port) = port {
        checks.push(NetworkCheck::HostHttp(port));
    }
    checks
}

#[test]
fn matrix_and_host_http_run_together_in_both_scenarios() {
    for integration in [false, true] {
        assert_eq!(
            network_checks(integration, Some("nat".into()), Some(8080)),
            [
                NetworkCheck::Matrix("nat".into()),
                NetworkCheck::HostHttp(8080)
            ],
        );
    }
    assert_eq!(network_checks(true, None, None), [NetworkCheck::Loopback]);
    assert!(network_checks(false, None, None).is_empty());
}

fn network_result(failures: &[String]) -> Result<(), String> {
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

async fn run_network_checks(
    checks: &[NetworkCheck],
    mut run: impl AsyncFnMut(&NetworkCheck) -> Result<(), String>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    for check in checks {
        if let Err(error) = run(check).await {
            eprintln!("{check:?} FAIL {error}");
            failures.push(format!("{check:?}: {error}"));
        }
    }
    network_result(&failures)
}

#[tokio::test]
async fn failed_matrix_still_runs_host_http_and_preserves_each_failure() {
    let checks = network_checks(false, Some("nat".into()), Some(8080));
    for host_fails in [false, true] {
        let mut attempted = false;
        let error = run_network_checks(&checks, async |check| match check {
            NetworkCheck::Matrix(_) => Err("nat ::1 udp timed out".into()),
            NetworkCheck::HostHttp(8080) => {
                attempted = true;
                if host_fails {
                    Err("host refused".into())
                } else {
                    Ok(())
                }
            }
            _ => panic!("unexpected check"),
        })
        .await
        .unwrap_err();
        assert!(attempted);
        assert!(error.contains("nat ::1 udp timed out"));
        assert_eq!(error.contains("host refused"), host_fails);
    }
}

async fn check_host_http(docker: &Docker, port: u16, mode: &str) -> Result<(), String> {
    let hosts =
        tokio::task::block_in_place(|| docker.run(&["run", "--rm", "alpine", "cat", "/etc/hosts"]));
    let address = mapped_host(&hosts, "host.docker.internal");
    assert_eq!(address, mapped_host(&hosts, "gateway.docker.internal"));
    assert!(!address.is_unspecified() && !address.is_loopback() && !address.is_multicast());
    let listener = tokio::net::TcpListener::bind((address, port))
        .await
        .map_err(|error| format!("{mode} cannot bind {address}:{port}: {error}"))?;
    let bound = listener.local_addr().unwrap();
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
        let served = server.await;
        match output {
            Ok(out) if matches!(served, Ok(Ok(()))) && out.status.success() && out.stdout == alias.as_bytes() => {
                eprintln!("{mode} {alias} PASS via {bound}");
            }
            Ok(out) => failures.push(format!(
                "{mode} cannot verify {url} through {bound}. Server {served:?}, wget {}. Check the Windows inbound firewall rule and, for mirrored mode, hostAddressLoopback. {}",
                out.status,
                String::from_utf8_lossy(&out.stderr),
            )),
            Err(error) => failures.push(format!("{mode} {alias} client failed: {error}")),
        }
    }
    network_result(&failures)
}

async fn serve_alias(
    listener: std::sync::Arc<tokio::net::TcpListener>,
    alias: &'static str,
) -> Result<(), tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(20), async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket.take(8192));
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(
            line.starts_with(&format!("GET /wisp-check/{alias} HTTP/")),
            "{line}",
        );
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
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
            .unwrap();
    })
    .await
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, dist/bin/docker.exe and network access or an offline fixture"]
async fn docker_cli_through_the_relay_on_both_transports() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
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
    if interactive {
        assert!(rootfs.is_some(), "set the offline rootfs and checksum");
    }
    if rootfs.is_some() {
        assert!(
            !integration && !login && !reset,
            "select one relay scenario",
        );
    }
    let tarball = if login || reset || rootfs.is_some() {
        assert!(!(login && reset), "select one lifecycle test at a time");
        assert!(std::env::var_os("WISP_TEST_PORT_MATRIX").is_none());
        assert!(std::env::var_os("WISP_TEST_HOST_HTTP_PORT").is_none());
        let copy = home.path().join("isolated.tar.gz");
        offline::isolate(Path::new(&tarball), &copy);
        copy
    } else {
        PathBuf::from(tarball)
    };
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/config.toml"),
        format!("{CONFIG}[general]\nstart_at_login = {login}\n[engine]\nstart_at_login = false\nlazy_start = true\ntransport = \"hvsocket\"\n"),
    )
    .unwrap();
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
    let name = format!("wisp-test-relay-ipc-{suffix}");
    let pipe = format!("wisp-test-relay-{suffix}");
    let distro = format!("wisp-test-relay-{suffix}");
    let endpoint = Endpoint::named(&name).unwrap();
    let test_distro = wisp_platform::wsl::DistroName::new(&distro).unwrap();
    assert!(
        !wisp_platform::wsl::cli::is_registered(&test_distro)
            .await
            .unwrap(),
    );
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_wispd"));
    daemon
        .args(login.then_some("--background"))
        .args(["--endpoint", &name])
        .env_remove("WISP_AUTOSTART_NAME")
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

    let docker = Docker::new(&pipe);
    if integration || rootfs.is_some() {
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
            if interactive {
                console::run(&docker);
                return;
            }
            binds_and_streams(&docker, EngineTransport::Hvsocket, true);
            exec_and_compose(&docker);
            check_build_aliases(&docker, EngineTransport::Hvsocket);
        });
        if !interactive && std::env::var("WISP_TEST_OFFLINE_TRANSFER").as_deref() == Ok("1") {
            check_dockerd_continuity(&test_distro, || {
                build_big_image(&docker, true);
                check_transfer(&docker, EngineTransport::Hvsocket, true);
            })
            .await;
        }
        client.shutdown().await.unwrap();
        return;
    }
    if integration {
        let listing = tokio::task::block_in_place(|| {
            docker.run(&["run", "--rm", "alpine", "cat", "/etc/hosts"])
        });
        assert_eq!(
            mapped_host(&listing, "host.docker.internal"),
            mapped_host(&listing, "gateway.docker.internal"),
        );
    }
    let checks = network_checks(
        integration,
        std::env::var("WISP_TEST_PORT_MATRIX").ok(),
        std::env::var("WISP_TEST_HOST_HTTP_PORT")
            .ok()
            .map(|port| port.parse().unwrap()),
    );
    run_network_checks(&checks, async |check| match check {
        NetworkCheck::Loopback => ports::loopback(&docker).await,
        NetworkCheck::Matrix(requested) => {
            let mode = ports::active_mode(&test_distro, Some(requested)).await?;
            ports::check(&docker, &mode).await
        }
        NetworkCheck::HostHttp(port) => {
            let mode = ports::active_mode(&test_distro, None).await?;
            check_host_http(&docker, *port, &mode).await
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
    if integration {
        check_dockerd_continuity(&test_distro, || {
            build_big_image(docker_ref, true);
            suite(docker_ref, EngineTransport::Hvsocket, true);
        })
        .await;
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
