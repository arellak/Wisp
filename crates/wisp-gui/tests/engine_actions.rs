#![allow(clippy::unwrap_used, clippy::print_stderr)]

//! GPU tests use an isolated fake engine. The ignored test (GH-48, GH-50)
//! needs a running Wisp engine on a test pipe and
//! a docker CLI: `WISP_GUI_TEST_PIPE=<pipe> WISP_GUI_TEST_DOCKER=<docker.exe> cargo test -p
//! wisp-gui --test engine_actions -- --ignored --nocapture`.

#[cfg(windows)]
#[path = "engine_actions/gpu.rs"]
mod gpu;

#[cfg(windows)]
#[tokio::test]
async fn stop_and_restart_allow_a_long_grace_period_without_overriding_it() {
    slow_shutdown(true).await;
}

#[cfg(windows)]
#[tokio::test]
async fn an_unresponsive_engine_releases_a_stop_without_retrying_it() {
    slow_shutdown(false).await;
}

#[cfg(windows)]
async fn slow_shutdown(answer_ping: bool) {
    use tokio::io::{AsyncWriteExt, BufReader};
    use wisp_engine::relay::http;
    use wisp_gui::services::docker::{ApiError, DockerControl};
    use wisp_ipc::docker_pipe::DockerPipeListener;

    for op in [ContainerOp::Stop, ContainerOp::Restart] {
        let name = format!(
            "wisp-test-{}-{answer_ping}-{}",
            op.verb(),
            std::process::id(),
        );
        let mut pipe = DockerPipeListener::bind(&name).unwrap();
        let api = BollardApi::for_pipe(&name).unwrap();
        let action = api.container("web", op);
        tokio::pin!(action);
        let receive = async {
            let mut stream = BufReader::new(pipe.accept().await.unwrap());
            let head = http::read_head(&mut stream).await.unwrap().unwrap();
            let request = http::parse_request(&head).unwrap();
            assert_eq!(request.method, "POST");
            assert_eq!(request.path(), format!("/containers/web/{}", op.verb()));
            assert!(!request.target.contains("t="), "keep the container's grace");
            stream.into_inner()
        };
        let mut stream = tokio::select! {
            result = &mut action => panic!("no Docker request: {result:?}"),
            stream = receive => stream,
            () = sleep(Duration::from_secs(5)) => panic!("fake Docker request timed out"),
        };
        // Advance only after the actual pipe I/O to avoid auto-advancing past it.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
        let mut ping = tokio::select! {
            result = &mut action => panic!("the client abandoned the grace period: {result:?}"),
            stream = async {
                let mut stream = BufReader::new(pipe.accept().await.unwrap());
                let head = http::read_head(&mut stream).await.unwrap().unwrap();
                let request = http::parse_request(&head).unwrap();
                assert_eq!(request.path(), "/_ping", "never retry the mutation");
                stream.into_inner()
            } => stream,
            () = sleep(Duration::from_secs(5)) => panic!("expected a Docker health probe"),
        };
        if !answer_ping {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(6)).await;
            let result = tokio::time::timeout(Duration::from_secs(1), action)
                .await
                .expect("a failed probe releases the action slot");
            tokio::time::resume();
            assert!(matches!(result, Err(ApiError::ShutdownUnconfirmed)));
            continue;
        }
        ping.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
            .await
            .unwrap();
        tokio::select! {
            result = &mut action => panic!("a healthy probe must not settle the action: {result:?}"),
            () = sleep(Duration::from_millis(25)) => {}
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::time::resume();
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), action)
            .await
            .unwrap()
            .unwrap();
    }
}

