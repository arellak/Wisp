use std::{collections::HashMap, future::Future, io, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{
        Notify, Semaphore,
        broadcast::{self, error::RecvError},
        mpsc, watch,
    },
    task::{AbortHandle, JoinSet},
    time::{sleep, timeout},
};
use tracing::{debug, error, info, warn};
use wisp_core::{ErrorCode, HasErrorCode};

use crate::{
    client::{Client, ClientError},
    codec::{self, CodecError, read_frame, write_message},
    endpoint::Endpoint,
    protocol::{
        ClientMessage, ErrorPayload, Event, Hello, HelloAck, Method, PROTOCOL_VERSION, PeerInfo,
        ProtocolVersion, Rejection, Reply, RequestId, Response, ServerMessage, Topic,
        decode_client_message, fast_task_version,
    },
    transport::{BindError, Listener},
};

pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
const OUTBOX_CAPACITY: usize = 256;
const EVENT_CAPACITY: usize = 256;
const ACQUIRE_ATTEMPTS: u32 = 5;
const ACQUIRE_BACKOFF: Duration = Duration::from_millis(50);
pub const MAX_IN_FLIGHT_REQUESTS: usize = 32;

pub trait Handler: Send + Sync + 'static {
    fn handle(&self, method: Method) -> impl Future<Output = Result<Reply, ErrorPayload>> + Send;
}

#[derive(Debug, Clone)]
pub struct EventBus {
    engine_state: broadcast::Sender<Event>,
    log: broadcast::Sender<Event>,
    oom: broadcast::Sender<Event>,
    show_gui: broadcast::Sender<Event>,
    metrics: broadcast::Sender<Event>,
    update: broadcast::Sender<Event>,
    quit: broadcast::Sender<Event>,
    subscribed: Arc<Notify>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            engine_state: broadcast::channel(EVENT_CAPACITY).0,
            log: broadcast::channel(EVENT_CAPACITY).0,
            oom: broadcast::channel(EVENT_CAPACITY).0,
            show_gui: broadcast::channel(EVENT_CAPACITY).0,
            metrics: broadcast::channel(EVENT_CAPACITY).0,
            update: broadcast::channel(EVENT_CAPACITY).0,
            quit: broadcast::channel(EVENT_CAPACITY).0,
            subscribed: Arc::new(Notify::new()),
        }
    }

    /// Returns how many subscribers the event reached.
    pub fn publish(&self, event: Event) -> usize {
        self.sender(event.topic()).send(event).unwrap_or(0)
    }

    pub fn subscribe(&self, topic: Topic) -> broadcast::Receiver<Event> {
        let receiver = self.sender(topic).subscribe();
        self.subscribed.notify_waiters();
        receiver
    }

    /// Connections and in-process receivers that currently follow `topic`.
    pub fn subscribers(&self, topic: Topic) -> usize {
        self.sender(topic).receiver_count()
    }

    /// Returns once `topic` has a subscriber, without polling.
    pub async fn wait_for_subscriber(&self, topic: Topic) {
        loop {
            let subscribed = self.subscribed.notified();
            if self.subscribers(topic) > 0 {
                return;
            }
            subscribed.await;
        }
    }

    fn sender(&self, topic: Topic) -> &broadcast::Sender<Event> {
        match topic {
            Topic::EngineState => &self.engine_state,
            Topic::Log => &self.log,
            Topic::Oom => &self.oom,
            Topic::ShowGui => &self.show_gui,
            Topic::Metrics => &self.metrics,
            Topic::Update => &self.update,
            Topic::Quit => &self.quit,
        }
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("cannot create the control endpoint {endpoint}: {source}")]
    Bind {
        endpoint: String,
        #[source]
        source: io::Error,
    },
    #[error("the control endpoint {endpoint} is in use, but does not answer as wispd: {source}")]
    Occupied {
        endpoint: String,
        #[source]
        source: Box<ClientError>,
    },
}

