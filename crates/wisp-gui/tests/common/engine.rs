#![allow(dead_code, clippy::unwrap_used)]

use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use bollard::{
    Docker,
    models::{ContainerCreateBody, HostConfig},
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, LogsOptionsBuilder,
        RemoveContainerOptionsBuilder, StartContainerOptions, WaitContainerOptions,
    },
};
use futures_util::StreamExt;
use wisp_core::EngineState;
use wisp_ipc::{Client, Endpoint, PeerInfo};

pub const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
pub const WISPD_ENV: &str = "WISP_TEST_WISPD";
const CONFIG: &str = "[resources]\nmemory_max = \"2GiB\"\n";
pub const IMAGE: &str = "busybox:1.37";

/// Stops wispd and unregisters the test distro, also when the test fails.
pub struct Guard {
    child: Child,
    distro: String,
    pub home: std::path::PathBuf,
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
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Working set and private bytes of this process, in MiB.
pub fn memory() -> (u64, u64) {
    let script = format!(
        "$p = Get-Process -Id {}; \"$($p.WorkingSet64) $($p.PrivateMemorySize64)\"",
        std::process::id(),
    );
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let mut numbers = text
        .split_whitespace()
        .map(|n| n.parse::<u64>().unwrap() >> 20);
    (numbers.next().unwrap(), numbers.next().unwrap())
}

/// Starts wispd with a throwaway distro and a 2 GiB memory cap, and the engine in it.
pub async fn engine(pipe: &str, distro: &str, tarball: &std::ffi::OsStr) -> (Guard, Client) {
    let control = format!("{pipe}-ipc");
    let home = std::env::temp_dir().join(format!("{distro}-home"));
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(home.join("config/config.toml"), CONFIG).unwrap();
    let wispd = std::env::var_os(WISPD_ENV).unwrap();
    let child = Command::new(wispd)
        .args(["--endpoint", &control])
        .env("WISP_HOME", &home)
        .env("WISP_DISTRO", distro)
        .env("WISP_DISTRO_BUNDLE", tarball)
        .env("WISP_DOCKER_PIPE", pipe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = Guard {
        child,
        distro: distro.to_owned(),
        home,
    };
    let endpoint = Endpoint::named(&control).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let client = loop {
        match Client::connect(&endpoint, PeerInfo::new("test")).await {
            Ok(client) => break client,
            Err(e) => assert!(Instant::now() < deadline, "wispd did not come up: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let started = Instant::now();
    client.start_engine().await.unwrap();
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
    eprintln!("engine up in {:?}", started.elapsed());
    (guard, client)
}

pub fn docker(pipe: &str) -> Docker {
    Docker::connect_with_named_pipe(
        &format!(r"\\.\pipe\{pipe}"),
        300,
        bollard::API_DEFAULT_VERSION,
    )
    .unwrap()
}

pub async fn pull(docker: &Docker, image: &str) {
    let mut pull = docker.create_image(
        Some(
            CreateImageOptionsBuilder::default()
                .from_image(image)
                .build(),
        ),
        None,
        None,
    );
    while let Some(progress) = pull.next().await {
        progress.unwrap();
    }
}

/// Runs `sh -c script` in busybox with the given binds to completion; its exit code and output.
pub async fn shell(docker: &Docker, binds: &[&str], script: &str) -> (i64, String) {
    let created = docker
        .create_container(
            None::<bollard::query_parameters::CreateContainerOptions>,
            ContainerCreateBody {
                image: Some(IMAGE.to_owned()),
                cmd: Some(vec!["sh".to_owned(), "-c".to_owned(), script.to_owned()]),
                host_config: Some(HostConfig {
                    binds: Some(binds.iter().map(|b| (*b).to_owned()).collect()),
                    ..HostConfig::default()
                }),
                ..ContainerCreateBody::default()
            },
        )
        .await
        .unwrap();
    docker
        .start_container(&created.id, None::<StartContainerOptions>)
        .await
        .unwrap();
    let mut wait = docker.wait_container(&created.id, None::<WaitContainerOptions>);
    while wait.next().await.is_some() {}
    let state = docker
        .inspect_container(
            &created.id,
            None::<bollard::query_parameters::InspectContainerOptions>,
        )
        .await
        .unwrap()
        .state
        .unwrap();
    let mut logs = docker.logs(
        &created.id,
        Some(
            LogsOptionsBuilder::default()
                .stdout(true)
                .stderr(true)
                .build(),
        ),
    );
    let mut output = String::new();
    while let Some(chunk) = logs.next().await {
        output.push_str(&chunk.unwrap().to_string());
    }
    remove(docker, &created.id).await;
    (state.exit_code.unwrap_or(-1), output)
}

/// A container that sleeps, for endpoints and compose; returns its ID.
pub async fn sleeper(docker: &Docker, name: &str, network: &str) -> String {
    let created = docker
        .create_container(
            Some(CreateContainerOptionsBuilder::default().name(name).build()),
            ContainerCreateBody {
                image: Some(IMAGE.to_owned()),
                cmd: Some(vec!["sleep".to_owned(), "600".to_owned()]),
                host_config: Some(HostConfig {
                    network_mode: Some(network.to_owned()),
                    ..HostConfig::default()
                }),
                ..ContainerCreateBody::default()
            },
        )
        .await
        .unwrap();
    docker
        .start_container(&created.id, None::<StartContainerOptions>)
        .await
        .unwrap();
    created.id
}

pub async fn remove(docker: &Docker, id: &str) {
    docker
        .remove_container(
            id,
            Some(RemoveContainerOptionsBuilder::default().force(true).build()),
        )
        .await
        .unwrap();
}
