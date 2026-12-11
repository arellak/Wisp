#![cfg(windows)]
#![allow(clippy::unwrap_used)]

mod common;
#[path = "common/engine.rs"]
mod engine;

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use common::{Recorded, headless, render};
use engine::{IMAGE, TARBALL_ENV, WISPD_ENV, memory, pull};
use slint::ComponentHandle;
use tokio::sync::{mpsc::unbounded_channel, watch};
use wisp_core::EngineState;
use wisp_gui::{
    services::{
        Sink, Update,
        compose::{
            ComposeCli, ComposeCommand, ComposeOp, ComposeOptions, ComposeUpdate, ProjectRef,
            TokioRunner, service,
        },
        docker::{BollardApi, DockerApi, api::snapshot},
    },
    state::{
        compose,
        resources::{
            Change, ComposeProject, ContainerState, FeedStatus, Snapshot, compose_projects,
        },
        store,
    },
    ui::{self, ComposeState, ResourceKind},
};

const COMPOSE_ENV: &str = "WISP_TEST_COMPOSE";
const WAIT: Duration = Duration::from_secs(300);
const FILE: &str = "services:
  web:
    image: busybox:1.37
    command: [\"sh\", \"-c\", \"trap 'exit 0' TERM; while :; do echo web says hi; sleep 1 & wait; done\"]
    volumes: [\"data:/data\"]
  worker:
    image: busybox:1.37
    command: [\"sh\", \"-c\", \"trap 'exit 0' TERM; while :; do echo worker works; sleep 1 & wait; done\"]
volumes:
  data: {}
";

fn compose_exe() -> PathBuf {
    std::env::var_os(COMPOSE_ENV).map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist/cli-plugins/docker-compose.exe"),
        PathBuf::from,
    )
}

struct Driver {
    commands: tokio::sync::mpsc::UnboundedSender<ComposeCommand>,
    updates: mpsc::Receiver<Update>,
    next: u64,
}

impl Driver {
    fn run(&mut self, project: &ProjectRef, op: ComposeOp) -> Result<Vec<String>, String> {
        self.next += 1;
        let run = self.next;
        self.commands
            .send(ComposeCommand::Run {
                run,
                project: project.clone(),
                op,
            })
            .unwrap();
        let started = Instant::now();
        let mut output = Vec::new();
        loop {
            let update = self.updates.recv_timeout(WAIT).unwrap();
            match update {
                Update::Compose(ComposeUpdate::RunStarted { command, .. }) => {
                    eprintln!("$ {command}");
                }
                Update::Compose(ComposeUpdate::RunOutput { lines, .. }) => {
                    output.extend(lines.iter().map(|l| l.line.text.to_string()));
                }
                Update::Compose(ComposeUpdate::RunEnded { run: ended, result }) if ended == run => {
                    eprintln!("  {op:?} took {:?}: {result:?}", started.elapsed());
                    for line in &output {
                        eprintln!("  | {line}");
                    }
                    return result.map(|()| output);
                }
                _ => {}
            }
        }
    }

    fn log_lines(&self, session: u64, wanted: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut lines = Vec::new();
        while lines.len() < wanted && Instant::now() < deadline {
            if let Ok(Update::Compose(ComposeUpdate::Logs {
                session: s,
                lines: batch,
            })) = self.updates.recv_timeout(Duration::from_secs(1))
                && s == session
            {
                lines.extend(batch.iter().map(|l| l.line.text.to_string()));
            }
        }
        lines
    }
}

async fn project(api: &BollardApi) -> (Snapshot, ComposeProject) {
    let snap = snapshot(api).await.unwrap();
    let projects = compose_projects(&snap.containers);
    assert_eq!(projects.len(), 1, "{projects:?}");
    (snap, projects[0].clone())
}

/// GH-52 acceptance: a project started with `docker compose up -d` in a terminal, from a folder
/// whose path has spaces and umlauts, is grouped from its labels and every action works from
/// the service the Compose page drives, also after its compose file is gone.
#[test]
#[ignore = "needs WSL 2, WISP_TEST_DISTRO_TARBALL, WISP_TEST_WISPD and the bundled compose CLI"]
fn every_compose_action_works_on_a_project_started_in_a_terminal() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} and {WISPD_ENV}");
        return;
    };
    let program = compose_exe();
    assert!(program.is_file(), "{} is missing", program.display());
    let suffix = std::process::id();
    let pipe = format!("wisp-test-gui4-c{suffix}");
    let distro = format!("wisp-test-gui4-c{suffix}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (guard, client) = runtime.block_on(engine::engine(&pipe, &distro, &tarball));
    let docker = engine::docker(&pipe);
    let api = BollardApi::for_pipe(&pipe).unwrap();
    let host = format!("npipe:////./pipe/{pipe}");
    let folder = guard.home.join("Mein Projekt äöü");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("compose.yaml"), FILE).unwrap();
    runtime.block_on(pull(&docker, IMAGE));

    let terminal = Command::new(&program)
        .args(["up", "--detach"])
        .current_dir(&folder)
        .env("DOCKER_HOST", &host)
        .env_remove("DOCKER_CONTEXT")
        .output()
        .unwrap();
    assert!(
        terminal.status.success(),
        "{}",
        String::from_utf8_lossy(&terminal.stderr),
    );
    let (snap, found) = runtime.block_on(project(&api));
    eprintln!("project from the terminal: {found:?}");
    assert_eq!((found.running, found.total), (2, 2));
    assert_eq!(Path::new(&found.working_dir), folder.as_path());
    assert_eq!(found.services, ["web", "worker"]);
    let reference = compose::project_ref(&found.name, &found.config_files, &found.working_dir);
    assert!(reference.files_exist());

    let window = headless(1180, 720);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    common::start(&app, &context, EngineState::Running);
    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(snap))]),
    );
    app.set_page(ui::Page::Compose);
    app.invoke_resource_clicked(ResourceKind::Compose, 0, false, false);
    let actions = app.global::<ComposeState>().get_selection();
    assert!(actions.can_up && actions.can_stop && actions.note.is_empty());
    render(&window);

    let (commands, receiver) = unbounded_channel();
    let (update_sender, updates) = mpsc::channel();
    let sink: Sink = Arc::new(move |update| {
        let _ = update_sender.send(update);
    });
    let cli = ComposeCli {
        program,
        plugin: false,
        host,
    };
    let service = thread::spawn(move || {
        let (_running, running) = watch::channel(true);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(service::run(
                TokioRunner,
                cli,
                ComposeOptions::default(),
                receiver,
                running,
                sink,
            ));
    });
    let mut driver = Driver {
        commands,
        updates,
        next: 0,
    };
    let state = |api: &BollardApi| {
        runtime.block_on(async {
            let containers = api.containers(None).await.unwrap();
            let running = containers
                .iter()
                .filter(|c| c.state == ContainerState::Running)
                .count();
            (running, containers.len())
        })
    };

    driver
        .commands
        .send(ComposeCommand::Logs {
            session: 1,
            project: reference.clone(),
        })
        .unwrap();
    let logs = driver.log_lines(1, 4);
    eprintln!("logs: {logs:?}");
    assert!(
        logs.iter()
            .any(|l| l.contains("web") && l.contains("| web says hi")),
        "{logs:?}",
    );
    assert!(logs.iter().any(|l| l.contains("worker works")), "{logs:?}");

    driver.run(&reference, ComposeOp::Stop).unwrap();
    assert_eq!(state(&api), (0, 2));
    driver.run(&reference, ComposeOp::Up).unwrap();
    assert_eq!(state(&api), (2, 2));
    driver.run(&reference, ComposeOp::Restart).unwrap();
    assert_eq!(state(&api), (2, 2));
    driver.run(&reference, ComposeOp::Pull).unwrap();
    driver
        .run(&reference, ComposeOp::Down { volumes: false })
        .unwrap();
    assert_eq!(state(&api), (0, 0));
    let volumes = runtime.block_on(api.volumes()).unwrap();
    assert_eq!(volumes.len(), 1, "down keeps the volume");
    driver.run(&reference, ComposeOp::Up).unwrap();
    assert_eq!(state(&api), (2, 2));

    std::fs::rename(&folder, guard.home.join("moved away")).unwrap();
    assert!(!reference.files_exist());
    let failed = driver.run(&reference, ComposeOp::Up);
    assert!(failed.is_err(), "up needs the compose file");
    driver.run(&reference, ComposeOp::Stop).unwrap();
    assert_eq!(state(&api), (0, 2));
    driver.run(&reference, ComposeOp::Restart).unwrap();
    assert_eq!(state(&api), (2, 2));
    driver
        .run(&reference, ComposeOp::Down { volumes: true })
        .unwrap();
    assert_eq!(state(&api), (0, 0));
    let volumes = runtime.block_on(api.volumes()).unwrap();
    assert!(
        volumes.is_empty(),
        "down -v removed the volume: {volumes:?}",
    );

    let (ws, private) = memory();
    eprintln!("GUI after the compose run: working set {ws} MiB, private {private} MiB");
    drop(driver);
    service.join().unwrap();
    runtime.block_on(client.stop_engine()).unwrap();
    drop(client);
    drop(guard);
    app.hide().unwrap();
}
