#![cfg(windows)]
#![allow(clippy::unwrap_used)]

mod common;
#[path = "../../../tests/integration/offline.rs"]
mod offline;
#[path = "detail_engine/terminal.rs"]
mod terminal;

use std::{
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use bollard::{
    Docker,
    models::ContainerCreateBody,
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, RemoveContainerOptionsBuilder,
    },
};
use common::{Recorded, headless, render};
use futures_util::StreamExt;
use slint::{ComponentHandle, Model};
use tokio::sync::{mpsc::unbounded_channel, watch};
use wisp_core::EngineState;
use wisp_gui::{
    services::{
        Update,
        docker::{BollardApi, DetailOptions, Request, detail_service},
    },
    state::{
        resources::{Change, Container, ContainerState, FeedStatus, Snapshot},
        store,
    },
    ui,
};
use wisp_ipc::{Client, Endpoint, PeerInfo};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const WISPD_ENV: &str = "WISP_TEST_WISPD";
const CONFIG: &str = "[resources]\nmemory_max = \"2GiB\"\n";
const IMAGE: &str = "busybox:1.37";
const CHATTY: &str = "i=0; while :; do j=0; while [ $j -lt 100 ]; do \
    printf '\\033[32mINFO\\033[0m request %d.%d GET /api/items status=\\033[42m200\\033[0m\\n' $i $j; \
    j=$((j+1)); done; i=$((i+1)); sleep 0.1; done";
const FOLLOW: Duration = Duration::from_secs(120);
const SAMPLE: Duration = Duration::from_secs(10);

