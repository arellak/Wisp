#![allow(clippy::unwrap_used)]

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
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
            ApiError, ContainerAction, DockerApi, DockerEvent, EventStream, FeedOptions, feed,
        },
    },
    state::resources::{Container, ContainerState, FeedStatus, Image, Network, Resources, Volume},
};

#[derive(Default)]
struct World {
    containers: Vec<Container>,
    calls: Vec<String>,
    unavailable: bool,
    streams: Vec<mpsc::UnboundedSender<Result<DockerEvent, ApiError>>>,
}

#[derive(Clone, Default)]
struct FakeApi(Rc<RefCell<World>>);

impl FakeApi {
    fn call(&self, name: String) -> Result<(), ApiError> {
        let mut world = self.0.borrow_mut();
        world.calls.push(name);
        if world.unavailable {
            return Err(ApiError::Docker(
                bollard::errors::Error::RequestTimeoutError,
            ));
        }
        Ok(())
    }

    fn calls(&self) -> Vec<String> {
        self.0.borrow().calls.clone()
    }

    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut().calls)
    }

    fn set_containers(&self, containers: Vec<Container>) {
        self.0.borrow_mut().containers = containers;
    }

    fn emit(&self, id: &str, action: ContainerAction) {
        let world = self.0.borrow();
        let stream = world.streams.last().expect("a subscription");
        stream
            .send(Ok(DockerEvent::Container {
                id: id.to_owned(),
                action,
            }))
            .unwrap();
    }

    fn drop_stream(&self) {
        self.0.borrow_mut().streams.clear();
    }

    fn open_streams(&self) -> usize {
        self.0
            .borrow()
            .streams
            .iter()
            .filter(|s| !s.is_closed())
            .count()
    }
}

impl DockerApi for FakeApi {
    async fn containers(&self, ids: Option<&[String]>) -> Result<Vec<Container>, ApiError> {
        self.call(match ids {
            Some(ids) => format!("containers {}", ids.join(",")),
            None => "containers".to_owned(),
        })?;
        let all = self.0.borrow().containers.clone();
        Ok(match ids {
            Some(ids) => all.into_iter().filter(|c| ids.contains(&c.id)).collect(),
            None => all,
        })
    }

    async fn images(&self) -> Result<Vec<Image>, ApiError> {
        self.call("images".to_owned())?;
        Ok(Vec::new())
    }

    async fn volumes(&self) -> Result<Vec<Volume>, ApiError> {
        self.call("volumes".to_owned())?;
        Ok(Vec::new())
    }

    async fn networks(&self) -> Result<Vec<Network>, ApiError> {
        self.call("networks".to_owned())?;
        Ok(Vec::new())
    }

    fn events(&self, _since: SystemTime) -> EventStream {
        self.0.borrow_mut().calls.push("events".to_owned());
        let (sender, mut receiver) = mpsc::unbounded_channel();
        self.0.borrow_mut().streams.push(sender);
        Box::pin(stream::poll_fn(move |cx| receiver.poll_recv(cx)))
    }
}

