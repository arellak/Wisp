//! GH-24 acceptance: install, start, Docker API through the transport, stop, upgrade, start,
//! with a volume that survives the upgrade. Runs the real wisp-agent from the distro tarball.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

#[path = "../../../tests/integration/run.rs"]
mod integration_run;

use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use wisp_agent_proto::{EngineSettings, Limits};
use wisp_core::{EngineState, Paths, config::EngineTransport};
use wisp_platform::{
    EngineHost,
    engine::{AgentSettings, CarrierConnector, Installed, Supervisor, Timeouts, TransportKind},
    wsl::{self, DistroName, WslBackend, WslBackendConfig, cli},
};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const VOLUME: &str = "wisp-test-keep";

struct Cleanup(DistroName);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let listed = Command::new("wsl.exe")
            .args(["--list", "--quiet"])
            .env("WSL_UTF8", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let names = wsl::parse_distro_list(&wsl::decode_output(&listed.stdout));
        if names.iter().any(|name| name == self.0.as_str()) {
            let _ = Command::new("wsl.exe")
                .args(["--unregister", self.0.as_str()])
                .stdout(Stdio::null())
                .status();
            eprintln!("unregistered {}", self.0);
        }
    }
}

fn settings(transport: EngineTransport) -> AgentSettings {
    AgentSettings {
        transport,
        engine: EngineSettings {
            limits: Limits {
                memory_max: Some(2 << 30),
                swap_max: Some(0),
                ..Limits::default()
            },
            ..EngineSettings::default()
        },
        resources: None,
        host_gateway: false,
    }
}

struct Response {
    status: u16,
    body: String,
}

async fn call<H: EngineHost>(engine: &H, method: &str, path: &str, body: &str) -> Response {
    let transport = engine
        .transport()
        .expect("a running engine has a transport");
    let mut stream = transport.connect().await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut raw))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    Response {
        status,
        body: body.to_owned(),
    }
}

async fn read_ping(stream: &mut (impl AsyncRead + Unpin), buf: &mut [u8]) -> io::Result<()> {
    let mut read = 0;
    while read < buf.len() {
        let count = stream.read(&mut buf[read..]).await?;
        if count == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        read += count;
        let reply = &buf[..read];
        if reply.ends_with(b"OK") && reply.windows(4).any(|w| w == b"\r\n\r\n") {
            return Ok(());
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "oversized ping"))
}

#[tokio::test]
async fn incomplete_ping_fails_without_spinning() {
    let mut buf = [0; 4096];
    let mut partial = &b"HTTP/1.1 200 OK\r\n\r\n"[..];
    assert_eq!(
        read_ping(&mut partial, &mut buf).await.unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof,
    );
    let mut oversized = &[b'x'; 4096][..];
    assert_eq!(
        read_ping(&mut oversized, &mut buf)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData,
    );
    let mut complete = &b"HTTP/1.1 200 OK\r\n\r\nOK"[..];
    read_ping(&mut complete, &mut buf).await.unwrap();
}

/// Keep-alive `GET /_ping` straight over the transport, the baseline for the relay (GH-26).
async fn ping_p50<H: EngineHost>(engine: &H, count: usize) -> Duration {
    let mut stream = engine.transport().unwrap().connect().await.unwrap();
    let mut samples = Vec::with_capacity(count);
    let mut buf = vec![0; 4096];
    for _ in 0..count {
        let started = Instant::now();
        stream
            .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), read_ping(&mut stream, &mut buf))
            .await
            .unwrap()
            .unwrap();
        samples.push(started.elapsed());
    }
    samples.sort();
    samples[count / 2]
}