use std::{
    collections::BTreeMap,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::Value;
use tokio::{sync::watch, task::LocalSet, time::sleep};
use wisp_gui::{
    services::{
        Sink, Update,
        docker::{
            ActionOptions, ActionUpdate, BollardApi, ContainerOp, FeedOptions, PruneScope, Request,
            Target, actions, control::RestartPolicy, feed,
        },
        engine_queue,
    },
    state::{
        pull::PullPhase,
        reference,
        resources::{ContainerState, FeedStatus, Resources},
        run_form::{self, RunForm},
    },
};

const IMAGE: &str = "busybox:1.36";
const WAIT: Duration = Duration::from_secs(30);
const CONTAINERS: [&str; 4] = [
    "wisp-gui-run-a",
    "wisp-gui-run-b",
    "wisp-gui-act",
    "wisp-gui-oom",
];

struct Env {
    pipe: String,
    docker: String,
}

impl Env {
    fn from_env() -> Self {
        Self {
            pipe: std::env::var("WISP_GUI_TEST_PIPE").expect("WISP_GUI_TEST_PIPE"),
            docker: std::env::var("WISP_GUI_TEST_DOCKER").expect("WISP_GUI_TEST_DOCKER"),
        }
    }

    fn docker(&self, args: &[&str]) -> (bool, String) {
        let output = Command::new(&self.docker)
            .args(args)
            .env("DOCKER_HOST", format!("npipe:////./pipe/{}", self.pipe))
            .output()
            .unwrap();
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        (output.status.success(), text)
    }

    fn inspect(&self, name: &str) -> Value {
        let (ok, text) = self.docker(&["inspect", name]);
        assert!(ok, "{text}");
        serde_json::from_str::<Value>(&text).unwrap()[0].clone()
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Update>>>);

impl Recorder {
    fn sink(&self) -> Sink {
        let updates = self.0.clone();
        Arc::new(move |update| updates.lock().unwrap().push(update))
    }
}

struct Harness {
    recorder: Recorder,
    resources: Resources,
    requests: engine_queue::Sender<Request>,
    actions: Vec<ActionUpdate>,
    live: bool,
}

impl Harness {
    fn drain(&mut self) {
        let updates = std::mem::take(&mut *self.recorder.0.lock().unwrap());
        for update in updates {
            match update {
                Update::Resources(changes) => self.resources.view().apply_all(changes),
                Update::Feed(status) => self.live = status == FeedStatus::Live,
                Update::Action(ActionUpdate::ContainersSettled { .. }) => {}
                Update::Action(action) => self.actions.push(action),
                _ => {}
            }
        }
    }

    async fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) -> Duration {
        let started = Instant::now();
        loop {
            self.drain();
            if done(self) {
                return started.elapsed();
            }
            assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
            sleep(Duration::from_millis(5)).await;
        }
    }

    fn state(&self, name: &str) -> Option<ContainerState> {
        self.resources
            .containers
            .items()
            .into_iter()
            .find(|c| c.name == name)
            .map(|c| c.state)
    }

    fn oom_killed(&self, name: &str) -> bool {
        self.resources
            .containers
            .items()
            .into_iter()
            .any(|c| c.name == name && c.oom_killed && c.state == ContainerState::Exited)
    }

    fn has_image(&self, key: &str) -> bool {
        self.resources.images.items().iter().any(|i| i.key == key)
    }

    fn take_actions(&mut self) -> Vec<ActionUpdate> {
        self.drain();
        std::mem::take(&mut self.actions)
    }
}

/// The lines `docker pull` leaves on a terminal: the last status per ID, in order of appearance.
fn cli_pull_lines(output: &str) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    let mut last: BTreeMap<String, String> = BTreeMap::new();
    for line in output.lines().filter(|l| !l.trim().is_empty()) {
        let key = match line.split_once(": ") {
            Some((id, _)) if !id.contains(' ') && id != "Digest" && id != "Status" => id.to_owned(),
            _ => line.to_owned(),
        };
        if !last.contains_key(&key) {
            order.push(key.clone());
        }
        last.insert(key, line.trim_end().to_owned());
    }
    order.into_iter().map(|key| last[&key].clone()).collect()
}

fn without(mut value: Value, paths: &[&str]) -> Value {
    for path in paths {
        if let Some(object) = value.as_object_mut() {
            object.remove(*path);
        }
    }
    value
}

