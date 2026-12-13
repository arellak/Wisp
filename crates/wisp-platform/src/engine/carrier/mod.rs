//! The wispd side of the agent carrier (docs/agent-protocol.md): handshake, `config`,
//! readiness, events, `shutdown`, and the stdio mux for Docker connections.

mod mux;
mod wire;

use std::{collections::HashMap, fmt, net::IpAddr, sync::Arc, time::Duration};

use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};
use tracing::{debug, error, info, trace, warn};
use wisp_agent_proto::{
    AgentConfig, AgentHello, AgentMessage, EngineSettings, Event, Frame, FrameKind, Health,
    HostMessage, Limits, LogLevel, LogLine, PROBE_PROOF_VERSION, PROTOCOL_VERSION, ProtocolVersion,
    Ready, Reply, Request, RequestId, TOKEN_LEN, Token,
};
use wisp_core::{Config, config::EngineTransport, resources::ResourcesConfig};

use mux::Mux;
pub use mux::StdioMuxTransport;
use wire::{Inbox, Outbox};

use crate::wsl::network::{self, HostAddress, NetworkingMode};

use super::{
    AgentConnector, AgentControl, AgentError, AgentInfo, AgentIo, AgentLink, HostGateway,
    LinkTimings, RequestFuture, Transport, TransportError,
};

const VSOCK_PORT_BASE: u32 = 0x1000_0000;
const VSOCK_PORT_SPAN: u32 = 0x7000_0000;
/// The agent stops dockerd within the shutdown timeout minus this, then containerd.
const CONTAINERD_STOP_MARGIN: Duration = Duration::from_secs(10);
const WRITER_GRACE: Duration = Duration::from_secs(2);
const CALLS: usize = 8;

/// What wispd tells the agent at each start.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentSettings {
    pub transport: EngineTransport,
    pub engine: EngineSettings,
    /// When set, replaces `engine.limits` with the limits for the VM's size from the agent's
    /// `hello` (ADR-012).
    pub resources: Option<ResourcesConfig>,
    /// Sets `engine.host_gateway` to the Windows host's address, found from the guest's routes
    /// in the agent's `hello` (GH-28).
    pub host_gateway: bool,
}

impl AgentSettings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            transport: config.engine.transport,
            engine: EngineSettings {
                daemon: config.docker.daemon.clone(),
                limits: Limits::default(),
                host_gateway: None,
            },
            resources: Some(config.resources.clone()),
            host_gateway: true,
        }
    }

    fn engine_for(&self, hello: &AgentHello) -> Result<EngineSettings, AgentError> {
        let mut engine = self.engine.clone();
        if let Some(resources) = &self.resources {
            engine.limits = resources.limits(hello.mem_total)?;
        }
        if self.host_gateway && !engine.daemon.has_host_gateway() {
            engine.host_gateway = host_gateway(hello);
        }
        Ok(engine)
    }
}

fn host_gateway(hello: &AgentHello) -> Option<IpAddr> {
    let found = hello
        .network
        .as_ref()
        .and_then(|network| network::host_address(network, network::is_host_address));
    match found {
        Some(HostAddress { mode, address }) => {
            info!(?mode, %address, "host.docker.internal resolves to the Windows host");
            if mode == NetworkingMode::Mirrored && network::host_address_loopback() != Some(true) {
                warn!(
                    "WSL runs in mirrored mode without hostAddressLoopback = true in the \
                     [experimental] section of .wslconfig; containers cannot reach the Windows \
                     host through host.docker.internal",
                );
            }
            Some(IpAddr::V4(address))
        }
        None => {
            warn!("No Windows host address verified during engine startup.");
            None
        }
    }
}

type SettingsSource = Arc<dyn Fn() -> AgentSettings + Send + Sync>;

/// Speaks wisp-agent-proto over the anchor's stdio (ADR-011).
#[derive(Clone)]
pub struct CarrierConnector {
    settings: SettingsSource,
}

