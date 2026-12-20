#![allow(clippy::unwrap_used)]

use std::{
    cell::{Cell, RefCell},
    io,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::stream;
use tokio::{
    sync::{
        mpsc::{UnboundedSender, unbounded_channel},
        watch,
    },
    task::LocalSet,
    time::sleep,
};
use wisp_gui::{
    services::{
        Sink, Update,
        compose::{
            ComposeCli, ComposeCommand, ComposeOp, ComposeOptions, ComposeUpdate, ProcessEvent,
            ProcessRunner, ProcessStream, ProjectRef, cli::CommandLine, service,
        },
        docker::ActionUpdate,
        engine_queue,
    },
    state::logs::LogSource,
};

struct Alive(Rc<Cell<bool>>);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

struct Process {
    line: CommandLine,
    events: UnboundedSender<ProcessEvent>,
    alive: Rc<Cell<bool>>,
}

impl Process {
    fn print(&self, text: &str) {
        let _ = self.events.send(ProcessEvent::Output(
            LogSource::Stdout,
            text.as_bytes().to_vec(),
        ));
    }

    fn exit(&self, code: i32) {
        let _ = self.events.send(ProcessEvent::Exited(Ok(code)));
    }
}

#[derive(Clone, Default)]
struct FakeRunner {
    spawned: Rc<RefCell<Vec<Process>>>,
    missing: Rc<Cell<bool>>,
}

impl ProcessRunner for FakeRunner {
    fn spawn(&self, line: &CommandLine) -> io::Result<ProcessStream> {
        if self.missing.get() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "program not found"));
        }
        let (events, receiver) = unbounded_channel();
        let alive = Rc::new(Cell::new(true));
        let guard = Alive(alive.clone());
        self.spawned.borrow_mut().push(Process {
            line: line.clone(),
            events,
            alive,
        });
        Ok(Box::pin(stream::unfold(
            (receiver, guard),
            |(mut receiver, guard)| async move {
                let event = receiver.recv().await?;
                let done = matches!(event, ProcessEvent::Exited(_));
                if done {
                    receiver.close();
                }
                Some((event, (receiver, guard)))
            },
        )))
    }
}

impl FakeRunner {
    fn count(&self) -> usize {
        self.spawned.borrow().len()
    }

    fn with<R>(&self, index: usize, f: impl FnOnce(&Process) -> R) -> R {
        f(&self.spawned.borrow()[index])
    }

    fn args(&self, index: usize) -> Vec<String> {
        self.with(index, |p| {
            p.line
                .args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        })
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Update>>>);

impl Recorder {
    fn sink(&self) -> Sink {
        let updates = self.0.clone();
        Arc::new(move |update| updates.lock().unwrap().push(update))
    }

    fn take(&self) -> Vec<Update> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    fn compose(&self) -> Vec<ComposeUpdate> {
        self.take()
            .into_iter()
            .filter_map(|update| match update {
                Update::Compose(update) => Some(update),
                _ => None,
            })
            .collect()
    }
}

struct Harness {
    runner: FakeRunner,
    commands: engine_queue::Sender<ComposeCommand>,
    running: watch::Sender<bool>,
    recorder: Recorder,
}

impl Harness {
    fn start(local: &LocalSet, running: bool) -> Self {
        let runner = FakeRunner::default();
        let (sender, watched) = watch::channel(running);
        let (commands, receiver) = engine_queue::channel(&watched);
        let recorder = Recorder::default();
        local.spawn_local(service::run(
            runner.clone(),
            ComposeCli {
                program: PathBuf::from("docker-compose.exe"),
                plugin: false,
                host: "npipe:////./pipe/wisp-test".to_owned(),
            },
            ComposeOptions::default(),
            receiver,
            watched,
            recorder.sink(),
        ));
        Self {
            runner,
            commands,
            running: sender,
            recorder,
        }
    }

