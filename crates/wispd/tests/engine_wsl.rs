#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use wisp_core::EngineState;
use wisp_ipc::{Client, Endpoint, Event, PeerInfo, Topic};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const CONFIG: &str = "[resources]\nmemory_max = \"2GiB\"\n";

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL 2 and a distro tarball in WISP_TEST_DISTRO_TARBALL"]
async fn start_installs_the_distro_runs_the_agent_and_publishes_states() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(home.path().join("config/config.toml"), CONFIG).unwrap();
    let name = format!("wisp-test-engine-{}", std::process::id());
    let distro = format!("wisp-test-wispd-{}", std::process::id());
    let endpoint = Endpoint::named(&name).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_wispd"))
        .args(["--endpoint", &name])
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO", &distro)
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut guard = Guard {
        child,
        distro: distro.clone(),
    };
    let client = connect(&endpoint).await;
    let mut states = client.subscribe(Topic::EngineState).await.unwrap();

    let started = Instant::now();
    client.start_engine().await.unwrap();
    eprintln!("install and start took {:?}", started.elapsed());
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
    let mut seen = Vec::new();
    while let Ok(Some(Event::EngineState(state))) =
        tokio::time::timeout(Duration::from_secs(2), states.recv()).await
    {
        seen.push(state.as_str());
    }
    assert!(seen.ends_with(&["starting", "running"]), "saw {seen:?}");
    assert!(home.path().join("data/distro/ext4.vhdx").is_file());

    let started = Instant::now();
    client.stop_engine().await.unwrap();
    eprintln!("stop took {:?}", started.elapsed());
    assert_eq!(client.get_state().await.unwrap(), EngineState::Stopped);

    client.start_engine().await.unwrap();
    assert!(running(&distro));
    guard.child.kill().unwrap();
    guard.child.wait().unwrap();
    let killed = Instant::now();
    while running(&distro) {
        assert!(
            killed.elapsed() < Duration::from_secs(120),
            "the distro keeps running after wispd was killed",
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    eprintln!(
        "the distro stopped {:?} after wispd was killed",
        killed.elapsed(),
    );
}

fn running(distro: &str) -> bool {
    let listed = Command::new("wsl.exe")
        .args(["--list", "--running", "--quiet"])
        .env("WSL_UTF8", "1")
        .output()
        .unwrap();
    let names = wisp_platform::wsl::decode_output(&listed.stdout);
    wisp_platform::wsl::parse_distro_list(&names).contains(&distro.to_owned())
}