impl HasErrorCode for ServerError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Bind { .. } => ErrorCode::Io,
            Self::Occupied { .. } => ErrorCode::Conflict,
        }
    }
}

pub enum Instance {
    Primary(Listener),
    Secondary(Client),
}

pub async fn acquire(endpoint: &Endpoint, client: PeerInfo) -> Result<Instance, ServerError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match Listener::bind(endpoint) {
            Ok(listener) => return Ok(Instance::Primary(listener)),
            Err(BindError::Io(source)) => {
                return Err(ServerError::Bind {
                    endpoint: endpoint.to_string(),
                    source,
                });
            }
            Err(BindError::InUse) => {}
        }
        match Client::connect(endpoint, client.clone()).await {
            Ok(client) => return Ok(Instance::Secondary(client)),
            Err(e) if attempt < ACQUIRE_ATTEMPTS && owner_went_away(&e) => {
                debug!(error = %e, attempt, "the control endpoint is closing; trying again");
                sleep(ACQUIRE_BACKOFF * attempt).await;
            }
            Err(e) => {
                return Err(ServerError::Occupied {
                    endpoint: endpoint.to_string(),
                    source: Box::new(e),
                });
            }
        }
    }
}

/// The endpoint's owner closed its pipe while we connected. A dropped listener's last pipe
/// instance stays open until the runtime has processed its cancelled accept, so a client can
/// still open it and then fails with "the pipe is being closed" (GH-99).
fn owner_went_away(error: &ClientError) -> bool {
    match error {
        ClientError::Unavailable { .. }
        | ClientError::Disconnected
        | ClientError::Codec(CodecError::Truncated) => true,
        ClientError::Codec(CodecError::Io(e)) => matches!(
            e.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::NotConnected
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::UnexpectedEof,
        ),
        _ => false,
    }
}

pub struct Server<H> {
    listener: Listener,
    handler: Arc<H>,
    events: EventBus,
    info: PeerInfo,
    version: ProtocolVersion,
}

impl<H: Handler> Server<H> {
    pub fn new(listener: Listener, handler: H, events: EventBus) -> Self {
        Self {
            listener,
            handler: Arc::new(handler),
            events,
            info: PeerInfo::new("wispd"),
            version: PROTOCOL_VERSION,
        }
    }

    /// Answers like a wispd of an older minor `version`: the `hello_ack` reports it and topics
    /// added after it are rejected. For compatibility tests of clients.
    pub fn with_protocol_version(mut self, version: ProtocolVersion) -> Self {
        self.version = version;
        self
    }

    pub async fn run(self, shutdown: impl Future<Output = ()>) {
        let Self {
            mut listener,
            handler,
            events,
            info: server_info,
            version,
        } = self;
        let (stop, stopped) = watch::channel(false);
        let mut connections = JoinSet::new();
        tokio::pin!(shutdown);
        info!(endpoint = %listener.endpoint(), "control endpoint ready");
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                accepted = listener.accept() => match accepted {
                    Ok(stream) => {
                        connections.spawn(serve_connection(
                            stream,
                            handler.clone(),
                            events.clone(),
                            server_info.clone(),
                            version,
                            stopped.clone(),
                        ));
                    }
                    Err(e) => {
                        warn!(error = %e, "accepting a control connection failed");
                        sleep(ACCEPT_BACKOFF).await;
                    }
                },
                Some(joined) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(e) = joined && e.is_panic() {
                        error!("a control connection panicked");
                    }
                }
            }
        }
        drop(listener);
        let _ = stop.send(true);
        let drained = timeout(SHUTDOWN_GRACE, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            warn!("control connections did not close in time");
            connections.abort_all();
        }
        info!("control endpoint closed");
    }
}

