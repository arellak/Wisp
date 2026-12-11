#![allow(clippy::unwrap_used)]

use std::{
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wisp_core::{Config, EngineState};
use wisp_ipc::{Client, Endpoint, Event, PeerInfo, ShowGui, Topic};

const WAIT: Duration = Duration::from_secs(20);

struct Wispd(Child);

impl Wispd {
    fn spawn(home: &Path, endpoint: &str, extra: &[&str]) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_wispd"))
            .arg("--endpoint")
            .arg(endpoint)
            .args(extra)
            .env("WISP_HOME", home)
            .env("DOCKER_CONFIG", home.join("docker"))
            .env("WISP_DOCKER_PIPE", format!("{endpoint}-docker"))
            .env("WISP_DISTRO", "wisp-test-wispd")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    async fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "wispd did not exit in time");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Wispd {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn connect(endpoint: &Endpoint) -> Client {
    let deadline = Instant::now() + WAIT;
    loop {
        match Client::connect(endpoint, PeerInfo::new("test")).await {
            Ok(client) => return client,
            Err(e) => assert!(Instant::now() < deadline, "wispd did not come up: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_wispd_exits_and_the_first_serves_until_shutdown() {
    let home = tempfile::tempdir().unwrap();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("wisp-test-wispd-{}-{nanos}", std::process::id());
    let endpoint = Endpoint::named(&name).unwrap();

    let mut first = Wispd::spawn(home.path(), &name, &[]);
    let client = connect(&endpoint).await;
    let state = client.get_state().await.unwrap();
    assert!(
        matches!(state, EngineState::Stopped | EngineState::NotInstalled),
        "unexpected engine state {state}",
    );

    let mut show_gui = client.subscribe(Topic::ShowGui).await.unwrap();
    let mut second = Wispd::spawn(home.path(), &name, &["--show"]);
    assert!(second.wait().await.success());
    assert!(
        first.0.try_wait().unwrap().is_none(),
        "the first wispd must keep running",
    );
    let shown = tokio::time::timeout(WAIT, show_gui.recv()).await.unwrap();
    assert_eq!(
        shown,
        Some(Event::ShowGui(ShowGui::default())),
        "a subscribed GUI is asked to come to the front instead of a new one being started",
    );
    drop(show_gui);

    let mut config = client.get_config().await.unwrap();
    config.general.notifications = !config.general.notifications;
    client.set_config(config.clone()).await.unwrap();
    let saved = Config::load(&home.path().join("config").join("config.toml")).unwrap();
    assert_eq!(saved.config, config);

    client.shutdown().await.unwrap();
    assert!(first.wait().await.success());
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maintains_context_at_start_only_when_enabled() {
    use wisp_engine::context::{CONFIG_FILE, WISP_CONTEXT, meta_path};
    for enabled in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let docker = home.path().join("docker");
        std::fs::create_dir_all(&docker).unwrap();
        let original = br#"{"currentContext":"other","auths":{"example.org":{}}}"#;
        std::fs::write(docker.join(CONFIG_FILE), original).unwrap();
        let mut config = Config::default();
        config.docker.manage_context = enabled;
        config
            .save(&home.path().join("config/config.toml"))
            .unwrap();

        let name = format!("wisp-test-context-{}-{enabled}", std::process::id());
        let endpoint = Endpoint::named(&name).unwrap();
        let mut daemon = Wispd::spawn(home.path(), &name, &[]);
        let client = connect(&endpoint).await;
        client.shutdown().await.unwrap();
        assert!(daemon.wait().await.success());

        assert_eq!(std::fs::read(docker.join(CONFIG_FILE)).unwrap(), original);
        let path = meta_path(&docker, WISP_CONTEXT);
        if enabled {
            let meta: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(
                meta["Endpoints"]["docker"]["Host"],
                format!("npipe:////./pipe/{name}-docker"),
            );
        } else {
            assert!(!docker.join("contexts").exists());
        }
    }
}
