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
use wisp_core::{Config, EngineState, ErrorCode, HasErrorCode};

use crate::{
    codec::{self, CodecError, read_message, write_message},
    endpoint::Endpoint,
    protocol::{
        ClientMessage, ErrorPayload, Event, Hello, HelloAck, Method, Outcome, PROTOCOL_VERSION,
        PeerInfo, ProtocolVersion, Reply, RequestId, Response, ServerMessage, Topic, VersionInfo,
    },
    transport::{self, ConnectError},
};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const OUTBOX_CAPACITY: usize = 64;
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
}

impl HasErrorCode for ClientError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Unavailable { .. } | Self::Connect { .. } | Self::Disconnected => {
                ErrorCode::IpcUnavailable
            }
            Self::Untrusted { .. } => ErrorCode::PermissionDenied,
            Self::VersionMismatch { .. } => ErrorCode::IpcVersionMismatch,
            Self::Handshake(_) | Self::UnexpectedReply { .. } => ErrorCode::IpcProtocol,
            Self::Codec(e) => e.code(),
            Self::Remote(e) => e.code,
        }
    }
}

#[derive(Default)]
struct State {
    closed: bool,
    pending: HashMap<RequestId, oneshot::Sender<Outcome>>,
    subscribers: HashMap<Topic, Vec<mpsc::Sender<Event>>>,
}

type Shared = Arc<Mutex<State>>;

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn close(state: &Mutex<State>) {
    let mut state = lock(state);
    state.closed = true;
    state.pending.clear();
    state.subscribers.clear();
}

pub struct Client {
    outbox: mpsc::Sender<Vec<u8>>,
    state: Shared,
    next_id: AtomicU64,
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
        let state = Shared::default();
        let (outbox, frames) = mpsc::channel(OUTBOX_CAPACITY);
        Ok(Self {
            outbox,
            reader: tokio::spawn(read_loop(reader, state.clone())),
            writer: tokio::spawn(write_loop(writer, frames, state.clone())),
            state,
            next_id: AtomicU64::new(1),
            server,
        })
    }

    pub fn server(&self) -> &HelloAck {
        &self.server
    }

    pub async fn request(&self, method: Method) -> Result<Reply, ClientError> {
        let id = self.next_id();
        self.call(id, &ClientMessage::Request { id, method }).await
    }

    pub async fn subscribe(&self, topic: Topic) -> Result<Subscription, ClientError> {
        let (sender, events) = mpsc::channel(EVENT_BUFFER);
        {
            let mut state = lock(&self.state);
            if state.closed {
                return Err(ClientError::Disconnected);
            }
            state.subscribers.entry(topic).or_default().push(sender);
        }
        let id = self.next_id();
        self.call(id, &ClientMessage::Subscribe { id, topic })
            .await?;
        Ok(Subscription { topic, events })
    }

    pub async fn unsubscribe(&self, topic: Topic) -> Result<(), ClientError> {
        lock(&self.state).subscribers.remove(&topic);
        let id = self.next_id();
        self.call(id, &ClientMessage::Unsubscribe { id, topic })
            .await
            .map(drop)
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

    pub async fn set_config(&self, config: Config) -> Result<(), ClientError> {
        self.expect_ok(Method::SetConfig(Box::new(config))).await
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

    pub async fn shutdown(&self) -> Result<(), ClientError> {
        self.expect_ok(Method::Shutdown).await
    }

    pub async fn show_gui(&self) -> Result<(), ClientError> {
        self.expect_ok(Method::ShowGui).await
    }

    async fn expect_ok(&self, method: Method) -> Result<(), ClientError> {
        let name = method.name();
        match self.request(method).await? {
            Reply::Ok => Ok(()),
            _ => Err(ClientError::UnexpectedReply { method: name }),
        }
    }

    fn next_id(&self) -> RequestId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn call(&self, id: RequestId, message: &ClientMessage) -> Result<Reply, ClientError> {
        let frame = codec::encode(message)?;
        let answer = {
            let mut state = lock(&self.state);
            if state.closed {
                return Err(ClientError::Disconnected);
            }
            let (sender, answer) = oneshot::channel();
            state.pending.insert(id, sender);
            answer
        };
        if self.outbox.send(frame).await.is_err() {
            lock(&self.state).pending.remove(&id);
            return Err(ClientError::Disconnected);
        }
        match answer.await {
            Ok(Outcome::Result(reply)) => Ok(reply),
            Ok(Outcome::Error(error)) => Err(ClientError::Remote(error)),
            Err(_) => Err(ClientError::Disconnected),
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

pub struct Subscription {
    topic: Topic,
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

async fn read_loop<R>(mut reader: R, state: Shared)
where
    R: AsyncRead + Unpin,
{
    loop {
        match read_message::<_, ServerMessage>(&mut reader).await {
            Ok(Some(message)) => dispatch(&state, message),
            Ok(None) => break,
            Err(CodecError::Decode(e)) => {
                warn!(error = %e, "ignoring a control message this client does not understand");
            }
            Err(e) => {
                debug!(error = %e, "control connection failed");
                break;
            }
        }
    }
    close(&state);
}

fn dispatch(state: &Mutex<State>, message: ServerMessage) {
    match message {
        ServerMessage::Response(Response { id, outcome }) => {
            if let Some(answer) = lock(state).pending.remove(&id) {
                let _ = answer.send(outcome);
            }
        }
        ServerMessage::Event(event) => {
            let topic = event.topic();
            if let Some(subscribers) = lock(state).subscribers.get_mut(&topic) {
                subscribers.retain(|subscriber| match subscriber.try_send(event.clone()) {
                    Ok(()) => true,
                    Err(TrySendError::Full(_)) => {
                        warn!(?topic, "a subscriber is not keeping up, dropping an event");
                        true
                    }
                    Err(TrySendError::Closed(_)) => false,
                });
            }
        }
        ServerMessage::Error { error } => warn!(%error, "wispd reported a protocol error"),
        ServerMessage::HelloAck(_) => warn!("ignoring a repeated hello_ack"),
    }
}

async fn write_loop<W>(mut writer: W, mut frames: mpsc::Receiver<Vec<u8>>, state: Shared)
where
    W: AsyncWrite + Unpin,
{
    while let Some(frame) = frames.recv().await {
        let written = async {
            writer.write_all(&frame).await?;
            writer.flush().await
        };
        if let Err(e) = written.await {
            debug!(error = %e, "writing to the control connection failed");
            close(&state);
            break;
        }
    }
}