async fn feed_snapshot(pipe: &str) -> Vec<wisp_gui::state::resources::Container> {
    let api = BollardApi::for_pipe(pipe).unwrap();
    wisp_gui::services::docker::DockerApi::containers(&api, None)
        .await
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "needs a running engine: set WISP_GUI_TEST_PIPE and WISP_GUI_TEST_DOCKER"]
async fn actions_against_a_real_engine() {
    let env = Env::from_env();
    for name in CONTAINERS {
        env.docker(&["rm", "-f", name]);
    }
    env.docker(&["rmi", "-f", IMAGE, "wisp-gui-test/tagged:1"]);

    let local = LocalSet::new();
    local
        .run_until(async {
            let api = BollardApi::for_pipe(&env.pipe).unwrap();
            let recorder = Recorder::default();
            let (running_tx, running) = watch::channel(true);
            let (requests, receiver) = engine_queue::channel(&running);
            local.spawn_local(feed::run(
                api.clone(),
                FeedOptions::default(),
                running.clone(),
                recorder.sink(),
            ));
            local.spawn_local(actions::run(
                api,
                ActionOptions::default(),
                receiver,
                running,
                recorder.sink(),
                actions::Hooks::none(),
            ));
            let mut h = Harness {
                recorder,
                resources: Resources::default(),
                requests,
                actions: Vec::new(),
                live: false,
            };
            h.until("the feed", |h| h.live).await;

            // Pull with progress, compared with `docker pull` of the same image.
            let pull_name = reference::parse("busybox:1.36").unwrap().pull_name();
            h.requests.send(Request::Pull(pull_name)).unwrap();
            let mut frames = 0;
            let mut with_progress = 0;
            let started = Instant::now();
            let lines = loop {
                h.drain();
                let mut finished = None;
                for action in std::mem::take(&mut h.actions) {
                    if let ActionUpdate::Pull(view) = action {
                        frames += 1;
                        with_progress += usize::from(view.lines.iter().any(|l| l.fraction.is_some()));
                        if view.phase != PullPhase::Running {
                            assert_eq!(view.phase, PullPhase::Done, "{}", view.message);
                            finished = Some(view.lines.iter().map(|l| l.text()).collect::<Vec<_>>());
                        }
                    }
                }
                if let Some(lines) = finished {
                    break lines;
                }
                assert!(started.elapsed() < Duration::from_secs(120), "pull timed out");
                sleep(Duration::from_millis(5)).await;
            };
            eprintln!("GUI pull: {frames} frames, {with_progress} with progress bars, {:?}", started.elapsed());
            eprintln!("GUI pull lines:\n  {}", lines.join("\n  "));
            let appeared = h.until("the pulled image", |h| h.has_image(IMAGE)).await;
            eprintln!("pulled image in the list {appeared:?} after the pull ended");

            assert!(env.docker(&["rmi", IMAGE]).0);
            let (ok, output) = env.docker(&["pull", IMAGE]);
            assert!(ok, "{output}");
            let mut cli = cli_pull_lines(&output);
            assert_eq!(cli.pop().as_deref(), Some("docker.io/library/busybox:1.36"));
            eprintln!("CLI pull lines:\n  {}", cli.join("\n  "));
            assert_eq!(lines, cli, "the GUI shows what docker pull shows");

            // Run dialog: the GUI's container and the CLI's container from the shown command.
            let form = RunForm {
                gpu: String::new(),
                image: IMAGE.to_owned(),
                name: "wisp-gui-run-a".to_owned(),
                ports: "80\n127.0.0.1::81/udp".to_owned(),
                env: "MODE=test\nGREETING=hello world".to_owned(),
                volumes: "wisp-gui-test-data:/data\n/cache".to_owned(),
                restart: RestartPolicy::OnFailure,
            };
            let spec = run_form::parse(&form).unwrap();
            let command = run_form::command(&spec, &env.pipe);
            eprintln!("Run dialog command: {command}");
            h.requests.send(Request::Run(Box::new(spec))).unwrap();
            h.until("the run", |h| !h.actions.is_empty()).await;
            assert!(
                matches!(h.take_actions().as_slice(), [ActionUpdate::Succeeded { .. }]),
                "the GUI ran the container",
            );
            let cli_args = [
                "run", "-d", "--name", "wisp-gui-run-b", "-p", "80", "-p", "127.0.0.1::81/udp",
                "-e", "MODE=test", "-e", "GREETING=hello world", "-v",
                "wisp-gui-test-data:/data", "-v", "/cache", "--restart", "on-failure", IMAGE,
            ];
            assert_eq!(
                command,
                format!(
                    "docker --host npipe:////./pipe/{} run -d --name wisp-gui-run-a -p 80 -p 127.0.0.1::81/udp -e MODE=test \
                     -e 'GREETING=hello world' -v wisp-gui-test-data:/data -v /cache \
                     --restart on-failure busybox:1.36",
                    env.pipe,
                ),
                "the CLI container below runs the command the dialog shows",
            );
            let (ok, output) = env.docker(&cli_args);
            assert!(ok, "{output}");
            let (gui, cli) = (env.inspect("wisp-gui-run-a"), env.inspect("wisp-gui-run-b"));
            let config = |c: &Value| {
                let mut config = without(c["Config"].clone(), &["Hostname"]);
                if let Some(env) = config["Env"].as_array_mut() {
                    env.sort_by_key(ToString::to_string);
                }
                config
            };
            assert_eq!(config(&gui), config(&cli), "Config");
            let host = |c: &Value| {
                let mut host = c["HostConfig"].clone();
                for value in host.as_object_mut().unwrap().values_mut() {
                    if value.as_array().is_some_and(Vec::is_empty) {
                        *value = Value::Null;
                    }
                }
                host
            };
            assert_eq!(host(&gui), host(&cli), "HostConfig, with [] the same as null");
            let mounts = |c: &Value| {
                let mut mounts: Vec<(String, String)> = c["Mounts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| (m["Type"].to_string(), m["Destination"].to_string()))
                    .collect();
                mounts.sort();
                mounts
            };
            assert_eq!(mounts(&gui), mounts(&cli), "Mounts");
            eprintln!("GUI and CLI containers have equal Config, HostConfig and mounts");

            // Container actions, reflected through the events feed.
            let (ok, output) = env.docker(&[
                "run", "-d", "--stop-timeout", "1", "--name", "wisp-gui-act", IMAGE, "sleep", "600",
            ]);
            assert!(ok, "{output}");
            let id = output.trim().to_owned();
            h.until("the new container", |h| h.state("wisp-gui-act") == Some(ContainerState::Running)).await;
            let target = vec![Target {
                id: id.clone(),
                name: "wisp-gui-act".to_owned(),
            }];
            for (op, expected) in [
                (ContainerOp::Pause, Some(ContainerState::Paused)),
                (ContainerOp::Unpause, Some(ContainerState::Running)),
                (ContainerOp::Stop, Some(ContainerState::Exited)),
                (ContainerOp::Start, Some(ContainerState::Running)),
                (ContainerOp::Restart, Some(ContainerState::Running)),
                (ContainerOp::Remove { volumes: true }, None),
            ] {
                h.requests
                    .send(Request::Containers {
                        generation: 1,
                        op,
                        targets: target.clone(),
                    })
                    .unwrap();
                let stopped = std::cell::Cell::new(op != ContainerOp::Restart);
                let took = h
                    .until(op.verb(), |h| {
                        let state = h.state("wisp-gui-act");
                        if state == Some(ContainerState::Exited) {
                            stopped.set(true);
                        }
                        stopped.get() && state == expected
                    })
                    .await;
                let failed = h.take_actions();
                assert!(failed.is_empty(), "{op:?} failed: {failed:?}");
                eprintln!("{:8} reflected in the list after {took:?}", op.verb());
            }

            h.requests
                .send(Request::Containers {
                    generation: 2,
                    op: ContainerOp::Stop,
                    targets: vec![Target {
                        id: "wisp-gui-missing".to_owned(),
                        name: "wisp-gui-missing".to_owned(),
                    }],
                })
                .unwrap();
            h.until("the failure", |h| !h.actions.is_empty()).await;
            let failed = h.take_actions();
            eprintln!("failure toast: {failed:?}");
            assert!(matches!(
                failed.as_slice(),
                [ActionUpdate::Failed { title, message }]
                    if title == "Could not stop wisp-gui-missing" && message.contains("No such container"),
            ));

            // A container over its memory limit shows up as killed for memory.
            let (_, output) = env.docker(&[
                "run", "--name", "wisp-gui-oom", "-m", "32m", "--memory-swap", "32m", IMAGE, "sh",
                "-c", "x=$(head -c 200000000 /dev/zero | tr '\\0' a); echo ${#x}",
            ]);
            let inspected = env.inspect("wisp-gui-oom");
            eprintln!(
                "oom container: OOMKilled {} ExitCode {} ({})",
                inspected["State"]["OOMKilled"],
                inspected["State"]["ExitCode"],
                output.trim(),
            );
            assert_eq!(inspected["State"]["OOMKilled"], true);
            let took = h.until("the OOM mark", |h| h.oom_killed("wisp-gui-oom")).await;
            eprintln!("OOM kill shown after {took:?}");
            let fresh = feed_snapshot(&env.pipe).await;
            assert!(
                fresh.iter().any(|c| c.name == "wisp-gui-oom" && c.oom_killed),
                "a fresh list knows it too",
            );

            // Images: tag, remove, refuse an image in use, prune.
            let image_id = h
                .resources
                .images
                .items()
                .into_iter()
                .find(|i| i.key == IMAGE)
                .unwrap()
                .id;
            h.requests
                .send(Request::TagImage {
                    source: image_id.clone(),
                    repository: "wisp-gui-test/tagged".to_owned(),
                    tag: "1".to_owned(),
                })
                .unwrap();
            let took = h.until("the tag", |h| h.has_image("wisp-gui-test/tagged:1")).await;
            eprintln!("tag reflected after {took:?}");
            h.requests
                .send(Request::RemoveImages {
                    references: vec!["wisp-gui-test/tagged:1".to_owned()],
                    force: false,
                })
                .unwrap();
            let took = h.until("the untag", |h| !h.has_image("wisp-gui-test/tagged:1")).await;
            eprintln!("untag reflected after {took:?}");
            h.requests
                .send(Request::RemoveImages {
                    references: vec![image_id],
                    force: false,
                })
                .unwrap();
            h.until("the refusal", |h| !h.actions.is_empty()).await;
            let refused = h.take_actions();
            eprintln!("in-use removal: {refused:?}");
            assert!(matches!(refused.as_slice(), [ActionUpdate::Failed { .. }]));
            let used = h
                .resources
                .images
                .items()
                .into_iter()
                .find(|i| i.key == IMAGE)
                .unwrap()
                .containers;
            assert_eq!(used, 3, "the two run containers and the OOM one use the image");

            h.requests.send(Request::PruneImages(PruneScope::Dangling)).unwrap();
            h.until("the prune", |h| !h.actions.is_empty()).await;
            let pruned = h.take_actions();
            eprintln!("prune: {pruned:?}");
            assert!(matches!(pruned.as_slice(), [ActionUpdate::Succeeded { .. }]));

            running_tx.send_replace(false);
            h.requests.send(Request::PruneImages(PruneScope::Dangling)).unwrap();
            h.until("the engine gate", |h| !h.actions.is_empty()).await;
            assert_eq!(h.take_actions(), [ActionUpdate::EngineRequired]);
        })
        .await;

    for name in CONTAINERS {
        env.docker(&["rm", "-f", "-v", name]);
    }
    env.docker(&["volume", "rm", "wisp-gui-test-data"]);
    env.docker(&["rmi", "-f", IMAGE]);
}
