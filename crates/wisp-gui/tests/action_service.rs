#![allow(clippy::unwrap_used)]

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::stream;
use tokio::{
    sync::{mpsc, watch},
    task::LocalSet,
    time::sleep,
};
use wisp_gui::{
    services::{
        Sink, Update,
        docker::{
            ActionOptions, ActionUpdate, ApiError, ContainerOp, DockerControl, PruneScope,
            PullMessage, PullStream, Request, RunSpec, Target, actions,
            control::{ImageDetail, PruneReport},
        },
    },
    state::pull::PullPhase,
};

#[derive(Default)]
struct World {
    calls: Vec<String>,
    failing: HashSet<String>,
    pulls: Vec<mpsc::UnboundedSender<Result<PullMessage, ApiError>>>,
}

#[derive(Clone, Default)]
struct FakeControl(Rc<RefCell<World>>);

fn server_error(message: &str) -> ApiError {
    ApiError::Docker(bollard::errors::Error::DockerResponseServerError {
        status_code: 409,
        message: message.to_owned(),
    })
}

impl FakeControl {
    fn call(&self, call: String) -> Result<(), ApiError> {
        let mut world = self.0.borrow_mut();
        let fails = world.failing.contains(&call);
        world.calls.push(call.clone());
        if fails {
            return Err(server_error(&format!("conflict: {call}")));
        }
        Ok(())
    }

    fn fail(&self, call: &str) {
        self.0.borrow_mut().failing.insert(call.to_owned());
    }

    fn calls(&self) -> Vec<String> {
        self.0.borrow().calls.clone()
    }

    fn send(&self, message: PullMessage) {
        self.0
            .borrow()
            .pulls
            .last()
            .unwrap()
            .send(Ok(message))
            .unwrap();
    }

    fn end_pull(&self) {
        self.0.borrow_mut().pulls.clear();
    }

    fn pull_open(&self) -> bool {
        self.0.borrow().pulls.last().is_some_and(|p| !p.is_closed())
    }
}

impl DockerControl for FakeControl {
    async fn container(&self, id: &str, op: ContainerOp) -> Result<(), ApiError> {
        self.call(format!("{} {id}", op.verb()))
    }

    async fn remove_image(&self, reference: &str, force: bool) -> Result<(), ApiError> {
        self.call(format!("rmi {reference} force={force}"))
    }

    async fn tag_image(&self, source: &str, repository: &str, tag: &str) -> Result<(), ApiError> {
        self.call(format!("tag {source} {repository}:{tag}"))
    }

    async fn prune_images(&self, scope: PruneScope) -> Result<PruneReport, ApiError> {
        self.call(format!("prune {scope:?}"))?;
        Ok(PruneReport {
            deleted: 3,
            reclaimed: 1_230_000_000,
        })
    }

    fn pull(&self, reference: &str) -> PullStream {
        self.0.borrow_mut().calls.push(format!("pull {reference}"));
        let (sender, mut receiver) = mpsc::unbounded_channel();
        self.0.borrow_mut().pulls.push(sender);
        Box::pin(stream::poll_fn(move |cx| receiver.poll_recv(cx)))
    }

    async fn run(&self, spec: &RunSpec) -> Result<String, ApiError> {
        self.call(format!("run {}", spec.image))?;
        Ok("0123456789abcdef0123".to_owned())
    }

    async fn inspect_image(&self, reference: &str) -> Result<ImageDetail, ApiError> {
        self.call(format!("inspect {reference}"))?;
        Ok(ImageDetail {
            id: reference.to_owned(),
            ..ImageDetail::default()
        })
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<ActionUpdate>>>);

impl Recorder {
    fn sink(&self) -> Sink {
        let updates = self.0.clone();
        Arc::new(move |update| {
            if let Update::Action(update) = update {
                updates.lock().unwrap().push(update);
            }
        })
    }