    async fn send(&self, command: ComposeCommand) {
        self.commands.send(command).unwrap();
        settle().await;
    }
}

async fn settle() {
    sleep(Duration::from_millis(1)).await;
}

fn project() -> ProjectRef {
    ProjectRef {
        name: "shop".to_owned(),
        files: vec![PathBuf::from(r"Z:\gone\compose.yaml")],
        working_dir: Some(PathBuf::from(r"Z:\gone")),
    }
}

// Run two generations of this test binary to model docker.exe starting its CLI plugin.
// The leaf holds a loopback connection until cancellation or a bounded safety timeout.
#[cfg(windows)]
#[test]
#[ignore = "fixture for dropping_compose_kills_the_cli_plugin"]
fn compose_plugin_fixture() {
    use std::{io::Read, os::windows::process::CommandExt};

    let host = std::env::var("DOCKER_HOST").unwrap_or_default();
    let Some(address) = host.strip_prefix("wisp-test-plugin://127.0.0.1:") else {
        return;
    };
    if std::env::var_os("WISP_TEST_PLUGIN_LEAF").is_some() {
        let mut connection =
            std::net::TcpStream::connect(("127.0.0.1", address.parse::<u16>().unwrap())).unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let _ = connection.read(&mut [0]);
    } else {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .creation_flags(0x0800_0000)
            .args(["--ignored", "--exact", "compose_plugin_fixture"])
            .env("WISP_TEST_PLUGIN_LEAF", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[cfg(windows)]
#[tokio::test]
async fn dropping_compose_kills_the_cli_plugin() {
    use tokio::{io::AsyncReadExt, net::TcpListener, time::timeout};
    use wisp_gui::services::compose::TokioRunner;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let process = TokioRunner
        .spawn(&CommandLine {
            program: std::env::current_exe().unwrap(),
            args: ["--ignored", "--exact", "compose_plugin_fixture"]
                .map(std::ffi::OsString::from)
                .to_vec(),
            host: format!("wisp-test-plugin://{}", listener.local_addr().unwrap()),
        })
        .unwrap();
    let (mut connection, _) = timeout(Duration::from_secs(10), listener.accept())
        .await
        .expect("the plugin connected")
        .unwrap();
    drop(process);
    let mut buffer = [0];
    let closed = timeout(Duration::from_secs(3), connection.read(&mut buffer))
        .await
        .expect("cancellation must end the plugin as well as its parent");
    assert!(matches!(closed, Ok(0) | Err(_)));
}

fn texts(update: &ComposeUpdate) -> Vec<String> {
    match update {
        ComposeUpdate::RunOutput { lines, .. } | ComposeUpdate::Logs { lines, .. } => {
            lines.iter().map(|l| l.line.text.to_string()).collect()
        }
        other => panic!("{other:?}"),
    }
}

fn create(run: u64, directory: &std::path::Path) -> ComposeCommand {
    ComposeCommand::Create {
        run,
        draft: wisp_gui::services::compose::Draft {
            name: "shop".into(),
            directory: directory.to_owned(),
            yaml: "services:\n  web:\n    image: nginx\n    environment:\n      TOKEN: private-test-value\n".into(),
            env: String::new(),
        },
    }
}

async fn wait_for(condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            settle().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn create_checks_the_draft_then_runs_the_saved_file_in_its_project_directory() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            let home = tempfile::tempdir().unwrap();
            let dir = home.path().join("shop project");
            let file = dir.join("compose.yaml");
            let cmd = create(1, &dir);
            assert!(!format!("{cmd:?}").contains("private-test-value"));
            h.send(cmd).await;
            wait_for(|| h.runner.count() == 1).await;
            let args = h.runner.args(0);
            assert!(args.ends_with(&["config".into(), "--quiet".into()]));
            let tmp = PathBuf::from(&args[args.iter().position(|v| v == "--file").unwrap() + 1]);
            assert_eq!(tmp.parent(), Some(dir.as_path()));
            let original = std::fs::read_to_string(&tmp).unwrap();
            assert!(original.contains("private-test-value"));
            assert!(!file.exists());
            h.runner.with(0, |p| p.exit(0));
            wait_for(|| h.runner.count() == 2).await;
            let args = h.runner.args(1);
            assert!(args.ends_with(&["up".into(), "--detach".into()]));
            assert!(
                args.windows(2)
                    .any(|p| p[0] == "--project-name" && p[1] == "shop"),
            );
            assert!(
                args.windows(2)
                    .any(|p| p[0] == "--project-directory" && p[1] == dir.to_string_lossy()),
            );
            assert!(
                args.windows(2)
                    .any(|p| p[0] == "--file" && p[1] == file.to_string_lossy()),
            );
            assert_eq!(std::fs::read_to_string(file).unwrap(), original);
            assert!(!tmp.exists());
            assert!(!format!("{:?}", h.recorder.compose()).contains("private-test-value"));
            h.runner.with(1, |p| p.exit(0));
        })
        .await;
}

#[tokio::test]
async fn a_failed_cancelled_or_conflicting_draft_never_runs_up() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            let home = tempfile::tempdir().unwrap();
            let file = home.path().join("compose.yaml");
            for run in 1..=4 {
                h.send(create(run, home.path())).await;
                if run <= 3 {
                    wait_for(|| h.runner.count() == run as usize).await;
                }
                match run {
                    1 => h.runner.with(0, |p| p.exit(1)),
                    2 => {
                        // Queue cancellation and validation success in the same scheduler turn.
                        h.commands.send(ComposeCommand::Cancel(2)).unwrap();
                        h.runner.with(1, |p| p.exit(0));
                    }
                    3 => {
                        std::fs::write(&file, "existing").unwrap();
                        h.runner.with(2, |p| p.exit(0));
                    }
                    _ => {}
                }
                wait_for(|| {
                    h.recorder.compose().iter().any(
                        |u| matches!(u, ComposeUpdate::RunEnded {run: n, result:Err(_)} if *n==run),
                    )
                })
                .await;
                if run < 3 {
                    assert!(!file.exists());
                } else {
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "existing");
                }
            }
            assert_eq!(h.runner.count(), 3);
            assert_eq!(home.path().read_dir().unwrap().count(), 1);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_stopped_engine_starts_no_compose_and_logs_resume_when_it_runs() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, false);
            h.send(ComposeCommand::Run {
                run: 1,
                project: project(),
                op: ComposeOp::Up,
            })
            .await;
            h.send(ComposeCommand::Logs {
                session: 1,
                project: project(),
            })
            .await;
            assert_eq!(h.runner.count(), 0, "compose would start the engine itself");
            let updates = h.recorder.take();
            assert!(matches!(
                updates[0],
                Update::Action(ActionUpdate::EngineRequired),
            ));
            assert!(matches!(
                &updates[1],
                Update::Compose(ComposeUpdate::RunEnded {
                    run: 1,
                    result: Err(_)
                }),
            ));
            assert!(matches!(
                &updates[2],
                Update::Compose(ComposeUpdate::LogsEnded {
                    session: 1,
                    error: Some(_)
                }),
            ));

            h.running.send_replace(true);
            settle().await;
            assert_eq!(
                h.runner.count(),
                1,
                "the open project's log starts with the engine",
            );
            assert!(h.runner.args(0).ends_with(&[
                "logs".to_owned(),
                "--follow".to_owned(),
                "--tail".to_owned(),
                "500".to_owned(),
            ]));
            h.runner.with(0, |p| p.print("web-1  | ready\n"));
            sleep(Duration::from_millis(60)).await;
            let logs = h.recorder.compose();
            assert_eq!(texts(&logs[0]), ["web-1  | ready"]);

            h.running.send_replace(false);
            settle().await;
            assert!(
                !h.runner.with(0, |p| p.alive.get()),
                "the log process is killed",
            );
            assert!(matches!(
                h.recorder.compose().as_slice(),
                [ComposeUpdate::LogsEnded {
                    session: 1,
                    error: Some(_)
                }],
            ));
            h.send(ComposeCommand::CloseLogs).await;
            h.running.send_replace(true);
            settle().await;
            assert_eq!(h.runner.count(), 1, "a closed log does not come back");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_queued_project_stop_does_not_run_on_the_next_engine() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            let stop = |run| ComposeCommand::Run {
                run,
                project: project(),
                op: ComposeOp::Stop,
            };
            h.commands.send(stop(1)).unwrap();
            h.running.send_replace(false);
            h.running.send_replace(true);
            settle().await;
            assert_eq!(h.runner.count(), 0);
            assert!(matches!(
                h.recorder.compose().as_slice(),
                [ComposeUpdate::RunEnded {
                    run: 1,
                    result: Err(_),
                }],
            ));
            h.send(stop(2)).await;
            assert_eq!(h.runner.count(), 1);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_project_stop_survives_repeated_clicks_but_ends_with_the_engine() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            for run in 1..=2 {
                h.send(ComposeCommand::Run {
                    run,
                    project: project(),
                    op: ComposeOp::Stop,
                })
                .await;
            }
            assert_eq!(h.runner.count(), 1);
            assert!(h.runner.with(0, |p| p.alive.get()));
            assert!(matches!(
                h.recorder.compose().as_slice(),
                [
                    ComposeUpdate::RunStarted { run: 1, .. },
                    ComposeUpdate::RunEnded {
                        run: 2,
                        result: Err(_)
                    },
                ],
            ));

            h.runner.with(0, |p| p.print("Stopping shop-web-1"));
            settle().await;
            h.running.send_replace(false);
            settle().await;
            assert!(!h.runner.with(0, |p| p.alive.get()));
            let updates = h.recorder.compose();
            assert_eq!(texts(&updates[0]), ["Stopping shop-web-1"]);
            assert!(matches!(
                &updates[1],
                ComposeUpdate::RunEnded { run: 1, result: Err(message) }
                    if message.contains("engine"),
            ));
            h.running.send_replace(true);
            settle().await;
            assert_eq!(h.runner.count(), 1, "an interrupted stop is never replayed");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn an_action_streams_its_output_and_reports_the_exit_code() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.send(ComposeCommand::Run {
                run: 7,
                project: project(),
                op: ComposeOp::Stop,
            })
            .await;
            assert_eq!(
                h.runner.args(0),
                [
                    "--ansi",
                    "never",
                    "--progress",
                    "plain",
                    "--project-name",
                    "shop",
                    "stop",
                ],
                "without its files, stop goes by the project name",
            );
            assert_eq!(
                h.runner.with(0, |p| p.line.host.clone()),
                "npipe:////./pipe/wisp-test",
            );
            for chunk in [" Container shop-web-1  Stop", "ping\n Container shop-web-1  St", "opped\n"] {
                h.runner.with(0, |p| p.print(chunk));
            }
            settle().await;
            let started = h.recorder.compose();
            assert!(matches!(
                started.as_slice(),
                [ComposeUpdate::RunStarted { run: 7, command }] if command.starts_with("docker compose --ansi never"),
            ));
            sleep(Duration::from_millis(60)).await;
            let output = h.recorder.compose();
            assert_eq!(output.len(), 1, "one batch per frame");
            assert_eq!(
                texts(&output[0]),
                [" Container shop-web-1  Stopping", " Container shop-web-1  Stopped"],
            );
            h.runner.with(0, |p| p.exit(0));
            settle().await;
            assert_eq!(
                h.recorder.compose(),
                [ComposeUpdate::RunEnded {
                    run: 7,
                    result: Ok(()),
                }],
            );

            h.send(ComposeCommand::Run {
                run: 8,
                project: project(),
                op: ComposeOp::Up,
            })
            .await;
            h.runner.with(1, |p| {
                p.print("no configuration file provided: not found");
                p.exit(14);
            });
            settle().await;
            let ended = h.recorder.compose();
            assert_eq!(
                texts(&ended[1]),
                ["no configuration file provided: not found"],
                "the unterminated last line is not lost",
            );
            assert_eq!(
                ended[2],
                ComposeUpdate::RunEnded {
                    run: 8,
                    result: Err("compose exited with code 14.".to_owned()),
                },
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn cancelling_kills_compose_and_a_missing_cli_is_reported() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.send(ComposeCommand::Run {
                run: 1,
                project: project(),
                op: ComposeOp::Pull,
            })
            .await;
            h.send(ComposeCommand::Cancel(99)).await;
            assert!(
                h.runner.with(0, |p| p.alive.get()),
                "another run's cancel is ignored",
            );
            h.send(ComposeCommand::Cancel(1)).await;
            assert!(!h.runner.with(0, |p| p.alive.get()));
            let updates = h.recorder.compose();
            assert_eq!(
                updates.last(),
                Some(&ComposeUpdate::RunEnded {
                    run: 1,
                    result: Err("Cancelled.".to_owned()),
                }),
            );

            h.runner.missing.set(true);
            h.send(ComposeCommand::Run {
                run: 2,
                project: project(),
                op: ComposeOp::Down { volumes: true },
            })
            .await;
            let updates = h.recorder.compose();
            assert!(
                matches!(
                    updates.last(),
                    Some(ComposeUpdate::RunEnded { run: 2, result: Err(message) })
                        if message.starts_with("Cannot start docker-compose.exe"),
                ),
                "{updates:?}",
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_log_that_ended_starts_again_after_an_action() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.send(ComposeCommand::Logs {
                session: 3,
                project: project(),
            })
            .await;
            h.runner.with(0, |p| p.exit(0));
            settle().await;
            assert_eq!(
                h.recorder.compose(),
                [ComposeUpdate::LogsEnded {
                    session: 3,
                    error: None,
                }],
                "compose logs ends when no container of the project runs",
            );
            h.send(ComposeCommand::Run {
                run: 1,
                project: project(),
                op: ComposeOp::Restart,
            })
            .await;
            h.runner.with(1, |p| p.exit(1));
            settle().await;
            assert_eq!(
                h.runner.count(),
                2,
                "a failed action leaves the log stopped",
            );
            h.send(ComposeCommand::Run {
                run: 2,
                project: project(),
                op: ComposeOp::Up,
            })
            .await;
            h.runner.with(2, |p| p.exit(0));
            settle().await;
            assert_eq!(h.runner.count(), 4);
            assert_eq!(h.runner.args(3)[4], "logs");
            assert!(h.runner.with(3, |p| p.alive.get()));
        })
        .await;
}

