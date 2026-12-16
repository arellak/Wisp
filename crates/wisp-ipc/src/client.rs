use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{
        mpsc::{self, error::TrySendError},
        oneshot,
    },
    task::JoinHandle,
    time::timeout,
};
use tracing::{debug, warn};
use wisp_core::{
    Config, EngineState, ErrorCode, HasErrorCode,
    disk::{CompactParams, CompactResult, DiskReport, TrimResult},
    metrics::MetricsSample,
    resources::EngineStats,
};

use crate::{
    codec::{self, CodecError, read_frame, read_message, write_message},
    endpoint::Endpoint,
    protocol::{
        ClientMessage, EngineVersions, ErrorPayload, Event, Hello, HelloAck, Method, Outcome,
        PROTOCOL_VERSION, PeerInfo, ProtocolVersion, Rejection, Reply, RequestId, Response,
        ServerMessage, ShowGui, Topic, VersionInfo, decode_server_message, fast_task_version,
    },
    transport::{self, ConnectError},
    update::{DowngradeUpdate, InstallUpdate, UpdateState},
};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const ENGINE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Compacting a large VHDX, or trimming one, can take far longer than an engine start.
pub const DISK_REQUEST_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const EVENT_BUFFER: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("wispd is not running: cannot open {endpoint}: {source}")]
    Unavailable {
        endpoint: String,
        #[source]
        source: io::Error,
    },
    #[error("the control endpoint {endpoint} is owned by another account")]
    Untrusted { endpoint: String },
    #[error("cannot open the control endpoint {endpoint}: {source}")]
    Connect {
        endpoint: String,
        #[source]
        source: io::Error,
    },
    #[error("wispd speaks protocol {server}, this client speaks {client}")]
    VersionMismatch {
        client: ProtocolVersion,
        server: ProtocolVersion,
    },
    #[error("this task requires IPC {required} or later, wispd speaks {server}")]
    UnsupportedTask {
        required: ProtocolVersion,
        server: ProtocolVersion,
    },
    #[error("handshake with wispd failed: {0}")]
    Handshake(String),
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error(transparent)]
    Remote(ErrorPayload),
    #[error("the connection to wispd was closed")]
    Disconnected,
    #[error("wispd sent an unexpected reply to `{method}`")]
    UnexpectedReply { method: &'static str },
    #[error("wispd sent a response this client cannot decode: {0}")]
    InvalidResponse(String),
    #[error("wispd did not answer `{method}` within {after:?}")]
    Timeout {
        method: &'static str,
        after: Duration,
    },
}

impl HasErrorCode for ClientError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Unavailable { .. } | Self::Connect { .. } | Self::Disconnected => {
                ErrorCode::IpcUnavailable
            }
            Self::Untrusted { .. } => ErrorCode::PermissionDenied,
            Self::VersionMismatch { .. } | Self::UnsupportedTask { .. } => {
                ErrorCode::IpcVersionMismatch
            }
            Self::Handshake(_) | Self::UnexpectedReply { .. } | Self::InvalidResponse(_) => {
                ErrorCode::IpcProtocol
            }
            Self::Timeout { .. } => ErrorCode::IpcTimeout,
            Self::Codec(e) => e.code(),
            Self::Remote(e) => e.code,
        }
    }
}

type Answer = Result<Reply, ClientError>;

#[derive(Default)]
struct State {
    closed: bool,
    pending: HashMap<RequestId, oneshot::Sender<Answer>>,
    topics: HashMap<Topic, HashMap<RequestId, mpsc::Sender<Event>>>,
}

struct Shared {
    state: Mutex<State>,
    outbox: mpsc::UnboundedSender<Vec<u8>>,
    next_id: AtomicU64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next_id(&self) -> RequestId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.pending.clear();
        state.topics.clear();
    }

    fn enqueue(&self, state: &State, frame: Vec<u8>) -> Result<(), ClientError> {
        if state.closed {
            return Err(ClientError::Disconnected);
        }
        self.outbox
            .send(frame)
            .map_err(|_| ClientError::Disconnected)
    }

    fn register(
        self: &Arc<Self>,
        state: &mut State,
        id: RequestId,
        frame: Vec<u8>,
    ) -> Result<Pending, ClientError> {
        self.enqueue(state, frame)?;
        let (sender, answer) = oneshot::channel();
        state.pending.insert(id, sender);
        Ok(Pending {
            shared: self.clone(),
            id,
            answer,
        })
    }
}