    fn take(&self) -> Vec<ActionUpdate> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

struct Harness {
    api: FakeControl,
    trims: Rc<Cell<usize>>,
    recorder: Recorder,
    requests: mpsc::UnboundedSender<Request>,
    running: watch::Sender<bool>,
}

impl Harness {
    fn start(local: &LocalSet, running: bool) -> Self {
        let api = FakeControl::default();
        let recorder = Recorder::default();
        let (requests, receiver) = mpsc::unbounded_channel();
        let (running, watch) = watch::channel(running);
        let trims = Rc::new(Cell::new(0));
        let counted = trims.clone();
        local.spawn_local(actions::run(
            api.clone(),
            ActionOptions::default(),
            receiver,
            watch,
            recorder.sink(),
            actions::Hooks {
                after_prune: Box::new(move || counted.set(counted.get() + 1)),
                ..actions::Hooks::none()
            },
        ));
        Self {
            api,
            trims,
            recorder,
            requests,
            running,
        }
    }

    async fn send(&self, request: Request) {
        self.requests.send(request).unwrap();
        sleep(Duration::from_millis(1)).await;
    }
}

fn target(name: &str) -> Target {
    Target {
        id: format!("id-{name}"),
        name: name.to_owned(),
    }
}

fn message(id: &str, status: &str, current: i64, total: i64) -> PullMessage {
    PullMessage {
        id: Some(id.to_owned()),
        status: status.to_owned(),
        current: Some(current),
        total: Some(total),
    }
}

#[tokio::test(start_paused = true)]
async fn a_stopped_engine_gets_no_requests_and_offers_to_start_it() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, false);
            h.send(Request::Containers {
                op: ContainerOp::Stop,
                targets: vec![target("web")],
            })
            .await;
            h.send(Request::Pull("alpine:latest".to_owned())).await;
            h.send(Request::PruneImages(PruneScope::Dangling)).await;
            assert!(h.api.calls().is_empty(), "{:?}", h.api.calls());
            assert_eq!(h.recorder.take(), vec![ActionUpdate::EngineRequired; 3]);