impl CarrierConnector {
    pub fn new(settings: AgentSettings) -> Self {
        Self::with_source(move || settings.clone())
    }

    /// Reads the settings again at every engine start, so a changed config applies on restart.
    pub fn with_source(source: impl Fn() -> AgentSettings + Send + Sync + 'static) -> Self {
        Self {
            settings: Arc::new(source),
        }
    }
}

impl fmt::Debug for CarrierConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CarrierConnector")
            .field("settings", &(self.settings)())
            .finish()
    }
}

impl AgentConnector for CarrierConnector {
    type Link = CarrierLink;

    fn connect(&self, io: AgentIo) -> CarrierLink {
        CarrierLink {
            settings: (self.settings)(),
            io: Some(io),
            started: None,
            running: None,
        }
    }
}

struct Started {
    outbox: Outbox,
    writer: JoinHandle<()>,
    inbox: Inbox,
    hello: AgentHello,
    token: Token,
    gateway: Option<GatewayUpdates>,
}

struct GatewayUpdates {
    initial: Option<std::net::Ipv4Addr>,
    latest: watch::Sender<HostGateway>,
}

impl GatewayUpdates {
    fn new(hello: &AgentHello, engine: &EngineSettings) -> Option<Self> {
        if !hello
            .protocol_version
            .supports(wisp_agent_proto::NETWORK_VERSION)
            || engine.daemon.has_host_gateway()
        {
            return None;
        }
        let (initial, state) = match engine.host_gateway {
            Some(IpAddr::V4(ip)) if hello.network.as_ref()?.addresses.contains(&ip) => {
                (Some(ip), HostGateway::Configured)
            }
            // A confirmed NAT gateway is stable for the lifetime of the WSL VM.
            Some(_) => return None,
            None => (None, HostGateway::Unavailable),
        };
        Some(Self {
            initial,
            latest: watch::Sender::new(state),
        })
    }

    fn update(
        &self,
        network: &wisp_agent_proto::GuestNetwork,
        binds: impl Fn(std::net::Ipv4Addr) -> bool,
    ) {
        let address = if self.initial.is_some() {
            network::shared_address(network, binds)
        } else {
            network::host_address(network, binds).map(|host| host.address)
        };
        let next = match address {
            Some(ip) if Some(ip) == self.initial => HostGateway::Configured,
            Some(ip) => HostGateway::Updated(ip),
            None => HostGateway::Unavailable,
        };
        if *self.latest.borrow() != next {
            info!(?next, "Windows host address changed");
            self.latest.send_replace(next);
        }
    }
}

struct Running {
    timings: LinkTimings,
    gateway: Option<watch::Receiver<HostGateway>>,
    vm_memory: Option<u64>,
    protocol_version: ProtocolVersion,
    outbox: Outbox,
    writer: JoinHandle<()>,
    calls: mpsc::Sender<Call>,
    exited: watch::Receiver<bool>,
    transport: Arc<dyn Transport>,
    _dispatcher: JoinHandle<()>,
}

struct Call {
    request: Request,
    reply: oneshot::Sender<Result<Reply, AgentError>>,
}

pub struct CarrierLink {
    settings: AgentSettings,
    io: Option<AgentIo>,
    started: Option<Started>,
    running: Option<Running>,
}

impl CarrierLink {
    fn out_of_order(phase: &str) -> AgentError {
        AgentError::Protocol(format!("{phase} called out of order"))
    }
}