struct Pending {
    shared: Arc<Shared>,
    id: RequestId,
    answer: oneshot::Receiver<Answer>,
}

impl Pending {
    async fn wait(mut self, method: &'static str, after: Duration) -> Answer {
        match timeout(after, &mut self.answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(ClientError::Disconnected),
            Err(_) => Err(ClientError::Timeout { method, after }),
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.shared.lock().pending.remove(&self.id);
    }
}

pub struct Client {
    shared: Arc<Shared>,
    server: HelloAck,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Client {
    pub async fn connect(endpoint: &Endpoint, client: PeerInfo) -> Result<Self, ClientError> {
        let stream = transport::connect(endpoint, CONNECT_TIMEOUT)
            .await
            .map_err(|e| {
                let endpoint = endpoint.to_string();
                match e {
                    ConnectError::Unavailable(source) => {
                        ClientError::Unavailable { endpoint, source }
                    }
                    ConnectError::Untrusted => ClientError::Untrusted { endpoint },
                    ConnectError::Io(source) => ClientError::Connect { endpoint, source },
                }
            })?;
        Self::over(stream, client).await
    }

    pub(crate) async fn over<S>(stream: S, client: PeerInfo) -> Result<Self, ClientError>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let hello = ClientMessage::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            client,
        });
        write_message(&mut writer, &hello).await?;
        let answer = timeout(
            HANDSHAKE_TIMEOUT,
            read_message::<_, ServerMessage>(&mut reader),
        )
        .await
        .map_err(|_| ClientError::Handshake("wispd did not answer hello in time".to_owned()))??;
        let server = match answer {
            Some(ServerMessage::HelloAck(ack)) => ack,
            Some(ServerMessage::Error { error }) => return Err(ClientError::Remote(error)),
            Some(other) => {
                return Err(ClientError::Handshake(format!(
                    "expected hello_ack, got {other:?}",
                )));
            }
            None => return Err(ClientError::Disconnected),
        };
        if !PROTOCOL_VERSION.is_compatible_with(server.protocol_version) {
            return Err(ClientError::VersionMismatch {
                client: PROTOCOL_VERSION,
                server: server.protocol_version,
            });
        }
        let (outbox, frames) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            outbox,
            next_id: AtomicU64::new(1),
        });
        Ok(Self {
            reader: tokio::spawn(read_loop(reader, shared.clone())),
            writer: tokio::spawn(write_loop(writer, frames, shared.clone())),
            shared,
            server,
        })
    }

    pub fn server(&self) -> &HelloAck {
        &self.server
    }

    /// Check a whole group before submitting any of its jobs.
    pub fn check_fast_task(
        &self,
        request: &wisp_agent_proto::task::TaskRequest,
    ) -> Result<(), ClientError> {
        let server = self.server.protocol_version;
        let required = fast_task_version(request);
        if server < required {
            return Err(ClientError::UnsupportedTask { required, server });
        }
        Ok(())
    }

    pub async fn request(&self, method: Method) -> Result<Reply, ClientError> {
        let after = default_timeout(&method);
        self.request_with_timeout(method, after).await
    }

    pub async fn request_with_timeout(
        &self,
        method: Method,
        after: Duration,
    ) -> Result<Reply, ClientError> {
        if let Method::FastTask(request) = &method {
            self.check_fast_task(request)?;
        }
        let name = method.name();
        let id = self.shared.next_id();
        let frame = codec::encode(&ClientMessage::Request { id, method })?;
        let pending = self.shared.register(&mut self.shared.lock(), id, frame)?;
        pending.wait(name, after).await
    }

    pub async fn subscribe(&self, topic: Topic) -> Result<Subscription, ClientError> {
        let (sender, events) = mpsc::channel(EVENT_BUFFER);
        let id = self.shared.next_id();
        let frame = codec::encode(&ClientMessage::Subscribe { id, topic })?;
        let pending = {
            let mut state = self.shared.lock();
            let pending = self.shared.register(&mut state, id, frame)?;
            state.topics.entry(topic).or_default().insert(id, sender);
            pending
        };
        let subscription = Subscription {
            shared: self.shared.clone(),
            topic,
            id,
            events,
        };
        pending.wait("subscribe", REQUEST_TIMEOUT).await?;
        Ok(subscription)
    }

    pub async fn get_state(&self) -> Result<EngineState, ClientError> {
        match self.request(Method::GetState).await? {
            Reply::State(state) => Ok(state),
            _ => Err(ClientError::UnexpectedReply {
                method: Method::GetState.name(),
            }),
        }
    }

    pub async fn get_config(&self) -> Result<Config, ClientError> {
        match self.request(Method::GetConfig).await? {
            Reply::Config(config) => Ok(*config),
            _ => Err(ClientError::UnexpectedReply {
                method: Method::GetConfig.name(),
            }),
        }
    }

    pub async fn get_version(&self) -> Result<VersionInfo, ClientError> {
        match self.request(Method::GetVersion).await? {
            Reply::Version(version) => Ok(version),
            _ => Err(ClientError::UnexpectedReply {
                method: Method::GetVersion.name(),
            }),
        }
    }

    pub async fn get_stats(&self) -> Result<EngineStats, ClientError> {
        match self.request(Method::GetStats).await? {
            Reply::Stats(stats) => Ok(*stats),
            _ => Err(ClientError::UnexpectedReply {
                method: Method::GetStats.name(),
            }),
        }
    }

    /// `None` while the engine is not running.
    pub async fn get_engine_versions(&self) -> Result<Option<EngineVersions>, ClientError> {
        match self.request(Method::GetEngineVersions).await? {
            Reply::EngineVersions(versions) => Ok(versions),
            _ => Err(ClientError::UnexpectedReply {
                method: Method::GetEngineVersions.name(),
            }),
        }
    }

    /// The recent samples of the `metrics` topic, oldest first (since 1.3).
    pub async fn get_metrics(&self) -> Result<Vec<MetricsSample>, ClientError> {
        match self.request(Method::GetMetrics).await? {
            Reply::Metrics(samples) => Ok(samples),
            _ => Err(ClientError::UnexpectedReply {
                method: Method::GetMetrics.name(),
            }),
        }
    }

    pub async fn disk_usage(&self) -> Result<DiskReport, ClientError> {
        match self.request(Method::DiskUsage).await? {
            Reply::Disk(report) => Ok(*report),
            _ => Err(ClientError::UnexpectedReply {
                method: Method::DiskUsage.name(),
            }),
        }
    }

    pub async fn disk_trim(&self) -> Result<TrimResult, ClientError> {
        match self.request(Method::DiskTrim).await? {
            Reply::DiskTrim(result) => Ok(result),
            _ => Err(ClientError::UnexpectedReply {
                method: Method::DiskTrim.name(),
            }),
        }
    }

    pub async fn disk_compact(&self) -> Result<CompactResult, ClientError> {
        self.disk_compact_with(CompactParams::default()).await
    }

    /// Default params go out as a 1.2 request, which every wispd understands; others need
    /// [`COMPACT_PARAMS_VERSION`].
    pub async fn disk_compact_with(
        &self,
        params: CompactParams,
    ) -> Result<CompactResult, ClientError> {
        let method = Method::DiskCompact((params != CompactParams::default()).then_some(params));
        let name = method.name();
        match self.request(method).await? {
            Reply::DiskCompact(result) => Ok(result),
            _ => Err(ClientError::UnexpectedReply { method: name }),
        }
    }

    /// What wispd knows about updates (since 1.7).
    pub async fn get_update(&self) -> Result<UpdateState, ClientError> {
        self.update_reply(Method::GetUpdate).await
    }

    /// Starts a check now and returns the state it starts from (since 1.7).
    pub async fn check_update(&self) -> Result<UpdateState, ClientError> {
        self.update_reply(Method::CheckUpdate).await
    }

    /// Runs the verified installer; wispd exits for it (since 1.7).
    pub async fn install_update(&self, params: InstallUpdate) -> Result<(), ClientError> {
        self.expect_ok(Method::InstallUpdate(params)).await
    }

    /// Goes back to the release before a failed update (since 1.7).
    pub async fn downgrade_update(&self, params: DowngradeUpdate) -> Result<(), ClientError> {
        self.expect_ok(Method::DowngradeUpdate(params)).await
    }

    async fn update_reply(&self, method: Method) -> Result<UpdateState, ClientError> {
        let name = method.name();
        match self.request(method).await? {
            Reply::Update(state) => Ok(*state),
            _ => Err(ClientError::UnexpectedReply { method: name }),
        }
    }

    pub async fn set_config(&self, config: Config) -> Result<(), ClientError> {
        self.expect_ok(Method::SetConfig(Box::new(config))).await
    }

    /// Only for an explicit change to the user's reporting preference.
    pub async fn set_config_with_telemetry(&self, config: Config) -> Result<(), ClientError> {
        self.expect_ok(Method::SetConfigWithTelemetry(Box::new(config)))
            .await
    }

    pub async fn start_engine(&self) -> Result<(), ClientError> {
        self.expect_ok(Method::StartEngine).await
    }

    pub async fn stop_engine(&self) -> Result<(), ClientError> {
        self.expect_ok(Method::StopEngine).await
    }

    pub async fn restart_engine(&self) -> Result<(), ClientError> {
        self.expect_ok(Method::RestartEngine).await
    }

    pub async fn reset_engine(&self, confirmation: String) -> Result<(), ClientError> {
        self.expect_ok(Method::ResetEngine(confirmation)).await
    }

    pub async fn purge_engine(&self, confirmation: String) -> Result<(), ClientError> {
        self.expect_ok(Method::PurgeEngine(confirmation)).await
    }

    pub async fn shutdown(&self) -> Result<(), ClientError> {
        self.expect_ok(Method::Shutdown).await
    }

    pub async fn show_gui(&self, request: ShowGui) -> Result<(), ClientError> {
        self.expect_ok(Method::ShowGui(request)).await
    }

    async fn expect_ok(&self, method: Method) -> Result<(), ClientError> {
        let name = method.name();
        match self.request(method).await? {
            Reply::Ok => Ok(()),
            _ => Err(ClientError::UnexpectedReply { method: name }),
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
        self.shared.close();
    }
}

