#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use wisp_core::{EngineState, ErrorCode, HasErrorCode, Paths};
use wisp_platform::{
    EngineHost, HostError,
    engine::{
        AgentError, AgentPhase, AgentSettings, Backend, CarrierConnector, Installed, Supervisor,
        Timeouts,
    },
    wsl::{self, DistroName, WslAnchor, WslBackend, WslBackendConfig, cli},
};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const HELPER_ENV: &str = "WISP_TEST_ANCHOR_HELPER";
const PID_PREFIX: &str = "ANCHOR_PID=";
const MARKER: &str = "/var/lib/docker/volumes/wisp-test-backend/marker";
const STALE: &str = "/usr/bin/wisp-test-stale";
const UNLISTED: &str = "/root/wisp-test-unlisted";

fn unique_distro() -> DistroName {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    DistroName::new(&format!(
        "wisp-test-backend-{}-{nanos:x}",
        std::process::id(),
    ))
    .unwrap()
}

struct Cleanup {
    distro: DistroName,
    helper: Option<Child>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(helper) = &mut self.helper {
            let _ = helper.kill();
            let _ = helper.wait();
        }
        if registered(&self.distro) {
            let status = wsl_std(&["--unregister", self.distro.as_str()]);
            eprintln!("unregistered {}: {status}", self.distro);
        }
    }
}

fn wsl_std(args: &[&str]) -> String {
    let output = Command::new("wsl.exe")
        .args(args)
        .env("WSL_UTF8", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    wsl::decode_output(&output.stdout)
}

fn registered(distro: &DistroName) -> bool {
    wsl::parse_distro_list(&wsl_std(&["--list", "--quiet"]))
        .iter()
        .any(|name| name == distro.as_str())
}

fn running(distro: &DistroName) -> bool {
    wsl::parse_distro_list(&wsl_std(&["--list", "--running", "--quiet"]))
        .iter()
        .any(|name| name == distro.as_str())
}

fn process_alive(pid: u32) -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
}

async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) -> Duration {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "{what} within {limit:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    started.elapsed()
}

fn config(distro: &DistroName, home: &tempfile::TempDir, tarball: PathBuf) -> WslBackendConfig {
    let paths = Paths::under(home.path().to_path_buf(), home.path().join("resources"));
    WslBackendConfig {
        bundle: tarball,
        agent_program: "/bin/sleep".to_owned(),
        agent_args: vec!["600".to_owned()],
        ..WslBackendConfig::new(distro.clone(), &paths).unwrap()
    }
}

#[tokio::test]
#[ignore = "needs WSL 2 and a distro tarball in WISP_TEST_DISTRO_TARBALL"]
async fn move_stopped_disk_keeps_the_marker_and_updates_the_backend() {
    check_move(true).await;
}

#[tokio::test]
#[ignore = "needs WSL 2 and a fresh distro archive in WISP_TEST_DISTRO_TARBALL"]
async fn move_before_first_boot_keeps_the_registered_disk_and_data() {
    check_move(false).await;
}

