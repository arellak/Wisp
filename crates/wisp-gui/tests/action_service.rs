#![allow(clippy::unwrap_used)]

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    path::{Path, PathBuf},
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
            ActionOptions, ActionUpdate, ApiError, ContainerOp, DockerControl, DockerObjects,
            NetworkRequest, NetworkSpec, PruneScope, PullMessage, PullStream, Request, RunSpec,
            Target, VolumePrune, VolumeRequest, VolumeSpec, actions,
            control::{ImageDetail, PruneReport},
            objects::{NetworkDetail, VolumeDetail},
        },
        engine_queue,
    },
    state::pull::{PullFailure, PullPhase, PullView},
};

#[derive(Default)]
struct World {
    calls: Vec<String>,
    failing: HashSet<String>,
    held: HashSet<String>,
    unresponsive: HashSet<String>,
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

    fn fail_pull(&self, error: ApiError) {
        self.0
            .borrow()
            .pulls
            .last()
            .unwrap()
            .send(Err(error))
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
        self.call(format!("{} {id}", op.verb()))?;
        let unresponsive = self.0.borrow().unresponsive.contains(id);
        if unresponsive {
            sleep(Duration::from_secs(35)).await;
            return Err(ApiError::ShutdownUnconfirmed);
        }
        let held = self.0.borrow().held.contains(id);
        if held {
            std::future::pending::<()>().await;
        }
        Ok(())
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

impl DockerObjects for FakeControl {
    async fn create_volume(&self, spec: &VolumeSpec) -> Result<(), ApiError> {
        self.call(format!("volume create {} {}", spec.name, spec.driver))
    }

    async fn remove_volume(&self, name: &str) -> Result<(), ApiError> {
        self.call(format!("volume rm {name}"))
    }

    async fn prune_volumes(&self, scope: VolumePrune) -> Result<PruneReport, ApiError> {
        self.call(format!("volume prune {scope:?}"))?;
        Ok(PruneReport {
            deleted: 1,
            reclaimed: 2_000_000,
        })
    }

    async fn volume_sizes(&self) -> Result<Vec<(String, i64)>, ApiError> {
        self.call("system df".to_owned())?;
        Ok(vec![("data".to_owned(), 4096)])
    }

    async fn inspect_volume(&self, name: &str) -> Result<VolumeDetail, ApiError> {
        self.call(format!("volume inspect {name}"))?;
        Ok(VolumeDetail {
            name: name.to_owned(),
            ..VolumeDetail::default()
        })
    }

    async fn clone_volume(&self, source: &str, target: &str) -> Result<u64, ApiError> {
        self.call(format!("volume clone {source} {target}"))?;
        Ok(10_240)
    }

    async fn empty_volume(&self, name: &str, created: &str) -> Result<(), ApiError> {
        self.call(format!("volume empty {name} {created}"))
    }

    async fn export_volume(&self, name: &str, path: &Path, replace: bool) -> Result<u64, ApiError> {
        self.call(format!("volume export {name} {} {replace}", path.display()))?;
        Ok(10_240)
    }

    async fn import_volume(&self, name: &str, path: &Path) -> Result<u64, ApiError> {
        self.call(format!("volume import {name} {}", path.display()))?;
        Ok(10_240)
    }

    async fn create_network(&self, spec: &NetworkSpec) -> Result<(), ApiError> {
        self.call(format!(
            "network create {} {}",
            spec.name,
            spec.subnet.as_deref().unwrap_or("-"),
        ))
    }

    async fn remove_network(&self, id: &str) -> Result<(), ApiError> {
        self.call(format!("network rm {id}"))
    }

    async fn prune_networks(&self) -> Result<usize, ApiError> {
        self.call("network prune".to_owned())?;
        Ok(2)
    }

    async fn inspect_network(&self, id: &str) -> Result<NetworkDetail, ApiError> {
        self.call(format!("network inspect {id}"))?;
        Ok(NetworkDetail {
            id: id.to_owned(),
            ..NetworkDetail::default()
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
    starts: Rc<Cell<usize>>,
    recorder: Recorder,
    requests: engine_queue::Sender<Request>,
    running: watch::Sender<bool>,
}

impl Harness {
    fn start(local: &LocalSet, running: bool) -> Self {
        let api = FakeControl::default();
        let recorder = Recorder::default();
        let (running, watch) = watch::channel(running);
        let (requests, receiver) = engine_queue::channel(&watch);
        let trims = Rc::new(Cell::new(0));
        let counted = trims.clone();
        let starts = Rc::new(Cell::new(0));
        let started = starts.clone();
        local.spawn_local(actions::run(
            api.clone(),
            ActionOptions::default(),
            receiver,
            watch,
            recorder.sink(),
            actions::Hooks {
                after_prune: Box::new(move || counted.set(counted.get() + 1)),
                start_engine: Box::new(move || started.set(started.get() + 1)),
                ..actions::Hooks::none()
            },
        ));
        Self {
            api,
            trims,
            starts,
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
                generation: 1,
                op: ContainerOp::Stop,
                targets: vec![target("web")],
            })
            .await;
            h.send(Request::PruneImages(PruneScope::Dangling)).await;
            assert!(h.api.calls().is_empty(), "{:?}", h.api.calls());
            assert_eq!(
                h.recorder.take(),
                [
                    ActionUpdate::ContainersSettled {
                        generation: 1,
                        ids: vec!["id-web".to_owned()],
                    },
                    ActionUpdate::EngineRequired,
                    ActionUpdate::EngineRequired,
                ],
                "the GH-286 transition ends even when nothing was sent",
            );
            assert_eq!(h.starts.get(), 0, "only a pull starts the engine");

            h.running.send_replace(true);
            h.send(Request::Containers {
                generation: 2,
                op: ContainerOp::Stop,
                targets: vec![target("web")],
            })
            .await;
            assert_eq!(h.api.calls(), ["stop id-web"]);
            assert_eq!(
                h.recorder.take(),
                [ActionUpdate::ContainersSettled {
                    generation: 2,
                    ids: vec!["id-web".to_owned()],
                }],
                "success shows through the events feed",
            );
        })
        .await;
}

fn pull_views(updates: Vec<ActionUpdate>) -> Vec<PullView> {
    updates
        .into_iter()
        .map(|update| match update {
            ActionUpdate::Pull(view) => view,
            other => panic!("{other:?}"),
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_pull_starts_the_engine_and_waits_for_it() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, false);
            h.send(Request::Pull("alpine:3.20".to_owned())).await;
            assert_eq!(h.starts.get(), 1);
            assert!(h.api.calls().is_empty(), "nothing reaches a stopped engine");
            let views = pull_views(h.recorder.take());
            assert_eq!(views.len(), 1);
            assert_eq!(views[0].phase, PullPhase::Starting);
            assert_eq!(views[0].reference, "alpine:3.20");

            h.running.send_replace(true);
            sleep(Duration::from_millis(1)).await;
            assert_eq!(h.api.calls(), ["pull alpine:3.20"]);
            assert_eq!(pull_views(h.recorder.take())[0].phase, PullPhase::Running);
            h.api.send(message("a258b2a6b59a", "Pull complete", 0, 0));
            h.api.end_pull();
            sleep(Duration::from_millis(1)).await;
            let views = pull_views(h.recorder.take());
            assert_eq!(views.last().unwrap().phase, PullPhase::Done);
            assert_eq!(h.starts.get(), 1);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_pull_waiting_for_the_engine_can_be_cancelled_time_out_or_fail() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, false);
            h.send(Request::Pull("alpine:3.20".to_owned())).await;
            h.send(Request::CancelPull).await;
            let views = pull_views(h.recorder.take());
            assert_eq!(views.last().unwrap().phase, PullPhase::Cancelled);
            h.running.send_replace(true);
            sleep(Duration::from_millis(1)).await;
            h.running.send_replace(false);
            sleep(Duration::from_millis(1)).await;
            assert!(h.api.calls().is_empty(), "a cancelled pull stays cancelled");

            h.send(Request::Pull("alpine:3.20".to_owned())).await;
            h.recorder.take();
            sleep(ActionOptions::default().engine_start + Duration::from_secs(1)).await;
            let views = pull_views(h.recorder.take());
            let [failed] = views.as_slice() else {
                panic!("{views:?}");
            };
            assert_eq!(failed.phase, PullPhase::Failed);
            assert_eq!(failed.failure, Some(PullFailure::Engine));
            assert_eq!(
                failed.message,
                "The engine was not running after 180 seconds.",
            );

            h.send(Request::Pull("alpine:3.20".to_owned())).await;
            h.recorder.take();
            h.send(Request::EngineFailed("dockerd exited (1)".to_owned()))
                .await;
            let views = pull_views(h.recorder.take());
            assert_eq!(views[0].failure, Some(PullFailure::Engine));
            assert_eq!(views[0].message, "dockerd exited (1)");
            h.send(Request::EngineFailed("again".to_owned())).await;
            assert!(h.recorder.take().is_empty(), "only a waiting pull fails");
            assert_eq!(h.starts.get(), 3);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn pull_errors_are_sorted_for_the_dialog() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            for (error, failure) in [
                (
                    "toomanyrequests: You have reached your unauthenticated pull rate limit.",
                    PullFailure::RateLimit,
                ),
                (
                    "manifest for alpine:nope not found: manifest unknown: manifest unknown",
                    PullFailure::NotFound,
                ),
                (
                    "pull access denied for nosuch/thing, repository does not exist",
                    PullFailure::Denied,
                ),
            ] {
                h.send(Request::Pull("alpine:nope".to_owned())).await;
                h.api.fail_pull(ApiError::Docker(
                    bollard::errors::Error::DockerStreamError {
                        error: error.to_owned(),
                    },
                ));
                sleep(Duration::from_millis(1)).await;
                let views = pull_views(h.recorder.take());
                let last = views.last().unwrap();
                assert_eq!(last.phase, PullPhase::Failed, "{error}");
                assert_eq!(last.failure, Some(failure), "{error}");
                assert_eq!(last.message, error);
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_queued_stop_is_rejected_if_the_engine_restarts_before_dispatch() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            let stop = |generation| Request::Containers {
                generation,
                op: ContainerOp::Stop,
                targets: vec![target("web")],
            };
            // No yield between the click and both edges. The newest value is true.
            h.requests.send(stop(1)).unwrap();
            h.running.send_replace(false);
            h.running.send_replace(true);
            sleep(Duration::from_millis(1)).await;
            assert!(h.api.calls().is_empty());
            assert!(matches!(
                h.recorder.take().as_slice(),
                [
                    ActionUpdate::ContainersSettled { generation: 1, ids },
                    ActionUpdate::Failed { .. },
                ] if ids == &["id-web"],
            ));

            h.send(stop(2)).await;
            assert_eq!(h.api.calls(), ["stop id-web"]);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn completed_stops_settle_early_and_queued_stops_do_not_wake_a_stopped_engine() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            let names = ["a", "b", "c", "d", "e", "f"];
            h.api.0.borrow_mut().held = names[1..].iter().map(|n| format!("id-{n}")).collect();
            h.send(Request::Containers {
                generation: 3,
                op: ContainerOp::Stop,
                targets: names.map(target).to_vec(),
            })
            .await;
            assert_eq!(h.api.calls().len(), 5);
            assert_eq!(
                h.recorder.take(),
                [ActionUpdate::ContainersSettled {
                    generation: 3,
                    ids: vec!["id-a".to_owned()],
                }],
                "one slow container cannot hold the other transitions open",
            );
            h.send(Request::Containers {
                generation: 4,
                op: ContainerOp::Stop,
                targets: vec![target("later")],
            })
            .await;
            assert_eq!(h.api.calls().len(), 5, "the parallel limit spans requests");
            h.running.send_replace(false);
            sleep(Duration::from_millis(1)).await;
            h.running.send_replace(true);
            sleep(Duration::from_millis(1)).await;
            assert_eq!(h.api.calls().len(), 5, "nothing is replayed after restart");
            let mut settled = Vec::new();
            for update in h.recorder.take() {
                if let ActionUpdate::ContainersSettled { generation, ids } = update {
                    settled.extend(ids.into_iter().map(|id| (generation, id)));
                }
            }
            settled.sort();
            let mut expected: Vec<_> = names[1..].iter().map(|n| (3, format!("id-{n}"))).collect();
            expected.push((4, "id-later".to_owned()));
            assert_eq!(settled, expected);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_probe_settles_the_whole_batch_before_sending_another_wave() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            let names = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];
            h.api.0.borrow_mut().unresponsive.insert("id-a".to_owned());
            h.api.0.borrow_mut().held = names[1..4].iter().map(|n| format!("id-{n}")).collect();
            h.send(Request::Containers {
                generation: 1,
                op: ContainerOp::Stop,
                targets: names.map(target).to_vec(),
            })
            .await;
            assert_eq!(h.api.calls().len(), 4);
            sleep(Duration::from_secs(35)).await;
            assert_eq!(
                h.api.calls().len(),
                4,
                "no second wave on an unreachable API",
            );
            let mut settled = Vec::new();
            let mut errors = Vec::new();
            for update in h.recorder.take() {
                match update {
                    ActionUpdate::ContainersSettled { generation: 1, ids } => settled.extend(ids),
                    ActionUpdate::Failed { title, message } => errors.push((title, message)),
                    other => panic!("unexpected update: {other:?}"),
                }
            }
            settled.sort();
            assert_eq!(settled, names.map(|n| format!("id-{n}")));
            assert_eq!(errors.len(), 1);
            assert!(errors[0].0.contains("confirm"));
            assert!(errors[0].1.contains("8 requests were not sent"));
            h.send(Request::Containers {
                generation: 2,
                op: ContainerOp::Stop,
                targets: vec![target("later")],
            })
            .await;
            assert_eq!(h.api.calls().len(), 5, "a fresh action can use the slots");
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
                generation: 5,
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
                ],
            );
            assert_eq!(
                h.recorder.take(),
                [
                    ActionUpdate::ContainersSettled {
                        generation: 5,
                        ids: ["a", "b", "c", "d", "e"].map(|n| format!("id-{n}")).to_vec(),
                    },
                    ActionUpdate::Failed {
                        title: "Could not remove 2 containers".to_owned(),
                        message: "conflict: remove id-b (1 more failed)".to_owned(),
                    },
                ],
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
            h.send(Request::InspectImage("sha256:1".to_owned(), 42))
                .await;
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
                        42,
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
                "only the initial state before the first frame",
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
                "the stream, and with it the HTTP request, is dropped",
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

#[tokio::test(start_paused = true)]
async fn volume_requests_reach_the_engine_and_report_back() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, false);
            h.send(Request::Volume(VolumeRequest::Sizes)).await;
            h.send(Request::Volume(VolumeRequest::Remove(vec![
                "data".to_owned(),
            ])))
            .await;
            assert!(h.api.calls().is_empty(), "nothing reaches a stopped engine");
            assert_eq!(h.recorder.take(), vec![ActionUpdate::EngineRequired; 2]);

            h.running.send_replace(true);
            let archive = PathBuf::from(r"C:\Users\me\Downloads\data.tar");
            h.send(Request::Volume(VolumeRequest::Create(VolumeSpec {
                name: "data".to_owned(),
                driver: "local".to_owned(),
                labels: Vec::new(),
            })))
            .await;
            h.send(Request::Volume(VolumeRequest::Sizes)).await;
            h.send(Request::Volume(VolumeRequest::Inspect("data".to_owned())))
                .await;
            h.send(Request::Volume(VolumeRequest::Export {
                name: "data".to_owned(),
                path: archive.clone(),
                replace: false,
            }))
            .await;
            h.send(Request::Volume(VolumeRequest::Import {
                name: "copy".to_owned(),
                path: archive,
            }))
            .await;
            h.send(Request::Volume(VolumeRequest::Clone {
                source: "data".into(),
                target: "new-copy".into(),
            }))
            .await;
            h.send(Request::Volume(VolumeRequest::Empty {
                name: "data".into(),
                created: "2026-10-15T12:00:00Z".into(),
            }))
            .await;
            h.send(Request::Volume(VolumeRequest::Prune(VolumePrune::All)))
                .await;
            assert_eq!(
                h.api.calls(),
                [
                    "volume create data local",
                    "system df",
                    "volume inspect data",
                    r"volume export data C:\Users\me\Downloads\data.tar false",
                    r"volume import copy C:\Users\me\Downloads\data.tar",
                    "volume clone data new-copy",
                    "volume empty data 2026-10-15T12:00:00Z",
                    "volume prune All",
                ],
            );
            assert_eq!(
                h.trims.get(),
                1,
                "a volume prune that freed space trims the disk",
            );
            assert_eq!(
                h.recorder.take(),
                [
                    ActionUpdate::VolumeSizes(Ok(vec![("data".to_owned(), 4096)])),
                    ActionUpdate::VolumeDetail(
                        "data".to_owned(),
                        Ok(VolumeDetail {
                            name: "data".to_owned(),
                            ..VolumeDetail::default()
                        }),
                    ),
                    ActionUpdate::Succeeded {
                        title: "Exported data".to_owned(),
                        message: r"10.2kB to C:\Users\me\Downloads\data.tar".to_owned(),
                    },
                    ActionUpdate::Succeeded {
                        title: "Imported into copy".to_owned(),
                        message: r"10.2kB from C:\Users\me\Downloads\data.tar".to_owned(),
                    },
                    ActionUpdate::Succeeded {
                        title: "Cloned data".to_owned(),
                        message: "10.2kB copied to new-copy".to_owned(),
                    },
                    ActionUpdate::Succeeded {
                        title: "Emptied data".to_owned(),
                        message: "The volume is empty and keeps its name and labels.".to_owned(),
                    },
                    ActionUpdate::Succeeded {
                        title: "Reclaimed 2.00MB".to_owned(),
                        message: "Removed 1 volume.".to_owned(),
                    },
                ],
            );

            h.api.fail("volume rm b");
            h.api.fail("system df");
            h.api.fail("volume empty busy 1");
            h.send(Request::Volume(VolumeRequest::Remove(
                ["a", "b"].map(str::to_owned).to_vec(),
            )))
            .await;
            h.send(Request::Volume(VolumeRequest::Sizes)).await;
            h.send(Request::Volume(VolumeRequest::Empty {
                name: "busy".into(),
                created: "1".into(),
            }))
            .await;
            assert_eq!(
                h.recorder.take(),
                [
                    ActionUpdate::Failed {
                        title: "Could not remove b".to_owned(),
                        message: "conflict: volume rm b".to_owned(),
                    },
                    ActionUpdate::VolumeSizes(Err("conflict: system df".to_owned())),
                    ActionUpdate::Failed {
                        title: "Could not empty busy".to_owned(),
                        message: "conflict: volume empty busy 1".to_owned(),
                    },
                ],
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn network_requests_reach_the_engine_and_report_back() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.send(Request::Network(NetworkRequest::Create(NetworkSpec {
                name: "backend".to_owned(),
                subnet: Some("172.30.0.0/16".to_owned()),
                ..NetworkSpec::default()
            })))
            .await;
            h.api.fail("network rm id-front");
            h.send(Request::Network(NetworkRequest::Remove(vec![
                target("back"),
                target("front"),
            ])))
            .await;
            h.send(Request::Network(NetworkRequest::Prune)).await;
            h.send(Request::Network(NetworkRequest::Inspect("n1".to_owned())))
                .await;
            assert_eq!(
                h.api.calls(),
                [
                    "network create backend 172.30.0.0/16",
                    "network rm id-back",
                    "network rm id-front",
                    "network prune",
                    "network inspect n1",
                ],
            );
            assert_eq!(
                h.recorder.take(),
                [
                    ActionUpdate::Failed {
                        title: "Could not remove front".to_owned(),
                        message: "conflict: network rm id-front".to_owned(),
                    },
                    ActionUpdate::Succeeded {
                        title: "Pruned networks".to_owned(),
                        message: "Removed 2 unused networks.".to_owned(),
                    },
                    ActionUpdate::NetworkDetail(
                        "n1".to_owned(),
                        Ok(NetworkDetail {
                            id: "n1".to_owned(),
                            ..NetworkDetail::default()
                        }),
                    ),
                ],
            );
            assert_eq!(h.trims.get(), 0, "networks hold no disk space");
        })
        .await;
}