fn default_timeout(method: &Method) -> Duration {
    match method {
        Method::StartEngine | Method::StopEngine | Method::RestartEngine => ENGINE_REQUEST_TIMEOUT,
        Method::DiskUsage | Method::FastTask(_) => ENGINE_REQUEST_TIMEOUT,
        Method::DiskTrim
        | Method::DiskCompact(_)
        | Method::ResetEngine(_)
        | Method::PurgeEngine(_) => DISK_REQUEST_TIMEOUT,
        _ => REQUEST_TIMEOUT,
    }
}

pub struct Subscription {
    shared: Arc<Shared>,
    topic: Topic,
    id: RequestId,
    events: mpsc::Receiver<Event>,
}

impl Subscription {
    pub fn topic(&self) -> Topic {
        self.topic
    }

    pub async fn recv(&mut self) -> Option<Event> {
        self.events.recv().await
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        let Some(subscribers) = state.topics.get_mut(&self.topic) else {
            return;
        };
        subscribers.remove(&self.id);
        if !subscribers.is_empty() {
            return;
        }
        state.topics.remove(&self.topic);
        let id = self.shared.next_id();
        let unsubscribe = ClientMessage::Unsubscribe {
            id,
            topic: self.topic,
        };
        let sent = codec::encode(&unsubscribe)
            .map_err(ClientError::from)
            .and_then(|frame| self.shared.enqueue(&state, frame));
        if let Err(e) = sent {
            debug!(error = %e, topic = ?self.topic, "cannot unsubscribe");
        }
    }
}