pub(crate) async fn serve_connection<S, H>(
    stream: S,
    handler: Arc<H>,
    events: EventBus,
    server_info: PeerInfo,
    version: ProtocolVersion,
    stopped: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Send + 'static,
    H: Handler,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let hello = match handshake(&mut reader, &mut writer, server_info, version).await {
        Ok(hello) => hello,
        Err(error) => {
            debug!(%error, "control handshake failed");
            let _ = write_message(&mut writer, &ServerMessage::Error { error }).await;
            return;
        }
    };
    let client = hello.client;
    let task_version = version.min(hello.protocol_version);
    debug!(client = %client.name, version = %client.version, "control client connected");
    let (outbox, messages) = mpsc::channel(OUTBOX_CAPACITY);
    tokio::join!(
        read_loop(
            reader,
            outbox,
            handler,
            events,
            version,
            task_version,
            stopped,
        ),
        write_loop(writer, messages),
    );
    debug!(client = %client.name, "control client disconnected");
}

async fn handshake<R, W>(
    reader: &mut R,
    writer: &mut W,
    server_info: PeerInfo,
    version: ProtocolVersion,
) -> Result<Hello, ErrorPayload>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let frame = match timeout(HELLO_TIMEOUT, read_frame(reader)).await {
        Err(_) => {
            return Err(ErrorPayload::new(
                ErrorCode::IpcProtocol,
                "no hello received in time",
            ));
        }
        Ok(Err(e)) => return Err(ErrorPayload::from_error(&e)),
        Ok(Ok(None)) => {
            return Err(ErrorPayload::new(
                ErrorCode::IpcProtocol,
                "connection closed before hello",
            ));
        }
        Ok(Ok(Some(frame))) => frame,
    };
    let hello = match decode_client_message(&frame) {
        Ok(ClientMessage::Hello(hello)) => hello,
        Ok(_) => {
            return Err(ErrorPayload::new(
                ErrorCode::IpcProtocol,
                "the first message must be hello",
            ));
        }
        Err(rejection) => return Err(rejection.error),
    };
    if !PROTOCOL_VERSION.is_compatible_with(hello.protocol_version) {
        return Err(ErrorPayload::new(
            ErrorCode::IpcVersionMismatch,
            format!(
                "{} speaks protocol {}, wispd speaks {}",
                hello.client.name, hello.protocol_version, PROTOCOL_VERSION,
            ),
        ));
    }
    let ack = ServerMessage::HelloAck(HelloAck {
        protocol_version: version,
        server: server_info,
    });
    write_message(writer, &ack)
        .await
        .map_err(|e| ErrorPayload::from_error(&e))?;
    Ok(hello)
}

