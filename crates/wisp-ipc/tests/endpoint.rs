#![allow(clippy::unwrap_used)]

use std::{
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{sync::oneshot, task::JoinHandle, time::timeout};
use wisp_core::{EngineState, ErrorCode, HasErrorCode};
use wisp_ipc::{
    Client, ClientError, Endpoint, ErrorPayload, Event, EventBus, Handler, Instance, Method,
    PeerInfo, Reply, Server, Subscription, Topic, acquire,
};

const WAIT: Duration = Duration::from_secs(10);

fn unique_endpoint(purpose: &str) -> Endpoint {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    Endpoint::named(&format!(
        "wisp-test-{purpose}-{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
    ))
    .unwrap()
}

struct FakeEngine {
    events: EventBus,
    state: Mutex<EngineState>,
}

impl FakeEngine {
    fn set(&self, state: EngineState) {
        *self.state.lock().unwrap() = state.clone();
        self.events.publish(Event::EngineState(state));
    }
}

impl Handler for FakeEngine {
    async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
        match method {
            Method::GetState => Ok(Reply::State(self.state.lock().unwrap().clone())),
            Method::StartEngine => {
                self.set(EngineState::Starting);
                self.set(EngineState::Running);
                Ok(Reply::Ok)
            }
            other => Err(ErrorPayload::new(ErrorCode::NotImplemented, other.name())),
        }
    }
}

struct RunningServer {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl RunningServer {
    async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        timeout(WAIT, &mut self.task).await.unwrap().unwrap();
    }
}

async fn start_server(endpoint: &Endpoint) -> RunningServer {
    let Instance::Primary(listener) = acquire(endpoint, PeerInfo::new("test")).await.unwrap()
    else {
        panic!("{endpoint} is already taken");
    };
    let events = EventBus::new();
    let engine = FakeEngine {
        events: events.clone(),
        state: Mutex::new(EngineState::Stopped),
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let server = Server::new(listener, engine, events);
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));
    RunningServer {
        stop: Some(stop),
        task,
    }
}

async fn next_state(subscription: &mut Subscription) -> EngineState {
    match timeout(WAIT, subscription.recv()).await.unwrap() {
        Some(Event::EngineState(state)) => state,
        other => panic!("expected an engine state event, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_change_reaches_every_subscriber() {
    let endpoint = unique_endpoint("subscribers");
    let server = start_server(&endpoint).await;

    let first = Client::connect(&endpoint, PeerInfo::new("gui"))
        .await
        .unwrap();
    let second = Client::connect(&endpoint, PeerInfo::new("tray"))
        .await
        .unwrap();
    let mut first_states = first.subscribe(Topic::EngineState).await.unwrap();
    let mut second_states = second.subscribe(Topic::EngineState).await.unwrap();
    let mut first_logs = first.subscribe(Topic::Log).await.unwrap();

    assert_eq!(first.get_state().await.unwrap(), EngineState::Stopped);
    second.start_engine().await.unwrap();

    for states in [&mut first_states, &mut second_states] {
        assert_eq!(next_state(states).await, EngineState::Starting);
        assert_eq!(next_state(states).await, EngineState::Running);
    }
    assert!(
        timeout(Duration::from_millis(100), first_logs.recv())
            .await
            .is_err(),
        "log subscribers must not receive engine state events",
    );
    assert_eq!(first.get_state().await.unwrap(), EngineState::Running);

    server.stop().await;
    assert_eq!(timeout(WAIT, first_states.recv()).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_instance_detects_the_first() {
    let endpoint = unique_endpoint("single-instance");
    let server = start_server(&endpoint).await;

    match acquire(&endpoint, PeerInfo::new("wispd")).await.unwrap() {
        Instance::Secondary(client) => {
            assert_eq!(client.server().server.name, "wispd");
            assert_eq!(client.get_state().await.unwrap(), EngineState::Stopped);
        }
        Instance::Primary(_) => panic!("a second instance must not become the server"),
    }

    server.stop().await;
    assert!(matches!(
        acquire(&endpoint, PeerInfo::new("wispd")).await.unwrap(),
        Instance::Primary(_),
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connecting_without_a_server_is_ipc_unavailable() {
    let endpoint = unique_endpoint("absent");
    let err = Client::connect(&endpoint, PeerInfo::new("cli"))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ClientError::Unavailable { .. }), "{err:?}");
    assert_eq!(err.code(), ErrorCode::IpcUnavailable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_on_one_connection_run_concurrently() {
    let endpoint = unique_endpoint("concurrent");
    let server = start_server(&endpoint).await;
    let client = Client::connect(&endpoint, PeerInfo::new("cli"))
        .await
        .unwrap();
    let (a, b, c) = tokio::join!(client.get_state(), client.stop_engine(), client.get_state());
    assert_eq!(a.unwrap(), EngineState::Stopped);
    assert_eq!(b.unwrap_err().code(), ErrorCode::NotImplemented);
    assert_eq!(c.unwrap(), EngineState::Stopped);
    server.stop().await;
}