async fn read_loop<R>(mut reader: R, shared: Arc<Shared>)
where
    R: AsyncRead + Unpin,
{
    loop {
        match read_frame(&mut reader).await {
            Ok(Some(frame)) => match decode_server_message(&frame) {
                Ok(message) => dispatch(&shared, message),
                Err(Rejection {
                    id: Some(id),
                    error,
                }) => {
                    warn!(%error, id, "failing a request whose response this client cannot decode");
                    if let Some(answer) = shared.lock().pending.remove(&id) {
                        let _ = answer.send(Err(ClientError::InvalidResponse(error.message)));
                    }
                }
                Err(Rejection { id: None, error }) => {
                    warn!(%error, "dropping a control message this client cannot decode");
                }
            },
            Ok(None) => break,
            Err(e) => {
                debug!(error = %e, "control connection failed");
                break;
            }
        }
    }
    shared.close();
}

fn dispatch(shared: &Shared, message: ServerMessage) {
    match message {
        ServerMessage::Response(Response { id, outcome }) => {
            if let Some(answer) = shared.lock().pending.remove(&id) {
                let _ = answer.send(match outcome {
                    Outcome::Result(reply) => Ok(reply),
                    Outcome::Error(error) => Err(ClientError::Remote(error)),
                });
            }
        }
        ServerMessage::Event(event) => {
            let topic = event.topic();
            if let Some(subscribers) = shared.lock().topics.get(&topic) {
                for subscriber in subscribers.values() {
                    if let Err(TrySendError::Full(_)) = subscriber.try_send(event.clone()) {
                        warn!(?topic, "a subscriber is not keeping up, dropping an event");
                    }
                }
            }
        }
        ServerMessage::Error { error } => warn!(%error, "wispd reported a protocol error"),
        ServerMessage::HelloAck(_) => warn!("ignoring a repeated hello_ack"),
    }
}