#[tokio::test]
async fn a_pasted_env_is_kept_with_the_project_and_removed_when_compose_rejects_it() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            let home = tempfile::tempdir().unwrap();
            let with_env = |run, dir: &std::path::Path| {
                let ComposeCommand::Create { run, mut draft } = create(run, dir) else {
                    unreachable!()
                };
                draft.env = "UPLOAD_LOCATION=./library\nDB_PASSWORD=private-env-value".into();
                ComposeCommand::Create { run, draft }
            };

            let rejected = home.path().join("rejected");
            h.send(with_env(1, &rejected)).await;
            wait_for(|| h.runner.count() == 1).await;
            let env = rejected.join(".env");
            assert!(std::fs::read_to_string(&env).unwrap().contains("DB_PASSWORD="));
            h.runner.with(0, |p| {
                let _ = p.events.send(ProcessEvent::Output(
                    LogSource::Stderr,
                    b"WARN[0000] The \"UPLOAD_LOCATION\" variable is not set.\ninvalid spec: :/app: empty section between colons\n".to_vec(),
                ));
                p.exit(1);
            });
            wait_for(|| !env.exists()).await;
            assert!(!rejected.join("compose.yaml").exists());

            let saved = home.path().join("saved");
            h.send(with_env(2, &saved)).await;
            wait_for(|| h.runner.count() == 2).await;
            h.runner.with(1, |p| p.exit(0));
            wait_for(|| h.runner.count() == 3).await;
            assert!(saved.join("compose.yaml").is_file());
            assert!(
                std::fs::read_to_string(saved.join(".env"))
                    .unwrap()
                    .ends_with("private-env-value\n"),
            );
            assert!(!format!("{:?}", h.recorder.compose()).contains("private-env-value"));
            h.runner.with(2, |p| p.exit(0));
        })
        .await;
}
