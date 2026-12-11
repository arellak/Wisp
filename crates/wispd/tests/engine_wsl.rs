#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use wisp_core::{EngineState, ErrorCode};
use wisp_ipc::{Client, ClientError, Endpoint, Event, PeerInfo, Topic};

const DISTRO: &str = "wisp-test-wispd-engine";
const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";

struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let listed = Command::new("wsl.exe")
            .args(["--list", "--quiet"])
            .env("WSL_UTF8", "1")
            .output()
            .unwrap();
        let names = wisp_platform::wsl::decode_output(&listed.stdout);
        if wisp_platform::wsl::parse_distro_list(&names)
            .iter()
            .any(|name| name == DISTRO)
        {
            let _ = Command::new("wsl.exe")
                .args(["--unregister", DISTRO])
                .stdout(Stdio::null())
                .status();
            eprintln!("unregistered {DISTRO}");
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
async fn start_installs_the_distro_and_publishes_states() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let name = format!("wisp-test-engine-{}", std::process::id());
    let endpoint = Endpoint::named(&name).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_wispd"))
        .args(["--endpoint", &name])
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO", DISTRO)
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _guard = Guard(child);
    let client = connect(&endpoint).await;
    let mut states = client.subscribe(Topic::EngineState).await.unwrap();

    let err = client.start_engine().await.unwrap_err();
    match err {
        ClientError::Remote(payload) => assert_eq!(payload.code, ErrorCode::NotImplemented),
        other => panic!("unexpected {other}"),
    }
    let mut seen = Vec::new();
    while let Ok(Some(Event::EngineState(state))) =
        tokio::time::timeout(Duration::from_secs(2), states.recv()).await
    {
        seen.push(state.as_str());
    }
    assert!(seen.ends_with(&["starting", "failed"]), "saw {seen:?}");
    assert!(home.path().join("data/distro/ext4.vhdx").is_file());

    client.stop_engine().await.unwrap();
    assert_eq!(client.get_state().await.unwrap(), EngineState::Stopped);
    client.shutdown().await.unwrap();
}