async fn write_loop<W>(
    mut writer: W,
    mut frames: mpsc::UnboundedReceiver<Vec<u8>>,
    shared: Arc<Shared>,
) where
    W: AsyncWrite + Unpin,
{
    while let Some(frame) = frames.recv().await {
        let written = async {
            writer.write_all(&frame).await?;
            writer.flush().await
        };
        if let Err(e) = written.await {
            debug!(error = %e, "writing to the control connection failed");
            shared.close();
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::{Value, json};
    use tokio::io::{DuplexStream, WriteHalf, duplex};

    use super::*;

    const WAIT: Duration = Duration::from_secs(10);

    type Seen = Arc<Mutex<Vec<ClientMessage>>>;

    struct Fake {
        client: Arc<Client>,
        seen: Seen,
        inject: mpsc::UnboundedSender<Value>,
    }

    impl Fake {
        fn seen(&self) -> Vec<ClientMessage> {
            self.seen.lock().unwrap().clone()
        }

        fn subscribed(&self) -> HashSet<Topic> {
            let mut topics = HashSet::new();
            for message in self.seen() {
                match message {
                    ClientMessage::Subscribe { topic, .. } => {
                        topics.insert(topic);
                    }
                    ClientMessage::Unsubscribe { topic, .. } => {
                        topics.remove(&topic);
                    }
                    _ => {}
                }
            }
            topics
        }

        async fn round_trip(&self) {
            timeout(WAIT, self.client.get_state())
                .await
                .unwrap()
                .unwrap();
        }
    }

    fn answer(message: &ClientMessage) -> Option<Value> {
        match message {
            ClientMessage::Request {
                id,
                method: Method::GetState,
            } => Some(json!({
                "type": "response",
                "id": id,
                "result": {"state": {"status": "stopped"}},
            })),
            ClientMessage::Request {
                id,
                method: Method::GetVersion,
            } => Some(json!({
                "type": "response",
                "id": id,
                "result": {"state": {"status": "paused"}},
            })),
            ClientMessage::Subscribe { id, .. } | ClientMessage::Unsubscribe { id, .. } => {
                Some(json!({"type": "response", "id": id, "result": "ok"}))
            }
            ClientMessage::Request { .. } | ClientMessage::Hello(_) => None,
        }
    }

    async fn write_raw(writer: &mut WriteHalf<DuplexStream>, value: &Value) {
        let body = value.to_string();
        let len = u32::try_from(body.len()).unwrap();
        writer.write_all(&len.to_le_bytes()).await.unwrap();
        writer.write_all(body.as_bytes()).await.unwrap();
    }

    async fn fake_server() -> Fake {
        let (client_end, server_end) = duplex(64 * 1024);
        let seen = Seen::default();
        let (inject, mut injected) = mpsc::unbounded_channel::<Value>();
        let recorded = seen.clone();
        tokio::spawn(async move {
            let (mut reader, mut writer) = tokio::io::split(server_end);
            let _: ClientMessage = read_message(&mut reader).await.unwrap().unwrap();
            let ack = ServerMessage::HelloAck(HelloAck {
                protocol_version: PROTOCOL_VERSION,
                server: PeerInfo::new("fake"),
            });
            write_message(&mut writer, &ack).await.unwrap();
            loop {
                tokio::select! {
                    message = read_message::<_, ClientMessage>(&mut reader) => {
                        let Ok(Some(message)) = message else {
                            break;
                        };
                        let reply = answer(&message);
                        recorded.lock().unwrap().push(message);
                        if let Some(reply) = reply {
                            write_raw(&mut writer, &reply).await;
                        }
                    }
                    Some(value) = injected.recv() => write_raw(&mut writer, &value).await,
                }
            }
        });
        let client = Client::over(client_end, PeerInfo::new("test"))
            .await
            .unwrap();
        Fake {
            client: Arc::new(client),
            seen,
            inject,
        }
    }

    fn engine_event(status: &str) -> Value {
        json!({"type": "event", "topic": "engine_state", "payload": {"status": status}})
    }

    #[tokio::test]
    async fn undecodable_response_fails_its_request() {
        let fake = fake_server().await;
        let err = timeout(WAIT, fake.client.get_version())
            .await
            .expect("the request must not hang")
            .unwrap_err();
        assert!(matches!(err, ClientError::InvalidResponse(_)), "{err:?}");
        assert_eq!(err.code(), ErrorCode::IpcProtocol);
        assert!(fake.client.shared.lock().pending.is_empty());
        fake.round_trip().await;
    }

    #[tokio::test]
    async fn undecodable_event_is_dropped() {
        let fake = fake_server().await;
        let mut states = fake.client.subscribe(Topic::EngineState).await.unwrap();
        fake.inject.send(engine_event("paused")).unwrap();
        fake.inject.send(engine_event("running")).unwrap();
        assert_eq!(
            timeout(WAIT, states.recv()).await.unwrap(),
            Some(Event::EngineState(EngineState::Running)),
        );
    }

    #[tokio::test]
    async fn unanswered_request_times_out() {
        let fake = fake_server().await;
        let after = Duration::from_millis(50);
        let err = fake
            .client
            .request_with_timeout(Method::ShowGui(ShowGui::default()), after)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClientError::Timeout { method: "show_gui", after: a } if a == after),
            "{err:?}",
        );
        assert_eq!(err.code(), ErrorCode::IpcTimeout);
        assert!(fake.client.shared.lock().pending.is_empty());
        fake.round_trip().await;
    }

    #[test]
    fn engine_methods_get_a_longer_timeout() {
        assert_eq!(default_timeout(&Method::GetState), REQUEST_TIMEOUT);
        assert_eq!(
            default_timeout(&Method::StartEngine),
            ENGINE_REQUEST_TIMEOUT,
        );
        assert_eq!(
            default_timeout(&Method::DiskCompact(None)),
            DISK_REQUEST_TIMEOUT,
        );
    }

    #[tokio::test]
    async fn last_dropped_subscription_unsubscribes() {
        let fake = fake_server().await;
        let mut first = fake.client.subscribe(Topic::EngineState).await.unwrap();
        let mut second = fake.client.subscribe(Topic::EngineState).await.unwrap();
        fake.inject.send(engine_event("running")).unwrap();
        let running = Some(Event::EngineState(EngineState::Running));
        assert_eq!(timeout(WAIT, first.recv()).await.unwrap(), running);
        assert_eq!(timeout(WAIT, second.recv()).await.unwrap(), running);

        drop(first);
        fake.inject.send(engine_event("stopping")).unwrap();
        assert_eq!(
            timeout(WAIT, second.recv()).await.unwrap(),
            Some(Event::EngineState(EngineState::Stopping)),
        );
        fake.round_trip().await;
        assert!(fake.subscribed().contains(&Topic::EngineState));
        assert!(
            !fake
                .seen()
                .iter()
                .any(|m| matches!(m, ClientMessage::Unsubscribe { .. })),
        );

        drop(second);
        fake.round_trip().await;
        assert!(fake.subscribed().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_subscribe_and_drop_stay_in_sync() {
        let fake = fake_server().await;
        let churn = |count: usize| {
            (0..count)
                .map(|_| {
                    let client = fake.client.clone();
                    tokio::spawn(async move {
                        let subscription = client.subscribe(Topic::Log).await.unwrap();
                        tokio::task::yield_now().await;
                        drop(subscription);
                    })
                })
                .collect::<Vec<_>>()
        };
        for task in churn(64) {
            timeout(WAIT, task).await.unwrap().unwrap();
        }
        fake.round_trip().await;
        assert!(fake.subscribed().is_empty());

        let kept = fake.client.subscribe(Topic::Log).await.unwrap();
        for task in churn(64) {
            timeout(WAIT, task).await.unwrap().unwrap();
        }
        fake.round_trip().await;
        assert_eq!(fake.subscribed(), HashSet::from([Topic::Log]));

        drop(kept);
        fake.round_trip().await;
        assert!(fake.subscribed().is_empty());
    }

    #[tokio::test]
    async fn dropping_the_client_ends_subscriptions() {
        let fake = fake_server().await;
        let mut states = fake.client.subscribe(Topic::EngineState).await.unwrap();
        drop(fake);
        assert_eq!(timeout(WAIT, states.recv()).await.unwrap(), None);
    }
}