struct Guard {
    child: Child,
    distro: String,
    home: std::path::PathBuf,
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
fn memory() -> (u64, u64) {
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

async fn engine(pipe: &str, distro: &str, tarball: &std::ffi::OsStr) -> (Guard, Client) {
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

async fn start_container(
    docker: &Docker,
    name: &str,
    image: &str,
    command: &str,
    rootfs: Option<Vec<u8>>,
) -> String {
    let options = CreateImageOptionsBuilder::default();
    let (options, body) = match rootfs {
        Some(data) => (
            options.from_src("-").repo(image).build(),
            Some(bollard::body_full(data.into())),
        ),
        None => (options.from_image(image).build(), None),
    };
    let mut pull = docker.create_image(Some(options), body, None);
    while let Some(progress) = pull.next().await {
        progress.unwrap();
    }
    let created = docker
        .create_container(
            Some(CreateContainerOptionsBuilder::default().name(name).build()),
            ContainerCreateBody {
                image: Some(image.to_owned()),
                cmd: Some(vec!["sh".to_owned(), "-c".to_owned(), command.to_owned()]),
                ..ContainerCreateBody::default()
            },
        )
        .await
        .unwrap();
    docker
        .start_container(
            &created.id,
            None::<bollard::query_parameters::StartContainerOptions>,
        )
        .await
        .unwrap();
    created.id
}

/// GH-49 acceptance: following a container that writes about 1000 lines a second keeps the
/// GUI's memory bounded. Runs a real engine in a throwaway `wisp-test-gui3-*` distro.
#[test]
#[ignore = "needs WSL 2, WISP_TEST_DISTRO_TARBALL and WISP_TEST_WISPD"]
fn following_a_chatty_container_keeps_memory_bounded() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} and {WISPD_ENV}");
        return;
    };
    let suffix = std::process::id();
    let pipe = format!("wisp-test-gui3-{suffix}");
    let distro = format!("wisp-test-gui3-{suffix}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (guard, client) = runtime.block_on(engine(&pipe, &distro, &tarball));
    let docker = Docker::connect_with_named_pipe(
        &format!(r"\\.\pipe\{pipe}"),
        120,
        bollard::API_DEFAULT_VERSION,
    )
    .unwrap();
    let id = runtime.block_on(start_container(&docker, "chatty", IMAGE, CHATTY, None));

    let window = headless(1180, 720);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    common::start(&app, &context, EngineState::Running);
    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(Snapshot {
            containers: vec![Container {
                id: id.clone(),
                name: "chatty".to_owned(),
                image: IMAGE.to_owned(),
                image_id: String::new(),
                state: ContainerState::Running,
                oom_killed: false,
                status: "Up".to_owned(),
                created: 0,
                ports: Vec::new(),
                compose: None,
                volumes: Vec::new(),
                transition: None,
            }],
            ..Snapshot::default()
        }))]),
    );
    app.set_page(ui::Page::Containers);
    render(&window);

    let (commands, command_receiver) = unbounded_channel();
    let (_signals, signal_receiver) = unbounded_channel();
    let (_running, running) = watch::channel(true);
    let (update_sender, updates) = mpsc::channel();
    let sink: wisp_gui::services::Sink = Arc::new(move |update| {
        let _ = update_sender.send(update);
    });
    let api = BollardApi::for_pipe(&pipe).unwrap();
    let service = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(detail_service::run(
                api,
                DetailOptions::default(),
                command_receiver,
                signal_receiver,
                running,
                sink,
            ));
    });

    app.invoke_resource_clicked(ui::ResourceKind::Containers, 0, false, false);
    app.invoke_open_container(ui::DetailTab::First);
    app.set_container_tab(4);
    app.invoke_container_tab_changed(4);
    let forward = |recorded: &Recorded| {
        for request in recorded.take() {
            if let Request::Detail(command) = request {
                commands.send(command).unwrap();
            }
        }
    };
    forward(&recorded);
    app.set_container_tab(0);
    app.invoke_container_tab_changed(0);
    forward(&recorded);

    let (start_ws, start_private) = memory();
    eprintln!("before following: working set {start_ws} MiB, private {start_private} MiB");
    let started = Instant::now();
    let mut next_sample = started + SAMPLE;
    let mut next_frame = started;
    let mut lines = 0usize;
    let mut dropped = 0usize;
    let mut samples = Vec::new();
    while started.elapsed() < FOLLOW {
        if let Ok(update) = updates.recv_timeout(Duration::from_millis(10)) {
            if let Update::Detail(wisp_gui::services::docker::DetailUpdate::Logs {
                lines: batch,
                dropped: lost,
                ..
            }) = &update
            {
                lines += batch.len();
                dropped += lost;
            }
            store::apply(&app, &context, update);
        }
        if Instant::now() >= next_frame {
            render(&window);
            next_frame = Instant::now() + Duration::from_millis(50);
        }
        if Instant::now() >= next_sample {
            let (ws, private) = memory();
            eprintln!(
                "{:>4}s: {lines} lines, {dropped} dropped, {} rows, working set {ws} MiB, \
                 private {private} MiB",
                started.elapsed().as_secs(),
                app.get_container_logs().row_count(),
            );
            samples.push(ws);
            next_sample += SAMPLE;
        }
    }
    let rate = lines as f64 / FOLLOW.as_secs_f64();
    eprintln!("followed {lines} lines ({rate:.0}/s), {dropped} dropped by backpressure");

    app.invoke_close_container();
    forward(&recorded);
    render(&window);
    assert_eq!(app.get_container_logs().row_count(), 0);
    drop(commands);
    service.join().unwrap();

    runtime.block_on(async {
        docker
            .remove_container(
                &id,
                Some(RemoveContainerOptionsBuilder::default().force(true).build()),
            )
            .await
            .unwrap();
        client.stop_engine().await.unwrap();
    });
    drop(client);
    drop(guard);
    app.hide().unwrap();

    assert!(
        rate > 500.0,
        "the container should be chatty: {rate:.0} lines/s",
    );
    let settled = samples[2];
    let peak = *samples.iter().max().unwrap();
    assert!(
        peak <= settled + 25,
        "memory keeps growing: {settled} MiB after 30 s, {peak} MiB peak",
    );
    assert!(peak < 200, "the GUI stays small: {peak} MiB");
}
