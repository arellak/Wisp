//! GH-24 acceptance: install, start, Docker API through the transport, stop, upgrade, start,
//! with a volume that survives the upgrade. Runs the real wisp-agent from the distro tarball.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

#[path = "../../../tests/integration/run.rs"]
mod integration_run;

use std::{
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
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

/// Keep-alive `GET /_ping` straight over the transport, the baseline for the relay (#26).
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
        let mut read = 0;
        loop {
            read += stream.read(&mut buf[read..]).await.unwrap();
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
    let Some(tarball) = std::env::var_os(TARBALL_ENV).map(PathBuf::from) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let distro = unique_distro();
    assert!(!cli::is_registered(&distro).await.unwrap());
    let _cleanup = Cleanup(distro.clone());
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf(), home.path().join("resources"));
    let config = WslBackendConfig {
        bundle: tarball,
        ..WslBackendConfig::new(distro.clone(), &paths).unwrap()
    };
    let current = Arc::new(Mutex::new(settings(EngineTransport::Auto)));
    let connector = CarrierConnector::with_source({
        let current = current.clone();
        move || current.lock().unwrap().clone()
    });
    let engine = Supervisor::new(WslBackend::new(config, connector), Timeouts::default());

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
    eprintln!(
        "[{kind}] GET /_ping keep-alive p50: {:?}",
        ping_p50(&engine, 500).await,
    );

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
    eprintln!(
        "[stdio] GET /_ping keep-alive p50: {:?}",
        ping_p50(&engine, 500).await,
    );

    engine.stop().await.unwrap();
    assert_eq!(engine.state(), EngineState::Stopped);
    integration_run::complete();
}