async fn check_move(boot_first: bool) {
    let Some(tarball) = std::env::var_os(TARBALL_ENV).map(PathBuf::from) else {
        eprintln!("skipped: set {TARBALL_ENV} to a distro tarball");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_owned(), home.path().join("resources"));
    let distro = unique_distro();
    assert!(!cli::is_registered(&distro).await.unwrap());
    let cleanup = Cleanup {
        distro: distro.clone(),
        helper: None,
    };
    let source = paths.distro_dir();
    std::fs::create_dir_all(&source).unwrap();
    cli::import(&distro, &source, &tarball).await.unwrap();
    let target = home.path().join("moved disk");
    if boot_first {
        cli::exec(
            &distro,
            "/bin/sh",
            &["-c", "echo retained > /root/move-marker"],
        )
        .await
        .unwrap();
        assert!(matches!(
            wsl::move_disk(&paths, &distro, &target).await,
            Err(wsl::MoveError::Running),
        ));
        cli::terminate(&distro).await.unwrap();
    }
    assert!(!running(&distro));
    let expected = match wsl::move_disk(&paths, &distro, &target).await {
        Ok(()) => {
            assert!(!source.join("ext4.vhdx").exists());
            eprintln!("WSL moved the disk");
            target
        }
        Err(wsl::MoveError::Attached(path)) => {
            assert!(wsl::same_dir(&path, &source));
            assert!(!target.join("ext4.vhdx").exists());
            eprintln!("WSL kept the disk attached. Checking recovery only.");
            source
        }
        Err(error) => panic!("unexpected move failure: {error}"),
    };
    let recorded =
        std::fs::read_to_string(paths.state_dir().join(format!("{distro}.location"))).unwrap();
    assert_eq!(recorded.lines().count(), 1, "unfinished move intent");
    assert!(wsl::same_dir(
        std::path::Path::new(recorded.trim_end()),
        &expected
    ));
    let config = WslBackendConfig::new(distro.clone(), &paths).unwrap();
    assert!(wsl::same_dir(&config.install_dir, &expected));
    let backend = WslBackend::new(config, CarrierConnector::new(AgentSettings::default()));
    assert!(backend.is_installed().await.unwrap());
    assert!(backend.disk().path().unwrap().unwrap().is_file());
    if boot_first {
        let marker = cli::exec(&distro, "/bin/cat", &["/root/move-marker"])
            .await
            .unwrap();
        assert_eq!(marker.trim(), "retained");
    } else {
        let release = cli::exec(&distro, "/bin/cat", &["/etc/alpine-release"])
            .await
            .unwrap();
        assert!(!release.trim().is_empty());
    }
    drop(cleanup);
    assert!(!registered(&distro));
}