async fn choose_transport(
    mode: EngineTransport,
    started: &Started,
    ready: &Ready,
    mux: Arc<Mux>,
    deadline: Instant,
) -> Result<Arc<dyn Transport>, AgentError> {
    let stdio = || Arc::new(StdioMuxTransport::new(mux.clone())) as Arc<dyn Transport>;
    if mode == EngineTransport::Stdio {
        return Ok(stdio());
    }
    let found = match ready.vsock_port {
        Some(_) if !started.hello.protocol_version.supports(PROBE_PROOF_VERSION) => {
            Err(TransportError::Discovery(format!(
                "wisp-agent {} speaks protocol {}, but discovery needs {PROBE_PROOF_VERSION}, \
                 where the agent proves the token before wispd sends it",
                started.hello.agent_version, started.hello.protocol_version,
            )))
        }
        Some(port) => {
            hv_socket(
                port,
                &started.token,
                started.hello.boot_id.clone(),
                deadline,
            )
            .await
        }
        None => Err(TransportError::Discovery(
            "the agent did not open its vsock listener".to_owned(),
        )),
    };
    match (found, mode) {
        (Ok(transport), _) => Ok(transport),
        (Err(e), EngineTransport::Auto) => {
            warn!(error = %e, "Hyper-V sockets are unavailable, using the stdio mux");
            Ok(stdio())
        }
        (Err(e), _) => Err(e.into()),
    }
}

#[cfg(windows)]
async fn hv_socket(
    port: u32,
    token: &Token,
    boot_id: Option<String>,
    deadline: Instant,
) -> Result<Arc<dyn Transport>, TransportError> {
    let transport =
        crate::hvsock::HvSocketTransport::discover(port, token.clone(), boot_id, deadline).await?;
    Ok(Arc::new(transport))
}

#[cfg(not(windows))]
async fn hv_socket(
    _port: u32,
    _token: &Token,
    _boot_id: Option<String>,
    _deadline: Instant,
) -> Result<Arc<dyn Transport>, TransportError> {
    Err(TransportError::Unsupported)
}

impl AgentLink for CarrierLink {
    async fn handshake(&mut self, _deadline: Instant) -> Result<AgentInfo, AgentError> {
        let AgentIo {
            to_agent,
            mut from_agent,
        } = self
            .io
            .take()
            .ok_or_else(|| Self::out_of_order("handshake"))?;
        wire::read_magic(&mut from_agent).await?;
        let (mut inbox, _reader) = wire::spawn_reader(from_agent);
        let (outbox, writer) = wire::spawn_writer(to_agent);
        let hello = match next_message(&mut inbox).await? {
            AgentMessage::Hello(hello) => hello,
            other => {
                return Err(AgentError::Protocol(format!(
                    "expected hello, got {}",
                    message_name(&other),
                )));
            }
        };
        if !hello.protocol_version.is_compatible_with(PROTOCOL_VERSION) {
            return Err(AgentError::Protocol(format!(
                "wisp-agent {} speaks protocol {}, wispd {PROTOCOL_VERSION}",
                hello.agent_version, hello.protocol_version,
            )));
        }
        let token = random_token()?;
        let vsock_port = match self.settings.transport {
            EngineTransport::Stdio => None,
            EngineTransport::Auto | EngineTransport::Hvsocket => Some(random_vsock_port()?),
        };
        let engine = self.settings.engine_for(&hello)?;
        info!(
            limits = ?engine.limits,
            vm_memory = hello.mem_total,
            "engine limits",
        );
        let gateway = self
            .settings
            .host_gateway
            .then(|| GatewayUpdates::new(&hello, &engine))
            .flatten();
        let config = HostMessage::Config(Box::new(AgentConfig {
            watch_network: gateway.is_some(),
            protocol_version: PROTOCOL_VERSION,
            token: token.clone(),
            vsock_port,
            engine,
        }));
        send_control(&outbox, &config).await?;
        let info = AgentInfo {
            version: hello.agent_version.clone(),
        };
        debug!(
            boot_id = hello.boot_id.as_deref(),
            vsock_port, "sent the agent config",
        );
        self.started = Some(Started {
            outbox,
            writer,
            inbox,
            hello,
            token,
            gateway,
        });
        Ok(info)
    }