            h.running.send_replace(true);
            h.send(Request::Containers {
                op: ContainerOp::Stop,
                targets: vec![target("web")],
            })
            .await;
            assert_eq!(h.api.calls(), ["stop id-web"]);
            assert!(
                h.recorder.take().is_empty(),
                "success shows through the events feed"
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_bulk_action_reports_failures_in_one_toast() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.api.fail("remove id-b");
            h.api.fail("remove id-c");
            h.send(Request::Containers {
                op: ContainerOp::Remove { volumes: true },
                targets: ["a", "b", "c", "d", "e"].map(target).to_vec(),
            })
            .await;
            let mut calls = h.api.calls();
            calls.sort();
            assert_eq!(
                calls,
                [
                    "remove id-a",
                    "remove id-b",
                    "remove id-c",
                    "remove id-d",
                    "remove id-e"
                ]
            );
            assert_eq!(
                h.recorder.take(),
                [ActionUpdate::Failed {
                    title: "Could not remove 2 containers".to_owned(),
                    message: "conflict: remove id-b (1 more failed)".to_owned(),
                }],
            );

            h.api.fail("rmi wisp-gui-test/tagged:1 force=false");
            h.send(Request::RemoveImages {
                references: vec!["wisp-gui-test/tagged:1".to_owned()],
                force: false,
            })
            .await;
            assert_eq!(
                h.recorder.take(),
                [ActionUpdate::Failed {
                    title: "Could not remove wisp-gui-test/tagged:1".to_owned(),
                    message: "conflict: rmi wisp-gui-test/tagged:1 force=false".to_owned(),
                }],
            );

            let id = "sha256:b116e155074440ffd9e449559433feb4cd2341eb3554b1da1c638c976e56451d".to_owned();
            h.api.fail(&format!("rmi {id} force=false"));
            h.send(Request::RemoveImages {
                references: vec![id],
                force: false,
            })
            .await;
            let failed = h.recorder.take();
            assert!(
                matches!(
                    failed.as_slice(),
                    [ActionUpdate::Failed { title, .. }] if title == "Could not remove b116e1550744",
                ),
                "untagged images go by their short ID: {failed:?}",
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn prune_run_tag_and_inspect_report_back() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.send(Request::PruneImages(PruneScope::Unused)).await;
            assert_eq!(h.trims.get(), 1, "a prune that freed space trims the disk");
            h.send(Request::Run(Box::new(RunSpec {
                image: "nginx:1.27".to_owned(),
                ..RunSpec::default()
            })))
            .await;
            h.send(Request::TagImage {
                source: "sha256:1".to_owned(),
                repository: "me/app".to_owned(),
                tag: "1".to_owned(),
            })
            .await;
            h.send(Request::InspectImage("sha256:1".to_owned())).await;
            assert_eq!(
                h.api.calls(),
                [
                    "prune Unused",
                    "run nginx:1.27",
                    "tag sha256:1 me/app:1",
                    "inspect sha256:1"
                ],
            );
            assert_eq!(
                h.recorder.take(),
                [
                    ActionUpdate::Succeeded {
                        title: "Reclaimed 1.23GB".to_owned(),
                        message: "Removed 3 images.".to_owned(),
                    },
                    ActionUpdate::Succeeded {
                        title: "Started 0123456789ab".to_owned(),
                        message: "From nginx:1.27".to_owned(),
                    },
                    ActionUpdate::ImageDetail(
                        "sha256:1".to_owned(),
                        Ok(ImageDetail {
                            id: "sha256:1".to_owned(),
                            ..ImageDetail::default()
                        }),
                    ),
                ],
            );

            h.api.fail("prune Dangling");
            h.send(Request::PruneImages(PruneScope::Dangling)).await;
            assert_eq!(h.trims.get(), 1, "a failed prune does not");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn pull_progress_is_throttled_and_ends_with_the_result() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.send(Request::Pull("alpine:latest".to_owned())).await;
            assert_eq!(h.api.calls(), ["pull alpine:latest"]);
            for current in 0..50 {
                h.api.send(message(
                    "a258b2a6b59a",
                    "Downloading",
                    current * 1000,
                    50_000,
                ));
            }
            sleep(Duration::from_millis(1)).await;
            let first = h.recorder.take();
            assert_eq!(
                first.len(),
                1,
                "only the initial state before the first frame"
            );

            sleep(Duration::from_millis(150)).await;
            let frames = h.recorder.take();
            assert_eq!(frames.len(), 1, "50 messages in one frame");
            let ActionUpdate::Pull(view) = &frames[0] else {
                panic!("{frames:?}");
            };
            assert_eq!(view.phase, PullPhase::Running);
            assert_eq!(view.lines[0].text(), "a258b2a6b59a: Downloading 49kB/50kB");

            h.api.send(message("a258b2a6b59a", "Pull complete", 0, 0));
            h.api.end_pull();
            sleep(Duration::from_millis(1)).await;
            let done = h.recorder.take();
            let Some(ActionUpdate::Pull(view)) = done.last() else {
                panic!("{done:?}");
            };
            assert_eq!(view.phase, PullPhase::Done);
            assert_eq!(view.lines[0].text(), "a258b2a6b59a: Pull complete");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_pull_drops_the_request() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.send(Request::Pull("alpine:latest".to_owned())).await;
            h.api.send(message("a258b2a6b59a", "Downloading", 1, 10));
            assert!(h.api.pull_open());
            h.send(Request::CancelPull).await;
            assert!(
                !h.api.pull_open(),
                "the stream, and with it the HTTP request, is dropped"
            );
            let updates = h.recorder.take();
            let Some(ActionUpdate::Pull(view)) = updates.last() else {
                panic!("{updates:?}");
            };
            assert_eq!(view.phase, PullPhase::Cancelled);

            h.running.send_replace(false);
            h.send(Request::CancelPull).await;
            assert!(h.recorder.take().is_empty(), "cancelling needs no engine");
        })
        .await;
}