async fn read_loop<R, H>(
    mut reader: R,
    outbox: mpsc::Sender<ServerMessage>,
    handler: Arc<H>,
    events: EventBus,
    version: ProtocolVersion,
    task_version: ProtocolVersion,
    mut stopped: watch::Receiver<bool>,
) where
    R: AsyncRead + Unpin,
    H: Handler,
{
    let in_flight = Arc::new(Semaphore::new(MAX_IN_FLIGHT_REQUESTS));
    let mut requests = JoinSet::new();
    let mut forwarders = JoinSet::new();
    let mut subscriptions: HashMap<Topic, AbortHandle> = HashMap::new();
    loop {
        while requests.try_join_next().is_some() {}
        while forwarders.try_join_next().is_some() {}
        let frame = tokio::select! {
            _ = stopped.wait_for(|stopped| *stopped) => break,
            frame = read_frame(&mut reader) => frame,
        };
        let frame = match frame {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(e) => {
                debug!(error = %e, "reading from a control client failed");
                if !matches!(e, CodecError::Io(_)) {
                    let error = ErrorPayload::from_error(&e);
                    let _ = outbox.send(ServerMessage::Error { error }).await;
                }
                break;
            }
        };
        match decode_client_message(&frame) {
            Ok(ClientMessage::Request { id, method }) => {
                if let Method::FastTask(request) = &method
                    && task_version < fast_task_version(request)
                {
                    let error = ErrorPayload::new(
                        ErrorCode::IpcVersionMismatch,
                        format!(
                            "this task requires IPC {} or later",
                            fast_task_version(request),
                        ),
                    );
                    let _ = outbox.send(response(id, Err(error))).await;
                    continue;
                }
                let permit = tokio::select! {
                    _ = stopped.wait_for(|stopped| *stopped) => break,
                    permit = in_flight.clone().acquire_owned() => permit,
                };
                let Ok(permit) = permit else {
                    break;
                };
                let handler = handler.clone();
                let outbox = outbox.clone();
                requests.spawn(async move {
                    let outcome = handler.handle(method).await;
                    let _ = outbox.send(response(id, outcome)).await;
                    drop(permit);
                });
            }
            Ok(ClientMessage::Subscribe { id, topic }) if version < topic.since() => {
                let error = ErrorPayload::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid topic: protocol {version} has no {topic:?}"),
                );
                let _ = outbox.send(response(id, Err(error))).await;
            }
            Ok(ClientMessage::Subscribe { id, topic }) => {
                subscriptions.entry(topic).or_insert_with(|| {
                    forwarders.spawn(forward(events.subscribe(topic), outbox.clone()))
                });
                let _ = outbox.send(response(id, Ok(Reply::Ok))).await;
            }
            Ok(ClientMessage::Unsubscribe { id, topic }) => {
                if let Some(forwarder) = subscriptions.remove(&topic) {
                    forwarder.abort();
                }
                let _ = outbox.send(response(id, Ok(Reply::Ok))).await;
            }
            Ok(ClientMessage::Hello(_)) => {
                let error = ErrorPayload::new(ErrorCode::IpcProtocol, "hello was already received");
                let _ = outbox.send(ServerMessage::Error { error }).await;
            }
            Err(Rejection {
                id: Some(id),
                error,
            }) => {
                let _ = outbox.send(response(id, Err(error))).await;
            }
            Err(Rejection { id: None, error }) => {
                let _ = outbox.send(ServerMessage::Error { error }).await;
            }
        }
    }
    forwarders.abort_all();
    while requests.join_next().await.is_some() {}
}

fn response(id: RequestId, outcome: Result<Reply, ErrorPayload>) -> ServerMessage {
    ServerMessage::Response(Response {
        id,
        outcome: outcome.into(),
    })
}

async fn forward(mut events: broadcast::Receiver<Event>, outbox: mpsc::Sender<ServerMessage>) {
    loop {
        match events.recv().await {
            Ok(event) => {
                if outbox.send(ServerMessage::Event(event)).await.is_err() {
                    return;
                }
            }
            Err(RecvError::Lagged(skipped)) => {
                warn!(skipped, "a control client fell behind, events were dropped");
            }
            Err(RecvError::Closed) => return,
        }
    }
}

async fn write_loop<W>(mut writer: W, mut messages: mpsc::Receiver<ServerMessage>)
where
    W: AsyncWrite + Unpin,
{
    while let Some(message) = messages.recv().await {
        let Some(frame) = encode_or_replace(&message) else {
            continue;
        };
        let written = async {
            writer.write_all(&frame).await?;
            writer.flush().await
        };
        if let Err(e) = written.await {
            debug!(error = %e, "writing to a control client failed");
            break;
        }
    }
}