/// Runs in a child process: starts an anchor in a kill-on-close job and waits to be killed.
#[tokio::test]
#[ignore = "helper for install_upgrade_anchor_and_terminate"]
async fn anchor_helper() {
    let Ok(name) = std::env::var(HELPER_ENV) else {
        return;
    };
    let distro = DistroName::new(&name).unwrap();
    let (anchor, _io) = WslAnchor::spawn(&distro, "/bin/sleep", &["600".to_owned()]).unwrap();
    println!("{PID_PREFIX}{}", anchor.id().unwrap());
    tokio::time::sleep(Duration::from_secs(600)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL 2 and a distro tarball in WISP_TEST_DISTRO_TARBALL"]
async fn install_upgrade_anchor_and_terminate() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV).map(PathBuf::from) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let distro = unique_distro();
    let mut cleanup = Cleanup {
        distro: distro.clone(),
        helper: None,
    };
    if registered(&distro) {
        cli::unregister_test_distro(&distro).await.unwrap();
    }
    let home = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new(
        WslBackend::new(
            config(&distro, &home, tarball.clone()),
            CarrierConnector::new(AgentSettings::default()),
        ),
        Timeouts {
            handshake: Duration::from_secs(5),
            ..Timeouts::default()
        },
    );

    assert_eq!(supervisor.refresh().await, EngineState::NotInstalled);
    let started = Instant::now();
    assert_eq!(
        supervisor.ensure_installed().await.unwrap(),
        Installed::Fresh,
    );
    eprintln!("install took {:?}", started.elapsed());
    assert!(registered(&distro));
    assert!(home.path().join("data/distro/ext4.vhdx").is_file());
    let bundled = supervisor
        .backend()
        .bundled_release()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        supervisor.ensure_installed().await.unwrap(),
        Installed::Current(bundled.clone()),
    );

    let elsewhere = tempfile::tempdir().unwrap();
    let foreign = Supervisor::new(
        WslBackend::new(
            config(&distro, &elsewhere, tarball.clone()),
            CarrierConnector::new(AgentSettings::default()),
        ),
        Timeouts::default(),
    );
    assert_eq!(
        foreign.backend().is_installed().await.unwrap_err().code(),
        ErrorCode::Conflict,
    );
    let err = foreign.start().await.unwrap_err();
    assert!(
        matches!(err, HostError::Wsl(wsl::WslError::NotManaged { .. })),
        "{err}",
    );
    eprintln!("{err}");

    let files = cli::exec(&distro, "/bin/cat", &["/usr/lib/wisp/image-files"])
        .await
        .unwrap();
    assert!(
        files
            .lines()
            .any(|line| line == "/usr/local/bin/wisp-agent"),
    );
    let prepare = format!(
        "set -eu; mkdir -p {dir}; echo keep > {MARKER}; \
         echo stale > {STALE}; echo {STALE} >> /usr/lib/wisp/image-files; echo keep > {UNLISTED}; \
         sed -i 's/^WISP_DISTRO_VERSION=.*/WISP_DISTRO_VERSION=0.0.0-old/' /etc/wisp-release",
        dir = MARKER.rsplit_once('/').unwrap().0,
    );
    cli::exec(&distro, "/bin/sh", &["-c", prepare.as_str()])
        .await
        .unwrap();

    let image = std::fs::File::open(&tarball).unwrap();
    cli::exec_with_stdin(&distro, "/bin/sh", &["-c", wsl::UPGRADE_EXTRACT], image)
        .await
        .unwrap();
    let release = supervisor.backend().installed_release().await.unwrap();
    assert_eq!(
        release.unwrap().version(),
        "0.0.0-old",
        "an upgrade interrupted after extracting must still look outdated",
    );

    let started = Instant::now();
    match supervisor.ensure_installed().await.unwrap() {
        Installed::Upgraded {
            from: Some(from),
            to,
        } => {
            assert_eq!(from.version(), "0.0.0-old");
            assert_eq!(to, bundled);
        }
        other => panic!("expected an upgrade, got {other:?}"),
    }
    eprintln!("upgrade took {:?}", started.elapsed());
    let marker = cli::exec(&distro, "/bin/cat", &[MARKER]).await.unwrap();
    assert_eq!(marker.trim(), "keep");
    let check = format!("test ! -e {STALE} && cat {UNLISTED}");
    let unlisted = cli::exec(&distro, "/bin/sh", &["-c", check.as_str()])
        .await
        .unwrap();
    assert_eq!(unlisted.trim(), "keep");
    assert_eq!(
        supervisor.ensure_installed().await.unwrap(),
        Installed::Current(bundled.clone()),
    );
    cli::terminate(&distro).await.unwrap();

    let mut helper = Command::new(std::env::current_exe().unwrap())
        .args(["anchor_helper", "--exact", "--ignored", "--nocapture"])
        .env(HELPER_ENV, distro.as_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = helper.stdout.take().unwrap();
    cleanup.helper = Some(helper);
    let pid: u32 = BufReader::new(stdout)
        .lines()
        .map(Result::unwrap)
        .find_map(|line| line.strip_prefix(PID_PREFIX).map(str::to_owned))
        .unwrap()
        .parse()
        .unwrap();
    wait_until(
        "the anchor starts the distro",
        Duration::from_secs(60),
        || running(&distro),
    )
    .await;
    assert!(process_alive(pid));
    let mut helper = cleanup.helper.take().unwrap();
    helper.kill().unwrap();
    helper.wait().unwrap();
    let gone = wait_until(
        "wsl.exe dies with its parent",
        Duration::from_secs(10),
        || !process_alive(pid),
    )
    .await;
    eprintln!("wsl.exe {pid} exited {gone:?} after its parent was killed");
    let idle = wait_until(
        "the distro stops after its anchor died",
        Duration::from_secs(120),
        || !running(&distro),
    )
    .await;
    eprintln!("the distro stopped {idle:?} after the anchor died");

    let err = supervisor.start().await.unwrap_err();
    assert!(
        matches!(
            err,
            HostError::Agent(AgentError::Timeout {
                phase: AgentPhase::Handshake,
                ..
            }),
        ),
        "{err}",
    );
    assert_eq!(err.code(), ErrorCode::EngineStartTimeout);
    assert!(!running(&distro), "a failed start halts the distro");
    supervisor.stop().await.unwrap();
    assert_eq!(supervisor.state(), EngineState::Stopped);

    drop(cleanup);
    assert!(!registered(&distro));
}