fn container(id: &str, state: ContainerState) -> Container {
    Container {
        id: id.to_owned(),
        name: id.to_owned(),
        image: "alpine".to_owned(),
        image_id: "sha256:alpine".to_owned(),
        oom_killed: false,
        state,
        status: state.label().to_owned(),
        created: 0,
        ports: Vec::new(),
        compose: None,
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

    fn statuses(updates: &[Update]) -> Vec<FeedStatus> {
        updates
            .iter()
            .filter_map(|u| match u {
                Update::Feed(status) => Some(status.clone()),
                _ => None,
            })
            .collect()
    }

    fn apply(updates: Vec<Update>, resources: &Resources) -> usize {
        let mut batches = 0;
        for update in updates {
            if let Update::Resources(changes) = update {
                batches += 1;
                resources.view().apply_all(changes);
            }
        }
        batches
    }
}

fn options() -> FeedOptions {
    FeedOptions::default()
}

struct Harness {
    api: FakeApi,
    recorder: Recorder,
    running: watch::Sender<bool>,
    resources: Resources,
}

impl Harness {
    fn start(local: &LocalSet, running: bool) -> Self {
        let api = FakeApi::default();
        let recorder = Recorder::default();
        let (sender, receiver) = watch::channel(running);
        local.spawn_local(feed::run(api.clone(), options(), receiver, recorder.sink()));
        Self {
            api,
            recorder,
            running: sender,
            resources: Resources::default(),
        }
    }

    fn sync(&self) -> (Vec<FeedStatus>, usize) {
        let updates = self.recorder.take();
        let statuses = Recorder::statuses(&updates);
        (statuses, Recorder::apply(updates, &self.resources))
    }

    fn states(&self) -> Vec<(String, ContainerState)> {
        self.resources
            .containers
            .items()
            .into_iter()
            .map(|c| (c.id, c.state))
            .collect()
    }
}

#[tokio::test(start_paused = true)]
async fn a_stopped_engine_gets_no_docker_api_calls() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, false);
            sleep(Duration::from_secs(60)).await;
            assert!(h.api.calls().is_empty(), "{:?}", h.api.calls());
            let (statuses, _) = h.sync();
            assert_eq!(statuses, [FeedStatus::Idle]);

            h.running.send_replace(true);
            sleep(Duration::from_millis(10)).await;
            let mut calls = h.api.take_calls();
            calls.sort();
            assert_eq!(
                calls,
                ["containers", "events", "images", "networks", "volumes"],
            );
            let (statuses, batches) = h.sync();
            assert_eq!(statuses, [FeedStatus::Loading, FeedStatus::Live]);
            assert_eq!(batches, 1);

            sleep(Duration::from_secs(600)).await;
            assert!(
                h.api.calls().is_empty(),
                "an idle GUI only keeps the events stream: {:?}",
                h.api.calls(),
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn events_update_the_store_and_bursts_share_one_refresh() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.api
                .set_containers(vec![container("web", ContainerState::Running)]);
            sleep(Duration::from_millis(10)).await;
            h.api.take_calls();
            h.sync();
            assert_eq!(h.states(), [("web".to_owned(), ContainerState::Running)]);

            h.api.emit("web", ContainerAction::Died);
            sleep(Duration::from_millis(20)).await;
            h.sync();
            assert_eq!(
                h.states(),
                [("web".to_owned(), ContainerState::Exited)],
                "the state applies within a frame, before the refresh",
            );

            let ids: Vec<String> = (0..20).map(|i| format!("svc{i:02}")).collect();
            h.api.set_containers(
                ids.iter()
                    .map(|id| container(id, ContainerState::Running))
                    .chain([container("web", ContainerState::Exited)])
                    .collect(),
            );
            for id in &ids {
                h.api.emit(id, ContainerAction::Created);
                h.api.emit(id, ContainerAction::Started);
            }
            sleep(Duration::from_millis(500)).await;
            assert_eq!(
                h.api.take_calls(),
                [format!("containers {},web", ids.join(","))],
                "one filtered list for the whole burst and the earlier event",
            );
            let (_, batches) = h.sync();
            assert!(batches <= 3, "{batches} UI updates for one burst");
            assert_eq!(h.resources.containers.len(), 21);
            assert!(
                h.states()
                    .iter()
                    .filter(|(id, _)| id != "web")
                    .all(|(_, state)| *state == ContainerState::Running),
            );

            h.api.emit("web", ContainerAction::Destroyed);
            sleep(Duration::from_millis(20)).await;
            h.sync();
            assert_eq!(h.resources.containers.len(), 20);
            assert!(h.api.take_calls().is_empty(), "a removal needs no API call");
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_dropped_stream_reconnects_with_backoff_and_resyncs() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.api.set_containers(vec![
                container("a", ContainerState::Running),
                container("b", ContainerState::Running),
            ]);
            sleep(Duration::from_millis(10)).await;
            h.sync();
            h.api.take_calls();

            h.api.set_containers(vec![
                container("b", ContainerState::Exited),
                container("c", ContainerState::Running),
            ]);
            h.api.0.borrow_mut().unavailable = true;
            h.api.drop_stream();
            sleep(Duration::from_millis(10)).await;
            let (statuses, _) = h.sync();
            assert_eq!(
                statuses,
                [FeedStatus::Reconnecting(
                    "the Docker events stream ended".to_owned()
                )],
            );

            sleep(Duration::from_secs(4)).await;
            let attempts = h
                .api
                .take_calls()
                .iter()
                .filter(|call| *call == "events")
                .count();
            assert_eq!(
                attempts, 4,
                "retries after 250, 500, 1000 and 2000 ms fit into 4 s",
            );
            assert_eq!(h.states().len(), 2, "rows stay while reconnecting");
            h.api.0.borrow_mut().unavailable = false;

            sleep(Duration::from_secs(5)).await;
            let (statuses, _) = h.sync();
            assert_eq!(statuses.last(), Some(&FeedStatus::Live));
            assert_eq!(
                h.states(),
                [
                    ("b".to_owned(), ContainerState::Exited),
                    ("c".to_owned(), ContainerState::Running),
                ],
            );
            assert_eq!(h.api.open_streams(), 1);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn stopping_the_engine_closes_the_stream_and_clears_the_lists() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.api
                .set_containers(vec![container("a", ContainerState::Running)]);
            sleep(Duration::from_millis(10)).await;
            h.sync();
            assert_eq!(h.api.open_streams(), 1);

            h.running.send_replace(false);
            sleep(Duration::from_millis(10)).await;
            assert_eq!(h.api.open_streams(), 0, "no stream holds the engine awake");
            let (statuses, _) = h.sync();
            assert_eq!(statuses, [FeedStatus::Idle]);
            assert!(h.resources.containers.is_empty());

            h.api.take_calls();
            h.api.drop_stream();
            sleep(Duration::from_secs(60)).await;
            assert!(h.api.calls().is_empty(), "{:?}", h.api.calls());

            h.running.send_replace(true);
            sleep(Duration::from_millis(10)).await;
            h.sync();
            assert_eq!(h.states(), [("a".to_owned(), ContainerState::Running)]);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn the_engine_stopping_during_a_retry_cancels_it() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let h = Harness::start(&local, true);
            h.api.0.borrow_mut().unavailable = true;
            sleep(Duration::from_millis(100)).await;
            h.running.send_replace(false);
            sleep(Duration::from_millis(10)).await;
            h.api.take_calls();
            sleep(Duration::from_secs(30)).await;
            assert!(h.api.calls().is_empty(), "{:?}", h.api.calls());
            let (statuses, _) = h.sync();
            assert_eq!(statuses.last(), Some(&FeedStatus::Idle));
        })
        .await;
}