fn encode_or_replace(message: &ServerMessage) -> Option<Vec<u8>> {
    match codec::encode(message) {
        Ok(frame) => Some(frame),
        Err(e) => {
            warn!(error = %e, "cannot encode a control message");
            let ServerMessage::Response(Response { id, .. }) = message else {
                return None;
            };
            codec::encode(&response(*id, Err(ErrorPayload::from_error(&e)))).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::io::{DuplexStream, duplex};
    use wisp_agent_proto::task::TaskRequest;
    use wisp_core::EngineState;

    use super::*;
    use crate::{
        codec::read_message,
        protocol::{FAST_TASK_VERSION, Outcome, ProtocolVersion},
    };

    #[test]
    fn a_closing_pipe_counts_as_an_owner_that_went_away() {
        let io = |kind: io::ErrorKind| ClientError::Codec(CodecError::Io(io::Error::from(kind)));
        assert!(owner_went_away(&io(io::ErrorKind::BrokenPipe)));
        assert!(owner_went_away(&ClientError::Disconnected));
        assert!(owner_went_away(&ClientError::Codec(CodecError::Truncated)));
        #[cfg(windows)]
        assert!(owner_went_away(&ClientError::Codec(CodecError::Io(
            io::Error::from_raw_os_error(232),
        ))));
        assert!(!owner_went_away(&io(io::ErrorKind::PermissionDenied)));
        assert!(!owner_went_away(&ClientError::Handshake("no".to_owned())));
        assert!(!owner_went_away(&ClientError::Untrusted {
            endpoint: "x".to_owned(),
        }));
    }

    struct TestHandler {
        events: EventBus,
        state: Mutex<EngineState>,
    }

    impl Handler for TestHandler {
        async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
            match method {
                Method::GetState => Ok(Reply::State(self.state.lock().unwrap().clone())),
                Method::FastTask(_) => Ok(Reply::FastTask(Default::default())),
                Method::StartEngine => {
                    *self.state.lock().unwrap() = EngineState::Running;
                    self.events
                        .publish(Event::EngineState(EngineState::Running));
                    Ok(Reply::Ok)
                }
                other => Err(ErrorPayload::new(ErrorCode::NotImplemented, other.name())),
            }
        }
    }

    fn spawn_connection() -> (DuplexStream, watch::Sender<bool>) {
        spawn_connection_at(PROTOCOL_VERSION)
    }

    fn spawn_connection_at(version: ProtocolVersion) -> (DuplexStream, watch::Sender<bool>) {
        let (client, server) = duplex(64 * 1024);
        let events = EventBus::new();
        let handler = Arc::new(TestHandler {
            events: events.clone(),
            state: Mutex::new(EngineState::Stopped),
        });
        let (stop, stopped) = watch::channel(false);
        tokio::spawn(serve_connection(
            server,
            handler,
            events,
            PeerInfo::new("test-server"),
            version,
            stopped,
        ));
        (client, stop)
    }

    async fn send_hello(stream: &mut DuplexStream, version: ProtocolVersion) -> ServerMessage {
        let hello = ClientMessage::Hello(Hello {
            protocol_version: version,
            client: PeerInfo::new("raw"),
        });
        write_message(stream, &hello).await.unwrap();
        read_message(stream).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn incompatible_major_version_is_rejected() {
        let (mut stream, _stop) = spawn_connection();
        let answer = send_hello(
            &mut stream,
            ProtocolVersion {
                major: 99,
                minor: 0,
            },
        )
        .await;
        let ServerMessage::Error { error } = answer else {
            panic!("expected an error, got {answer:?}");
        };
        assert_eq!(error.code, ErrorCode::IpcVersionMismatch);
        assert!(
            read_message::<_, ServerMessage>(&mut stream)
                .await
                .unwrap()
                .is_none(),
        );
    }

    #[tokio::test]
    async fn newer_minor_version_is_accepted() {
        let (mut stream, _stop) = spawn_connection();
        let version = ProtocolVersion {
            major: PROTOCOL_VERSION.major,
            minor: PROTOCOL_VERSION.minor + 1,
        };
        let answer = send_hello(&mut stream, version).await;
        assert!(matches!(answer, ServerMessage::HelloAck(_)), "{answer:?}");
    }

    fn peer_task() -> Method {
        Method::FastTask(TaskRequest::RunPeer {
            image: format!("sha256:{}", "a".repeat(64)),
            argv: vec![String::from("id")],
            port: 8080,
            prepared: true,
            bridge: false,
            fresh: false,
        })
    }

    #[tokio::test]
    async fn client_checks_peer_support_before_submission_and_keeps_offline_tasks_available() {
        let (stream, _stop) = spawn_connection_at(FAST_TASK_VERSION);
        let client = Client::over(stream, PeerInfo::new("test")).await.unwrap();
        assert!(matches!(
            client.request(peer_task()).await,
            Err(ClientError::UnsupportedTask { .. }),
        ));
        let prune = Method::FastTask(TaskRequest::Prune {});
        assert!(matches!(
            client.request(prune).await,
            Ok(Reply::FastTask(_)),
        ));
        let (stream, _current) = spawn_connection();
        let client = Client::over(stream, PeerInfo::new("test")).await.unwrap();
        assert!(matches!(
            client.request(peer_task()).await,
            Ok(Reply::FastTask(_)),
        ));
    }

    #[tokio::test]
    async fn server_refuses_a_peer_action_under_an_older_client_hello() {
        let (mut stream, _stop) = spawn_connection();
        send_hello(&mut stream, FAST_TASK_VERSION).await;
        let request = ClientMessage::Request {
            id: 1,
            method: peer_task(),
        };
        write_message(&mut stream, &request).await.unwrap();
        let answer: ServerMessage = read_message(&mut stream).await.unwrap().unwrap();
        let ServerMessage::Response(Response {
            id: 1,
            outcome: Outcome::Error(error),
        }) = answer
        else {
            panic!("expected a version rejection, got {answer:?}");
        };
        assert_eq!(error.code, ErrorCode::IpcVersionMismatch);
        let request = ClientMessage::Request {
            id: 2,
            method: Method::FastTask(TaskRequest::Prune {}),
        };
        write_message(&mut stream, &request).await.unwrap();
        let answer: ServerMessage = read_message(&mut stream).await.unwrap().unwrap();
        assert_eq!(answer, response(2, Ok(Reply::FastTask(Default::default()))));
    }

    #[tokio::test]
    async fn first_message_must_be_hello() {
        let (mut stream, _stop) = spawn_connection();
        let request = ClientMessage::Request {
            id: 1,
            method: Method::GetState,
        };
        write_message(&mut stream, &request).await.unwrap();
        let answer: ServerMessage = read_message(&mut stream).await.unwrap().unwrap();
        let ServerMessage::Error { error } = answer else {
            panic!("expected an error, got {answer:?}");
        };
        assert_eq!(error.code, ErrorCode::IpcProtocol);
    }

    #[tokio::test]
    async fn unknown_method_gets_a_typed_error_and_the_connection_survives() {
        let (mut stream, _stop) = spawn_connection();
        assert!(matches!(
            send_hello(&mut stream, PROTOCOL_VERSION).await,
            ServerMessage::HelloAck(_),
        ));
        let raw = br#"{"type":"request","id":41,"method":{"name":"launch_rockets"}}"#;
        stream
            .write_all(&(raw.len() as u32).to_le_bytes())
            .await
            .unwrap();
        stream.write_all(raw).await.unwrap();
        let answer: ServerMessage = read_message(&mut stream).await.unwrap().unwrap();
        let ServerMessage::Response(Response {
            id: 41,
            outcome: Outcome::Error(error),
        }) = answer
        else {
            panic!("expected an error response, got {answer:?}");
        };
        assert_eq!(error.code, ErrorCode::UnknownMethod);

        let request = ClientMessage::Request {
            id: 42,
            method: Method::GetState,
        };
        write_message(&mut stream, &request).await.unwrap();
        let answer: ServerMessage = read_message(&mut stream).await.unwrap().unwrap();
        assert_eq!(answer, response(42, Ok(Reply::State(EngineState::Stopped))));
    }

    #[tokio::test]
    async fn oversized_frame_closes_the_connection() {
        let (mut stream, _stop) = spawn_connection();
        send_hello(&mut stream, PROTOCOL_VERSION).await;
        let len = u32::try_from(codec::MAX_FRAME_LEN + 1).unwrap();
        stream.write_all(&len.to_le_bytes()).await.unwrap();
        let answer: ServerMessage = read_message(&mut stream).await.unwrap().unwrap();
        let ServerMessage::Error { error } = answer else {
            panic!("expected an error, got {answer:?}");
        };
        assert_eq!(error.code, ErrorCode::IpcProtocol);
        assert!(
            read_message::<_, ServerMessage>(&mut stream)
                .await
                .unwrap()
                .is_none(),
        );
    }

    #[tokio::test]
    async fn client_receives_events_after_subscribing() {
        let (stream, _stop) = spawn_connection();
        let client = Client::over(stream, PeerInfo::new("test")).await.unwrap();
        assert_eq!(client.server().server.name, "test-server");
        let mut states = client.subscribe(Topic::EngineState).await.unwrap();
        client.start_engine().await.unwrap();
        assert_eq!(
            states.recv().await,
            Some(Event::EngineState(EngineState::Running)),
        );
        assert_eq!(client.get_state().await.unwrap(), EngineState::Running);
        let err = client.stop_engine().await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::NotImplemented);
    }

    #[tokio::test]
    async fn stop_signal_disconnects_clients() {
        let (stream, stop) = spawn_connection();
        let client = Client::over(stream, PeerInfo::new("test")).await.unwrap();
        let mut states = client.subscribe(Topic::EngineState).await.unwrap();
        stop.send(true).unwrap();
        assert_eq!(states.recv().await, None);
        assert!(matches!(
            client.get_state().await,
            Err(ClientError::Disconnected),
        ));
    }

    struct GatedHandler {
        running: AtomicUsize,
        peak: AtomicUsize,
        gate: Semaphore,
    }

    impl Handler for GatedHandler {
        async fn handle(&self, _method: Method) -> Result<Reply, ErrorPayload> {
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            drop(self.gate.acquire().await.unwrap());
            self.running.fetch_sub(1, Ordering::SeqCst);
            Ok(Reply::Ok)
        }
    }

    #[tokio::test]
    async fn excess_requests_wait_for_a_free_slot() {
        let (mut stream, server) = duplex(64 * 1024);
        let handler = Arc::new(GatedHandler {
            running: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            gate: Semaphore::new(0),
        });
        let (_stop, stopped) = watch::channel(false);
        tokio::spawn(serve_connection(
            server,
            handler.clone(),
            EventBus::new(),
            PeerInfo::new("test-server"),
            PROTOCOL_VERSION,
            stopped,
        ));
        send_hello(&mut stream, PROTOCOL_VERSION).await;
        let total = MAX_IN_FLIGHT_REQUESTS + 8;
        for id in 0..total {
            let request = ClientMessage::Request {
                id: id as RequestId,
                method: Method::GetState,
            };
            write_message(&mut stream, &request).await.unwrap();
        }
        timeout(Duration::from_secs(10), async {
            while handler.running.load(Ordering::SeqCst) < MAX_IN_FLIGHT_REQUESTS {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            handler.running.load(Ordering::SeqCst),
            MAX_IN_FLIGHT_REQUESTS,
        );

        handler.gate.add_permits(total);
        for _ in 0..total {
            let answer: ServerMessage = read_message(&mut stream).await.unwrap().unwrap();
            assert!(
                matches!(
                    answer,
                    ServerMessage::Response(Response {
                        outcome: Outcome::Result(Reply::Ok),
                        ..
                    }),
                ),
                "{answer:?}",
            );
        }
        assert_eq!(handler.peak.load(Ordering::SeqCst), MAX_IN_FLIGHT_REQUESTS);
    }

    #[tokio::test]
    async fn waiting_for_a_subscriber_wakes_on_subscribe() {
        let events = EventBus::new();
        assert_eq!(events.subscribers(Topic::Metrics), 0);
        let waiter = tokio::spawn({
            let events = events.clone();
            async move { events.wait_for_subscriber(Topic::Metrics).await }
        });
        tokio::task::yield_now().await;
        let _log = events.subscribe(Topic::Log);
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "another topic does not count");
        let metrics = events.subscribe(Topic::Metrics);
        timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(events.subscribers(Topic::Metrics), 1);
        drop(metrics);
        assert_eq!(events.subscribers(Topic::Metrics), 0);
    }
}