    async fn wait_ready(&mut self, deadline: Instant) -> Result<(), AgentError> {
        let mut started = self
            .started
            .take()
            .ok_or_else(|| Self::out_of_order("wait_ready"))?;
        let ready = loop {
            match next_message(&mut started.inbox).await? {
                AgentMessage::Ready(ready) => break ready,
                AgentMessage::StartFailed { error } => return Err(AgentError::Agent(error)),
                AgentMessage::Exiting(exit) => {
                    return Err(AgentError::Failed(format!(
                        "wisp-agent exited during startup ({:?})",
                        exit.reason,
                    )));
                }
                AgentMessage::Event(event) => handle_event(&event, started.gateway.as_ref()),
                other => debug!(message = message_name(&other), "ignored during startup"),
            }
        };
        let timings = LinkTimings {
            ready_at: Instant::now(),
            agent: ready.timings,
        };
        info!(
            dockerd = ready.health.versions.dockerd.as_deref(),
            containerd = ready.health.versions.containerd.as_deref(),
            "the engine is ready",
        );
        let mux = Mux::new(started.outbox.clone());
        let transport = choose_transport(
            self.settings.transport,
            &started,
            &ready,
            mux.clone(),
            deadline,
        )
        .await?;
        info!(transport = %transport.kind(), "Docker API transport selected");
        let (calls, calls_rx) = mpsc::channel(CALLS);
        let (exited_tx, exited) = watch::channel(false);
        let gateway = started
            .gateway
            .as_ref()
            .map(|updates| updates.latest.subscribe());
        let dispatcher = tokio::spawn(dispatch(
            started.inbox,
            started.outbox.clone(),
            mux,
            calls_rx,
            exited_tx,
            started.gateway,
        ));
        self.running = Some(Running {
            timings,
            gateway,
            vm_memory: started.hello.mem_total,
            protocol_version: started.hello.protocol_version,
            outbox: started.outbox,
            writer: started.writer,
            calls,
            exited,
            transport,
            _dispatcher: dispatcher,
        });
        Ok(())
    }

    async fn shutdown(&mut self, timeout: Duration) -> Result<(), AgentError> {
        let Some(running) = self.running.take() else {
            if let Some(started) = self.started.take() {
                wire::close_writer(started.outbox, started.writer, WRITER_GRACE).await;
            }
            return Ok(());
        };
        let agent_timeout = timeout
            .saturating_sub(CONTAINERD_STOP_MARGIN)
            .max(Duration::from_secs(1));
        let (reply, answer) = oneshot::channel();
        let request = Call {
            request: Request::Shutdown {
                timeout: agent_timeout,
            },
            reply,
        };
        let result = match running.calls.send(request).await {
            Ok(()) => answer.await.unwrap_or(Err(AgentError::Closed)),
            Err(_) => Err(AgentError::Closed),
        };
        let mut exited = running.exited.clone();
        let outcome = match result {
            Ok(Reply::Ok) => {
                let _ = exited.wait_for(|done| *done).await;
                Ok(())
            }
            Ok(other) => Err(AgentError::Protocol(format!(
                "unexpected reply to shutdown: {other:?}",
            ))),
            Err(e) => Err(e),
        };
        wire::close_writer(running.outbox, running.writer, WRITER_GRACE).await;
        outcome
    }

    fn transport(&self) -> Option<Arc<dyn Transport>> {
        self.running.as_ref().map(|r| r.transport.clone())
    }

    fn control(&self) -> Option<Arc<dyn AgentControl>> {
        self.running.as_ref().map(|r| {
            Arc::new(CarrierControl {
                calls: r.calls.clone(),
                gateway: r.gateway.clone(),
                vm_memory: r.vm_memory,
                protocol_version: r.protocol_version,
            }) as Arc<dyn AgentControl>
        })
    }

    fn timings(&self) -> Option<LinkTimings> {
        self.running.as_ref().map(|r| r.timings)
    }
}

struct CarrierControl {
    gateway: Option<watch::Receiver<HostGateway>>,
    calls: mpsc::Sender<Call>,
    vm_memory: Option<u64>,
    protocol_version: ProtocolVersion,
}

impl AgentControl for CarrierControl {
    fn host_gateway(&self) -> HostGateway {
        self.gateway
            .as_ref()
            .map_or(HostGateway::Configured, |rx| *rx.borrow())
    }