fn unique_distro() -> DistroName {
    if let Some(suffix) = integration_run::suffix() {
        return DistroName::new(&format!("wisp-test-accept-{suffix}")).unwrap();
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    DistroName::new(&format!(
        "wisp-test-accept-{}-{nanos:x}",
        std::process::id(),
    ))
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL 2 and a distro tarball in WISP_TEST_DISTRO_TARBALL"]
async fn install_start_docker_stop_upgrade_start() {
    lifecycle(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL --compact, WISP_TEST_DISTRO_TARBALL and WISP_TEST_MOVE_CLI"]
async fn move_engine_disk_then_upgrade() {
    let cli = PathBuf::from(std::env::var_os("WISP_TEST_MOVE_CLI").unwrap());
    assert!(cli.is_absolute() && cli.is_file());
    lifecycle(Some(&cli)).await;
}

async fn relocate(cli_exe: &Path, home: &Path, distro: &DistroName, target: &Path) {
    assert!(distro.is_test());
    let paths = Paths::under(home.to_owned(), home.join("resources"));
    wsl::ensure_managed(distro, &paths.distro_dir()).unwrap();
    // WSL 3.0.5 detaches even a sparse disk before refusing to compact it.
    if let Err(error) = cli::compact(distro).await {
        assert!(error.has_code("ERROR_VIRTUAL_DISK_LIMITATION"), "{error}");
    }
    let output = Command::new(cli_exe)
        .args(["disk", "move"])
        .arg(target)
        .env("WISP_HOME", home)
        .env("WISP_DISTRO", distro.as_str())
        .env("WISP_IPC_ENDPOINT", distro.as_str())
        .env("WISP_DOCKER_PIPE", format!("{distro}-docker"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "disk move failed: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(!paths.distro_dir().join("ext4.vhdx").try_exists().unwrap());
    assert!(target.join("ext4.vhdx").is_file());
    wsl::ensure_managed(distro, target).unwrap();
    let record = paths.state_dir().join(format!("{distro}.location"));
    let saved = std::fs::read_to_string(record).unwrap();
    assert_eq!(saved.lines().count(), 1);
    assert!(wsl::same_dir(Path::new(saved.trim_end()), target));
    eprintln!("moved {} to {}", home.display(), target.display());
}

async fn lifecycle(move_cli: Option<&Path>) {
    let Some(tarball) = std::env::var_os(TARBALL_ENV).map(PathBuf::from) else {
        assert!(move_cli.is_none(), "set {TARBALL_ENV} to the distro bundle");
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let distro = unique_distro();
    assert!(!cli::is_registered(&distro).await.unwrap());
    let home = tempfile::tempdir().unwrap();
    let destination =
        move_cli.map(|_| tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap());
    let cleanup = Cleanup(distro.clone());
    let paths = Paths::under(home.path().to_path_buf(), home.path().join("resources"));
    let current = Arc::new(Mutex::new(settings(EngineTransport::Auto)));
    let isolated = std::env::var("WISP_TEST_ISOLATED_NETWORK").as_deref() == Ok("1");
    let supervisor = || {
        let mut config = WslBackendConfig::new(distro.clone(), &paths).unwrap();
        config.bundle = tarball.clone();
        if move_cli.is_some() || isolated {
            config.agent_program = "/usr/bin/unshare".to_owned();
            config.agent_args = vec![
                "-n".to_owned(),
                wsl::AGENT_PROGRAM.to_owned(),
                "serve".to_owned(),
            ];
        }
        let connector = CarrierConnector::with_source({
            let current = current.clone();
            move || current.lock().unwrap().clone()
        });
        Supervisor::new(WslBackend::new(config, connector), Timeouts::default())
    };
    let mut engine = supervisor();

    let started = Instant::now();
    engine.start().await.unwrap();
    eprintln!("install and first start took {:?}", started.elapsed());
    assert_eq!(engine.state(), EngineState::Running);
    let kind = engine.transport().unwrap().kind();
    eprintln!("transport: {kind}");
    let version = call(&engine, "GET", "/version", "").await;
    assert_eq!(version.status, 200, "{}", version.body);
    assert!(version.body.contains("\"ApiVersion\""), "{}", version.body);
    eprintln!("docker version: {}", version.body);
    if !isolated {
        eprintln!(
            "[{kind}] GET /_ping keep-alive p50: {:?}",
            ping_p50(&engine, 500).await,
        );
    }

    let created = call(
        &engine,
        "POST",
        "/volumes/create",
        &format!(r#"{{"Name":"{VOLUME}"}}"#),
    )
    .await;
    assert_eq!(created.status, 201, "{}", created.body);
    let marker = format!("echo kept > /var/lib/docker/volumes/{VOLUME}/_data/marker");
    cli::exec(&distro, "/bin/sh", &["-c", marker.as_str()])
        .await
        .unwrap();

    let started = Instant::now();
    engine.stop().await.unwrap();
    eprintln!("stop took {:?}", started.elapsed());
    assert_eq!(engine.state(), EngineState::Stopped);
    if let (Some(exe), Some(dir)) = (move_cli, &destination) {
        drop(engine);
        relocate(exe, home.path(), &distro, &dir.path().join("moved disk")).await;
        engine = supervisor();
    }

    cli::exec(
        &distro,
        "/bin/sh",
        &[
            "-c",
            "sed -i 's/^WISP_DISTRO_VERSION=.*/WISP_DISTRO_VERSION=0.0.0-old/' /etc/wisp-release",
        ],
    )
    .await
    .unwrap();
    assert!(matches!(
        engine.ensure_installed().await.unwrap(),
        Installed::Upgraded { .. },
    ));

    *current.lock().unwrap() = settings(EngineTransport::Stdio);
    let started = Instant::now();
    engine.start().await.unwrap();
    eprintln!("start after the upgrade took {:?}", started.elapsed());
    assert_eq!(engine.transport().unwrap().kind(), TransportKind::StdioMux);
    let volume = call(&engine, "GET", &format!("/volumes/{VOLUME}"), "").await;
    assert_eq!(
        volume.status, 200,
        "the volume survives the upgrade: {}",
        volume.body,
    );
    let marker = cli::exec(
        &distro,
        "/bin/cat",
        &[format!("/var/lib/docker/volumes/{VOLUME}/_data/marker")],
    )
    .await
    .unwrap();
    assert_eq!(marker.trim(), "kept");
    let version = call(&engine, "GET", "/version", "").await;
    assert_eq!(version.status, 200);
    if isolated {
        let info = cli::exec(
            &distro,
            "/usr/local/bin/docker",
            &[
                "info",
                "--format",
                "{{.DefaultRuntime}} {{range $key, $_ := .Runtimes}}{{$key}} {{end}}",
            ],
        )
        .await
        .unwrap();
        let mut names = info.split_whitespace();
        assert_eq!(names.next(), Some("runc"), "{info}");
        let names = names.collect::<Vec<_>>();
        assert!(names.contains(&"wisp"), "{info}");
        assert!(names.contains(&"crun"), "{info}");
        let crun = cli::exec(&distro, "/usr/local/bin/crun", &["--version"])
            .await
            .unwrap();
        assert!(crun.starts_with("crun version "), "{crun}");
        assert!(crun.split_whitespace().any(|s| s == "+SECCOMP"), "{crun}");
        let runtime = cli::exec(
            &distro,
            "/usr/local/bin/containerd-shim-wisp-v2",
            &["--version"],
        )
        .await
        .unwrap();
        assert_eq!(
            runtime.trim(),
            concat!("containerd-shim-wisp-v2 ", env!("CARGO_PKG_VERSION")),
        );
    } else {
        eprintln!(
            "[stdio] GET /_ping keep-alive p50: {:?}",
            ping_p50(&engine, 500).await,
        );
    }

    engine.stop().await.unwrap();
    assert_eq!(engine.state(), EngineState::Stopped);
    drop(cleanup);
    assert!(!cli::is_registered(&distro).await.unwrap());
    if move_cli.is_none() {
        integration_run::complete();
    }
}