    fn vm_memory(&self) -> Option<u64> {
        self.vm_memory
    }

    fn protocol_version(&self) -> Option<ProtocolVersion> {
        Some(self.protocol_version)
    }

    fn request(&self, request: Request) -> RequestFuture<'_> {
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            self.calls
                .send(Call { request, reply })
                .await
                .map_err(|_| AgentError::Closed)?;
            answer.await.unwrap_or(Err(AgentError::Closed))
        })
    }
}

async fn next_message(inbox: &mut Inbox) -> Result<AgentMessage, AgentError> {
    loop {
        let frame = inbox.recv().await.ok_or(AgentError::Closed)??;
        if frame.stream.is_control() && frame.kind == FrameKind::Data {
            return frame
                .decode_control()
                .map_err(|e| AgentError::Protocol(e.to_string()));
        }
        trace!(kind = ?frame.kind, stream = %frame.stream, "ignored a frame before the engine was ready");
    }
}

async fn send_control(outbox: &Outbox, message: &HostMessage) -> Result<(), AgentError> {
    let frame = Frame::control(message).map_err(|e| AgentError::Protocol(e.to_string()))?;
    outbox.send(frame).await.map_err(|_| AgentError::Closed)
}

async fn dispatch(
    mut inbox: Inbox,
    outbox: Outbox,
    mux: Arc<Mux>,
    mut calls: mpsc::Receiver<Call>,
    exited: watch::Sender<bool>,
    gateway: Option<GatewayUpdates>,
) {
    let mut pending: HashMap<RequestId, oneshot::Sender<Result<Reply, AgentError>>> =
        HashMap::new();
    let mut next_id: RequestId = 1;
    let mut calls_open = true;
    loop {
        tokio::select! {
            frame = inbox.recv() => match frame {
                None => break,
                Some(Err(e)) => {
                    warn!(error = %e, "the agent carrier failed");
                    break;
                }
                Some(Ok(frame)) if frame.stream.is_control() => {
                    on_control(frame, &outbox, &mut pending, &exited, gateway.as_ref());
                }
                Some(Ok(frame)) => {
                    if let Some(answer) = mux.deliver(frame) {
                        answer_soon(&outbox, answer);
                    }
                }
            },
            call = calls.recv(), if calls_open => match call {
                Some(Call { request, reply }) => {
                    let id = next_id;
                    next_id += 1;
                    match send_control(&outbox, &HostMessage::Request { id, request }).await {
                        Ok(()) => {
                            pending.insert(id, reply);
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                None => calls_open = false,
            },
        }
    }
    mux.close();
    for (_, reply) in pending.drain() {
        let _ = reply.send(Err(AgentError::Closed));
    }
    exited.send_replace(true);
    debug!("the agent carrier closed");
}

fn on_control(
    frame: Frame,
    outbox: &Outbox,
    pending: &mut HashMap<RequestId, oneshot::Sender<Result<Reply, AgentError>>>,
    exited: &watch::Sender<bool>,
    gateway: Option<&GatewayUpdates>,
) {
    match frame.kind {
        FrameKind::Data => {}
        FrameKind::Ping => {
            if let Ok(nonce) = frame.nonce() {
                answer_soon(outbox, Frame::pong(nonce));
            }
            return;
        }
        _ => return,
    }
    let message = match frame.decode_control::<AgentMessage>() {
        Ok(message) => message,
        Err(e) => {
            warn!(error = %e, "ignored a control message from the agent");
            return;
        }
    };
    match message {
        AgentMessage::Response { id, outcome } => {
            if let Some(reply) = pending.remove(&id) {
                let result = match outcome {
                    wisp_agent_proto::Outcome::Result(reply) => Ok(reply),
                    wisp_agent_proto::Outcome::Error(e) => Err(AgentError::Agent(e)),
                };
                let _ = reply.send(result);
            }
        }
        AgentMessage::Event(event) => handle_event(&event, gateway),
        AgentMessage::Exiting(exit) => {
            info!(reason = ?exit.reason, error = exit.error.as_ref().map(ToString::to_string), "wisp-agent is exiting");
            exited.send_replace(true);
        }
        AgentMessage::StartFailed { error } => {
            error!(error = %error, "the engine failed after it was ready");
        }
        AgentMessage::Hello(_) | AgentMessage::Ready(_) => {
            debug!("ignored a repeated startup message");
        }
    }
}

/// Small answers must not block the dispatcher, or a full carrier in both directions deadlocks.
fn answer_soon(outbox: &Outbox, frame: Frame) {
    if outbox.try_send(frame).is_err() {
        debug!("dropped an answer frame: the carrier is busy");
    }
}

fn handle_event(event: &Event, gateway: Option<&GatewayUpdates>) {
    match event {
        Event::Network(snapshot) => {
            if let Some(updates) = gateway {
                updates.update(snapshot, network::is_host_address);
            }
        }
        Event::Log(line) => log_line(line),
        Event::Health(health) => log_health(health),
    }
}

fn log_health(health: &Health) {
    info!(
        containerd = ?health.containerd.state,
        dockerd = ?health.dockerd.state,
        dockerd_restarts = health.dockerd.restarts,
        "engine health",
    );
}

// BuildKit's gRPC session monitor can close a single build session while dockerd
// keeps serving (GH-32). Only emit fixed descriptions, never raw build fields.
// dockerd logs these after every build whose client closed its session, with or without
// the relay (GH-290), so they are logged at debug level.
fn log_level(line: &LogLine) -> LogLevel {
    if log_message(line).starts_with("BuildKit session healthcheck") {
        LogLevel::Debug
    } else {
        line.level
    }
}

fn log_message(line: &LogLine) -> &str {
    if line.source != wisp_agent_proto::LogSource::Dockerd {
        return &line.message;
    }
    let Some(error) = line.fields.get("error") else {
        return &line.message;
    };
    let redial = error.contains("Error while dialing: only one connection allowed");
    match line.message.as_str() {
        "healthcheck failed fatally"
            if error.starts_with("session healthcheck failed fatally:") =>
        {
            if redial {
                "BuildKit session healthcheck failed fatally (single-use connection cannot be reopened)"
            } else {
                "BuildKit session healthcheck failed fatally"
            }
        }
        "healthcheck failed" if redial => {
            "BuildKit session healthcheck failed (single-use connection cannot be reopened)"
        }
        _ => &line.message,
    }
}

fn log_line(line: &LogLine) {
    let source = line.source.as_str();
    let message = log_message(line);
    match log_level(line) {
        LogLevel::Error => error!(target: "wisp_agent", source, "{message}"),
        LogLevel::Warn => warn!(target: "wisp_agent", source, "{message}"),
        LogLevel::Info => info!(target: "wisp_agent", source, "{message}"),
        LogLevel::Debug => debug!(target: "wisp_agent", source, "{message}"),
        LogLevel::Trace => trace!(target: "wisp_agent", source, "{message}"),
    }
}

fn message_name(message: &AgentMessage) -> &'static str {
    match message {
        AgentMessage::Hello(_) => "hello",
        AgentMessage::Ready(_) => "ready",
        AgentMessage::StartFailed { .. } => "start_failed",
        AgentMessage::Response { .. } => "response",
        AgentMessage::Event(_) => "event",
        AgentMessage::Exiting(_) => "exiting",
    }
}

fn random_token() -> Result<Token, AgentError> {
    let mut bytes = [0; TOKEN_LEN];
    getrandom::fill(&mut bytes)
        .map_err(|e| AgentError::Io(std::io::Error::other(e.to_string())))?;
    Ok(Token::from_bytes(bytes))
}

fn random_vsock_port() -> Result<u32, AgentError> {
    let random =
        getrandom::u32().map_err(|e| AgentError::Io(std::io::Error::other(e.to_string())))?;
    Ok(VSOCK_PORT_BASE + random % VSOCK_PORT_SPAN)
}

#[cfg(test)]
mod tests;
