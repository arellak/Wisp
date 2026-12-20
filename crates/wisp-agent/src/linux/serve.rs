//! `wisp-agent serve`: the control loop that ties the carrier, the supervisor, the cgroups
//! and the data listeners together.

use std::{
    fs, io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UnixStream,
    signal::unix::{SignalKind, signal},
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};
use wisp_agent_proto::{
    AgentConfig, AgentError, AgentErrorCode, AgentHello, AgentMessage, ComponentState,
    DaemonSettings, DiskStats, Event, Exit, ExitReason, Frame, FrameKind, Health, HostMessage,
    PROTOCOL_VERSION, Ready, ReclaimMode, Reply, Request, RequestId, StartTimings, Stats, Target,
    Token, Versions,
    daemon::{DATA_ROOT, DOCKER_SOCKET, FirewallBackend},
};

use super::{
    disk, egress, env,
    launcher::{DockerdValidator, EngineLauncher},
    mounts::DriveFs,
    oom::{self, OomTarget},
    prefetch, sys, vsock,
};
use crate::{
    ControlChannel, DEFAULT_SHUTDOWN_TIMEOUT, VERSION,
    carrier::{self, CarrierError, Outbox},
    cgroup::{CgroupError, Cgroups, own_cgroup},
    control_auth::{SecretError, SecretSource},
    daemon_apply::{DaemonApplier, Reloader},
    daemon_file::{DaemonFile, Installed},
    data_preamble::ProbeIdentity,
    log::Logger,
    meminfo,
    metrics::MetricsReader,
    mounts::worker::MountWorker,
    netinfo,
    streams::{Connector, Streams},
    supervisor::{Command, Gate, ReadyTimes, RestartPolicy, Supervisor, SupervisorEvent},
};

const AGENT_OOM_SCORE_ADJ: i32 = -999;
const SUPERVISOR_EXTRA_GRACE: Duration = Duration::from_secs(15);
const FLUSH_GRACE: Duration = Duration::from_secs(5);
/// The distro's root filesystem is its ext4.vhdx; the engine data lives on it.
const ROOT_FS: &str = "/";

#[derive(Debug)]
pub struct ServeOptions {
    pub control: ControlChannel,
    pub control_secret: Option<SecretSource>,
    pub cgroup_root: PathBuf,
    /// Only set after the fast profile's namespace checks have succeeded.
    pub fast_profile: bool,
    /// Opened before unsharing when the dedicated profile explicitly opted into egress.
    pub original_net: Option<fs::File>,
}

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("cannot open the control channel: {0}")]
    Control(#[source] io::Error),
    #[error("--control {0} needs --control-secret")]
    MissingControlSecret(ControlChannel),
    #[error(transparent)]
    ControlSecret(#[from] SecretError),
    #[error("cannot install signal handlers: {0}")]
    Signals(#[source] io::Error),
    #[error(transparent)]
    Carrier(#[from] CarrierError),
}

#[derive(Clone)]
struct DockerSocket;

impl Connector for DockerSocket {
    type Stream = UnixStream;

    async fn connect(&self, _: Target) -> io::Result<UnixStream> {
        UnixStream::connect(DOCKER_SOCKET).await
    }
}

type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

pub async fn run(options: ServeOptions) -> Result<ExitReason, ServeError> {
    let (mut logger, mut logs) = Logger::new(true);
    let shared_vm = options.control == ControlChannel::Stdio;
    let control = match (options.control, &options.control_secret) {
        (ControlChannel::Stdio, secret) => {
            if let Some(source) = secret {
                logger.warn(format!(
                    "ignored --control-secret {source}: the stdio channel needs none",
                ));
            }
            Control::Stdio
        }
        (ControlChannel::Vsock(port), Some(source)) => Control::Vsock(port, source.load()?),
        (channel @ ControlChannel::Vsock(_), None) => {
            return Err(ServeError::MissingControlSecret(channel));
        }
    };
    if let Err(e) = oom::set_score_adj(OomTarget::Current, AGENT_OOM_SCORE_ADJ) {
        logger.warn(format!("cannot set the agent's oom_score_adj: {e}"));
    }
    if std::process::id() == 1 {
        logger.warn(
            "running as PID 1 without reaping orphans; start it as `tini -- wisp-agent serve`",
        );
    }
    let (reader, writer) = open_control(control, &logger)
        .await
        .map_err(ServeError::Control)?;
    let (outbox, writer_task) = carrier::spawn_writer(writer);
    let mut inbox = carrier::spawn_reader(reader);
    let mut sigterm = signal(SignalKind::terminate()).map_err(ServeError::Signals)?;
    let mut sigint = signal(SignalKind::interrupt()).map_err(ServeError::Signals)?;
    logger.control_ready();

    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned());
    let mem_total = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| meminfo::mem_total(&text));
    let network = match read_network() {
        Ok(network) => Some(network),
        Err(e) => {
            logger.warn(format!("cannot read the guest's routes: {e}"));
            None
        }
    };
    let mut agent = Agent::new(
        logger.clone(),
        outbox.clone(),
        options.cgroup_root,
        boot_id,
        shared_vm,
        options.fast_profile,
        options.original_net,
    );
    agent
        .send(&AgentMessage::Hello(AgentHello {
            protocol_version: PROTOCOL_VERSION,
            agent_version: VERSION.to_owned(),
            boot_id: agent.boot_id.clone(),
            mem_total,
            network,
        }))
        .await;
    logger.info(format!(
        "wisp-agent {VERSION} serving on {}",
        options.control,
    ));

    let mut refresh = tokio::time::interval(Duration::from_secs(15));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (reason, timeout) = loop {
        tokio::select! {
            frame = inbox.recv() => match frame {
                None => break (ExitReason::HostClosed, DEFAULT_SHUTDOWN_TIMEOUT),
                Some(Err(e)) => {
                    eprintln!("wisp-agent: error: control channel failed: {e}");
                    break (ExitReason::Fatal, DEFAULT_SHUTDOWN_TIMEOUT);
                }
                Some(Ok(frame)) => {
                    if let Some(timeout) = agent.on_frame(frame).await {
                        break (ExitReason::Shutdown, timeout);
                    }
                }
            },
            _ = refresh.tick(), if agent.engine.as_ref().is_some_and(|e| e.watch_network) => {
                // An unreadable snapshot must not keep a stale address in new requests.
                let network = read_network().unwrap_or_default();
                agent.send(&AgentMessage::Event(Event::Network(network))).await;
            },
            Some(line) = logs.recv() => agent.send(&AgentMessage::Event(Event::Log(line))).await,
            event = recv_event(&mut agent.events) => agent.on_supervisor_event(event).await,
            status = egress::exited(&mut agent.egress) => {
                logger.error(format!("fast egress helper exited unexpectedly: {status:?}"));
                break (ExitReason::Fatal, DEFAULT_SHUTDOWN_TIMEOUT);
            },
            () = health_changed(&mut agent.health) => agent.send_health().await,
            id = agent.streams.next_finished() => agent.streams.remove(id),
            _ = sigterm.recv() => break (ExitReason::Signal, DEFAULT_SHUTDOWN_TIMEOUT),
            _ = sigint.recv() => break (ExitReason::Signal, DEFAULT_SHUTDOWN_TIMEOUT),
        }
    };

    logger.info(format!(
        "shutting down ({reason:?}, dockerd timeout {timeout:?})",
    ));
    agent.shutdown(timeout).await;
    carrier::close_after(outbox, writer_task, FLUSH_GRACE, async move {
        if let Some(frame) = agent.deferred_ack.take() {
            let _ = agent.outbox.send(frame).await;
        }
        agent.send_health().await;
        while let Ok(line) = logs.try_recv() {
            agent.send(&AgentMessage::Event(Event::Log(line))).await;
        }
        let dropped = logger.take_dropped();
        if dropped > 0 {
            eprintln!("wisp-agent: warn: dropped {dropped} log lines");
        }
        agent
            .send(&AgentMessage::Exiting(Exit {
                reason,
                error: None,
            }))
            .await;
    })
    .await?;
    Ok(reason)
}

fn read_network() -> io::Result<wisp_agent_proto::GuestNetwork> {
    Ok(netinfo::guest_network(
        &fs::read_to_string("/proc/net/route")?,
        &fs::read_to_string("/proc/net/fib_trie")?,
    ))
}

enum Control {
    Stdio,
    Vsock(u32, Token),
}

async fn open_control(control: Control, logger: &Logger) -> io::Result<(BoxRead, BoxWrite)> {
    match control {
        Control::Stdio => Ok((Box::new(tokio::io::stdin()), Box::new(tokio::io::stdout()))),
        Control::Vsock(port, secret) => {
            let stream = vsock::accept_control(port, secret, logger).await?;
            let (read, write) = tokio::io::split(stream);
            Ok((Box::new(read), Box::new(write)))
        }
    }
}

async fn recv_event(
    events: &mut Option<mpsc::Receiver<SupervisorEvent>>,
) -> Option<SupervisorEvent> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

async fn health_changed(health: &mut Option<watch::Receiver<Health>>) {
    if let Some(health) = health
        && health.changed().await.is_ok()
    {
        return;
    }
    std::future::pending().await
}

#[derive(Default)]
struct Engine {
    tasks: super::fast::Tasks,
    cgroups: Option<Cgroups>,
    metrics: Option<MetricsReader>,
    vsock: Option<JoinHandle<()>>,
    vsock_port: Option<u32>,
    supervisor: Option<(mpsc::Sender<Command>, JoinHandle<()>)>,
    daemon: Option<DaemonApplier<DockerdValidator, DockerdReloader>>,
    host_gateway: Option<IpAddr>,
    watch_network: bool,
}

struct DockerdReloader(watch::Receiver<Health>);

impl Reloader for DockerdReloader {
    fn reload(&self) -> Result<(), AgentError> {
        let (state, pid) = {
            let health = self.0.borrow();
            (health.dockerd.state, health.dockerd.pid)
        };
        if state == ComponentState::Running
            && let Some(pid) = pid
        {
            sys::kill(pid, libc::SIGHUP).map_err(|e| {
                AgentError::new(AgentErrorCode::Io, format!("cannot signal dockerd: {e}"))
            })?;
        }
        Ok(())
    }
}

struct Agent {
    logger: Logger,
    outbox: Outbox,
    cgroup_root: PathBuf,
    boot_id: Option<String>,
    /// WSL's utility VM runs the user's other distros too, so nothing VM-wide is touched.
    shared_vm: bool,
    fast_profile: bool,
    original_net: Option<fs::File>,
    egress: Option<egress::Egress>,
    daemon_file: Arc<DaemonFile<DockerdValidator>>,
    streams: Streams<DockerSocket>,
    engine: Option<Engine>,
    health: Option<watch::Receiver<Health>>,
    events: Option<mpsc::Receiver<SupervisorEvent>>,
    send_failed: bool,
    deferred_ack: Option<Frame>,
    configured_at: Option<Instant>,
    prepared_at: Option<Instant>,
    mounts: Option<MountWorker>,
}

impl Agent {
    fn new(
        logger: Logger,
        outbox: Outbox,
        cgroup_root: PathBuf,
        boot_id: Option<String>,
        shared_vm: bool,
        fast_profile: bool,
        original_net: Option<fs::File>,
    ) -> Self {
        Self {
            streams: Streams::new(DockerSocket, outbox.clone()),
            logger,
            outbox,
            cgroup_root,
            boot_id,
            shared_vm,
            fast_profile,
            original_net,
            egress: None,
            daemon_file: Arc::new(DaemonFile::new(env::DOCKER_CONFIG_DIR, DockerdValidator)),
            engine: None,
            health: None,
            events: None,
            send_failed: false,
            deferred_ack: None,
            configured_at: None,
            prepared_at: None,
            mounts: None,
        }
    }

    async fn send(&mut self, message: &AgentMessage) {
        if let Err(e) = self.outbox.control(message).await
            && !self.send_failed
        {
            self.send_failed = true;
            eprintln!("wisp-agent: error: cannot write to the control channel: {e}");
        }
    }

    /// Returns the dockerd timeout when the host asked to shut down.
    async fn on_frame(&mut self, frame: Frame) -> Option<Duration> {
        if !frame.stream.is_control() {
            self.streams.handle(frame).await;
            return None;
        }
        match frame.kind {
            FrameKind::Data => match frame.decode_control::<HostMessage>() {
                Ok(message) => self.on_message(message).await,
                Err(e) => {
                    self.logger.warn(format!("ignored a control message: {e}"));
                    None
                }
            },
            FrameKind::Ping => {
                if let Ok(nonce) = frame.nonce() {
                    let _ = self.outbox.send(Frame::pong(nonce)).await;
                }
                None
            }
            _ => None,
        }
    }

    async fn on_message(&mut self, message: HostMessage) -> Option<Duration> {
        match message {
            HostMessage::Config(config) => {
                self.configure(*config).await;
                None
            }
            HostMessage::Request {
                id,
                request: Request::Shutdown { timeout },
            } => {
                let ack = AgentMessage::Response {
                    id,
                    outcome: wisp_agent_proto::Outcome::Result(Reply::Ok),
                };
                match self.outbox.try_control(&ack) {
                    Ok(frame) => self.deferred_ack = frame,
                    Err(e) => self
                        .logger
                        .warn(format!("cannot acknowledge shutdown: {e}")),
                }
                Some(timeout)
            }
            HostMessage::Request {
                id,
                request: Request::FastTask(request),
            } => {
                let ready = self.current_health().dockerd.state == ComponentState::Running;
                let result = match self.engine.as_mut() {
                    Some(engine) if ready => {
                        engine
                            .tasks
                            .submit(id, request, self.outbox.clone(), self.logger.clone())
                    }
                    _ => Err(AgentError::new(
                        AgentErrorCode::NotReady,
                        "engine not ready",
                    )),
                };
                if let Err(e) = result {
                    self.respond(id, Err(e)).await;
                }
                None
            }
            HostMessage::Request {
                id,
                request: Request::Trim,
            } => {
                self.spawn_trim(id);
                None
            }
            HostMessage::Request {
                id,
                request: Request::ApplyDaemon(settings),
            } => {
                self.spawn_apply_daemon(id, *settings).await;
                None
            }
            HostMessage::Request {
                id,
                request: request @ (Request::WatchMounts(_) | Request::FileEvents(_)),
            } => {
                self.spawn_mounts(id, request).await;
                None
            }
            HostMessage::Request { id, request } => {
                let result = self.handle(request).await;
                self.respond(id, result).await;
                None
            }
        }
    }

    /// A trim of a large, fresh filesystem takes seconds; the control loop must not wait for it.
    fn spawn_trim(&self, id: RequestId) {
        let outbox = self.outbox.clone();
        let logger = self.logger.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(|| disk::trim(Path::new(ROOT_FS)))
                .await
                .map_err(|e| AgentError::new(AgentErrorCode::Internal, e.to_string()))
                .and_then(|trimmed| {
                    trimmed.map_err(|e| {
                        AgentError::new(AgentErrorCode::Io, format!("FITRIM {ROOT_FS}: {e}"))
                    })
                });
            match &result {
                Ok(report) => logger.info(format!(
                    "trimmed {ROOT_FS}: {} bytes discarded in {:?}",
                    report.trimmed_bytes, report.elapsed,
                )),
                Err(e) => logger.warn(format!("trim failed: {e}")),
            }
            let message = AgentMessage::Response {
                id,
                outcome: result.map(Reply::Trim).into(),
            };
            if let Err(e) = outbox.control(&message).await {
                logger.warn(format!("cannot answer the trim request: {e}"));
            }
        });
    }

    /// Submit in carrier order before spawning the lightweight reply task.
    async fn spawn_mounts(&mut self, id: RequestId, request: Request) {
        let sources = match &request {
            Request::WatchMounts(m) => m.sources.len(),
            _ => 0,
        };
        let worker = self
            .mounts
            .get_or_insert_with(|| MountWorker::start(DriveFs::new()));
        let done = match worker.submit(request) {
            Ok(done) => done,
            Err(e) => {
                self.respond(id, Err(e)).await;
                return;
            }
        };
        let outbox = self.outbox.clone();
        let logger = self.logger.clone();
        tokio::spawn(async move {
            let outcome = done.await.unwrap_or_else(|_| {
                Err(AgentError::new(AgentErrorCode::Internal, "file event worker exited"))
            }).map(|(reply, reached_limit)| {
                if let Reply::Mounts(report) = &reply {
                    logger.info(format!(
                        "file events: {sources} bind sources, {} directories pinned{}",
                        report.pinned,
                        if report.truncated { " (limit reached)" } else { "" },
                    ));
                }
                if reached_limit {
                    logger.warn("file events: directory or descriptor limit reached, coverage is partial");
                }
                reply
            });
            let message = AgentMessage::Response {
                id,
                outcome: outcome.into(),
            };
            if let Err(e) = outbox.control(&message).await {
                logger.warn(format!("cannot answer a file events request: {e}"));
            }
        });
    }

    async fn spawn_apply_daemon(&mut self, id: RequestId, settings: DaemonSettings) {
        let engine = self.engine.as_mut();
        match engine.and_then(|e| Some((e.host_gateway, e.daemon.as_mut()?))) {
            Some((host_gateway, applier)) => {
                applier.spawn(id, settings.with_host_gateway(host_gateway));
            }
            None => {
                let error =
                    AgentError::new(AgentErrorCode::NotReady, "the engine is not configured");
                self.respond(id, Err(error)).await;
            }
        }
    }

    async fn respond(&mut self, id: RequestId, result: Result<Reply, AgentError>) {
        self.send(&AgentMessage::Response {
            id,
            outcome: result.into(),
        })
        .await;
    }

    async fn configure(&mut self, config: AgentConfig) {
        if self.engine.is_some() {
            self.logger.warn("ignored a second config message");
            return;
        }
        self.configured_at = Some(Instant::now());
        let mut engine = Engine::default();
        let result = self.start_engine(&config, &mut engine).await;
        self.prepared_at = Some(Instant::now());
        self.engine = Some(engine);
        if let Err(error) = result {
            self.logger
                .error(format!("cannot start the engine: {error}"));
            self.send(&AgentMessage::StartFailed { error }).await;
        }
    }

    async fn start_engine(
        &mut self,
        config: &AgentConfig,
        engine: &mut Engine,
    ) -> Result<(), AgentError> {
        if !config.protocol_version.is_compatible_with(PROTOCOL_VERSION) {
            return Err(AgentError::new(
                AgentErrorCode::Protocol,
                format!(
                    "wispd speaks protocol {}, the agent {PROTOCOL_VERSION}",
                    config.protocol_version,
                ),
            ));
        }
        let limits = &config.engine.limits;
        limits
            .validate()
            .map_err(|e| AgentError::new(AgentErrorCode::InvalidArgument, e.to_string()))?;
        config
            .engine
            .daemon
            .validate()
            .map_err(|e| AgentError::new(AgentErrorCode::InvalidArgument, e.to_string()))?;
        let user_daemon = &config.engine.daemon;
        env::prepare(
            &self.logger,
            &self.cgroup_root,
            user_daemon.firewall_backend(),
        )
        .await
        .map_err(|e| AgentError::new(AgentErrorCode::Unsupported, e.to_string()))?;
        if user_daemon.needs_host_forwarding() {
            env::enable_ipv4_forwarding(&self.logger).map_err(|e| {
                AgentError::new(
                    AgentErrorCode::Unsupported,
                    format!(
                        "{e}; dockerd's nftables backend needs IPv4 forwarding: set \
                         `firewall-backend = \"iptables\"` or `ip-forward = false` in [docker.daemon]",
                    ),
                )
            })?;
            env::enable_ipv6_forwarding(&self.logger);
        }

        let origin = fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|text| own_cgroup(&text));
        let setup = if self.fast_profile {
            Cgroups::setup_fast
        } else {
            Cgroups::setup
        };
        let cgroups = setup(&self.cgroup_root, std::process::id(), origin).map_err(cgroup_error)?;
        self.logger.info(format!(
            "cgroup {}/wisp ready; enabled {:?} in {}/cgroup.subtree_control",
            self.cgroup_root.display(),
            cgroups.enabled_at_root(),
            self.cgroup_root.display(),
        ));
        prefetch::spawn(self.logger.clone());
        match crate::gpu::sync(std::path::Path::new("/")) {
            Ok(crate::gpu::Outcome::Installed) => self.logger.info(format!(
                "WSL GPU found; containers can request {}",
                crate::gpu::DEVICE,
            )),
            Ok(crate::gpu::Outcome::Removed) => self
                .logger
                .info("no WSL GPU anymore; removed its CDI spec".to_owned()),
            Ok(crate::gpu::Outcome::NoGpu) => {}
            Err(e) => self
                .logger
                .warn(format!("cannot write the GPU CDI spec: {e}")),
        }
        let applied = cgroups.apply_limits(limits);
        engine.metrics = Some(MetricsReader::new(cgroups.root()));
        engine.cgroups = Some(cgroups);
        applied.map_err(cgroup_error)?;
        if let Some(original) = self.original_net.take() {
            if !self.fast_profile
                || !self.shared_vm
                || self.cgroup_root != Path::new("/sys/fs/cgroup")
            {
                return Err(AgentError::new(
                    AgentErrorCode::Unsupported,
                    "egress requires an isolated WSL fast profile",
                ));
            }
            let helper = egress::Egress::start(original).await.map_err(|e| {
                AgentError::new(AgentErrorCode::Unsupported, format!("fast egress: {e}"))
            })?;
            self.egress = Some(helper);
            self.logger.info("fast egress enabled with slirp4netns");
        }
        engine.tasks.version = fast_tasks_enabled(
            self.fast_profile,
            self.shared_vm,
            &self.cgroup_root,
            config.protocol_version,
        )
        .then_some(config.protocol_version);

        let daemon = config
            .engine
            .daemon
            .clone()
            .with_host_gateway(config.engine.host_gateway);
        let validated = self.install_daemon_file(daemon.clone());
        engine.watch_network = config.watch_network
            && config
                .protocol_version
                .supports(wisp_agent_proto::NETWORK_VERSION);
        engine.host_gateway = config.engine.host_gateway;
        if let Some(address) = engine.host_gateway {
            self.logger.info(format!("host gateway {address}"));
        }

        if let Some(port) = config.vsock_port {
            let identity = ProbeIdentity {
                agent_version: VERSION.to_owned(),
                boot_id: self.boot_id.clone(),
            };
            match vsock::listen(port, config.token.clone(), identity, self.logger.clone()) {
                Ok(task) => {
                    engine.vsock = Some(task);
                    engine.vsock_port = Some(port);
                    self.logger.info(format!("listening on vsock port {port}"));
                }
                Err(e) => self.logger.warn(format!(
                    "cannot listen on vsock port {port}: {e}; only the stdio carrier is available",
                )),
            }
        }

        let (events_tx, events_rx) = mpsc::channel(8);
        let fast_crun = self.fast_profile && uses_bundled_crun(user_daemon);
        let fast_nft = self.fast_profile
            && self.shared_vm
            && self.egress.is_none()
            && self.cgroup_root == Path::new("/sys/fs/cgroup")
            && user_daemon.firewall_backend() == FirewallBackend::Nftables
            && fs::read_to_string("/etc/wisp-release")
                .is_ok_and(|text| text.lines().any(|line| line == "WISP_FAST_NFT=1"));
        if fast_nft {
            self.logger.info("using private Fast nftables frontend");
        }
        let (supervisor, health) = Supervisor::new(
            EngineLauncher::new(self.logger.clone(), self.daemon_file.path().to_path_buf())
                .with_fast_crun(fast_crun)
                .with_fast_nft(fast_nft),
            RestartPolicy::default(),
            VERSION,
            events_tx,
        );
        let supervisor = supervisor.gate_dockerd(validated);
        let (commands, commands_rx) = mpsc::channel(1);
        engine.supervisor = Some((commands, tokio::spawn(supervisor.run(commands_rx))));
        engine.daemon = Some(DaemonApplier::new(
            Arc::clone(&self.daemon_file),
            daemon,
            DockerdReloader(health.clone()),
            self.outbox.clone(),
            self.logger.clone(),
        ));
        self.health = Some(health);
        self.events = Some(events_rx);
        Ok(())
    }

    /// A changed file needs `dockerd --validate`, which runs beside containerd's start;
    /// dockerd starts once the file is in place (GH-36).
    fn install_daemon_file(&self, daemon: DaemonSettings) -> Gate {
        let daemon_file = Arc::clone(&self.daemon_file);
        let logger = self.logger.clone();
        Box::pin(async move {
            let started = Instant::now();
            match daemon_file.install(&daemon).await? {
                Installed::Validated => logger.info(format!(
                    "daemon.json checked by dockerd in {} ms",
                    started.elapsed().as_millis(),
                )),
                Installed::Unchanged => {
                    logger.info("daemon.json unchanged since dockerd accepted it");
                }
            }
            Ok(())
        })
    }

    async fn handle(&mut self, request: Request) -> Result<Reply, AgentError> {
        match request {
            Request::Health => Ok(Reply::Health(self.current_health())),
            Request::Stats => {
                let cgroups = self.cgroups()?;
                let memory = cgroups.memory_stats().map_err(cgroup_error)?;
                let cpu = cgroups.cpu_stats().map_err(cgroup_error)?;
                let disk = sys::statvfs(DATA_ROOT.as_ref())
                    .ok()
                    .map(|(total, available)| DiskStats {
                        path: DATA_ROOT.to_owned(),
                        total_bytes: total,
                        available_bytes: available,
                    });
                Ok(Reply::Stats(Stats { memory, cpu, disk }))
            }
            Request::Metrics => self
                .engine
                .as_mut()
                .and_then(|e| e.metrics.as_mut())
                .ok_or_else(|| {
                    AgentError::new(AgentErrorCode::NotReady, "the engine is not configured")
                })?
                .read()
                .map(Reply::Metrics)
                .map_err(cgroup_error),
            Request::Reclaim(ReclaimMode::Full) if self.shared_vm => Err(AgentError::new(
                AgentErrorCode::Unsupported,
                "full reclaim compacts the memory of the whole VM, which WSL shares with other \
                 distros; use light",
            )),
            Request::Reclaim(mode) => {
                let report = self.cgroups()?.reclaim(mode).map_err(cgroup_error)?;
                self.logger.info(format!(
                    "reclaim {mode:?}: asked for {} bytes, memory.current {} -> {}",
                    report.requested_bytes, report.memory_before, report.memory_after,
                ));
                Ok(Reply::Reclaim(report))
            }
            Request::ApplyLimits(limits) => {
                self.cgroups()?
                    .apply_limits(&limits)
                    .map_err(cgroup_error)?;
                self.logger.info(format!("applied limits {limits:?}"));
                Ok(Reply::Ok)
            }
            Request::FsUsage => disk::usage(Path::new(ROOT_FS))
                .map(Reply::FsUsage)
                .map_err(|e| {
                    AgentError::new(AgentErrorCode::Io, format!("statvfs {ROOT_FS}: {e}"))
                }),
            Request::Trim
            | Request::FastTask(_)
            | Request::ApplyDaemon(_)
            | Request::WatchMounts(_)
            | Request::FileEvents(_)
            | Request::Shutdown { .. } => Ok(Reply::Ok),
        }
    }

    fn cgroups(&self) -> Result<&Cgroups, AgentError> {
        self.engine
            .as_ref()
            .and_then(|e| e.cgroups.as_ref())
            .ok_or_else(|| {
                AgentError::new(AgentErrorCode::NotReady, "the engine is not configured")
            })
    }

    fn current_health(&self) -> Health {
        match &self.health {
            Some(health) => health.borrow().clone(),
            None => Health {
                containerd: Default::default(),
                dockerd: Default::default(),
                versions: Versions {
                    agent: VERSION.to_owned(),
                    ..Versions::default()
                },
            },
        }
    }

    async fn send_health(&mut self) {
        let health = match self.health.as_mut() {
            Some(health) => health.borrow_and_update().clone(),
            None => return,
        };
        self.send(&AgentMessage::Event(Event::Health(health))).await;
    }

    async fn on_supervisor_event(&mut self, event: Option<SupervisorEvent>) {
        match event {
            Some(SupervisorEvent::Ready(health, times)) => {
                let vsock_port = self.engine.as_ref().and_then(|e| e.vsock_port);
                let timings = self.timings(times);
                self.logger.info(format!(
                    "engine ready: dockerd {}, containerd {}, {} ms after the config",
                    health.versions.dockerd.as_deref().unwrap_or("?"),
                    health.versions.containerd.as_deref().unwrap_or("?"),
                    self.configured_at.map_or(0, |at| at.elapsed().as_millis()),
                ));
                self.send(&AgentMessage::Ready(Ready {
                    vsock_port,
                    health,
                    timings,
                }))
                .await;
            }
            Some(SupervisorEvent::StartFailed(error)) => {
                self.logger
                    .error(format!("cannot start the engine: {error}"));
                self.send(&AgentMessage::StartFailed { error }).await;
            }
            None => self.events = None,
        }
    }

    fn timings(&self, times: ReadyTimes) -> Option<StartTimings> {
        let configured = self.configured_at?;
        let since = |at: Option<Instant>| {
            at.map_or(0, |at| {
                u64::try_from(at.saturating_duration_since(configured).as_millis())
                    .unwrap_or(u64::MAX)
            })
        };
        Some(StartTimings {
            prepared_ms: since(self.prepared_at),
            containerd_ms: since(times.containerd),
            dockerd_ms: since(times.dockerd),
        })
    }

    async fn shutdown(&mut self, timeout: Duration) {
        self.mounts = None;
        self.streams.abort_all();
        let Some(mut engine) = self.engine.take() else {
            return;
        };
        engine.tasks.shutdown(&self.logger).await;
        if let Some(applier) = engine.daemon.as_mut() {
            applier.shutdown().await;
        }
        if let Some(task) = engine.vsock {
            task.abort();
        }
        if let Some((commands, task)) = engine.supervisor {
            let (done, done_rx) = oneshot::channel();
            if commands
                .send(Command::Shutdown { timeout, done })
                .await
                .is_ok()
            {
                let limit = timeout
                    + RestartPolicy::default().containerd_stop_grace
                    + SUPERVISOR_EXTRA_GRACE;
                if tokio::time::timeout(limit, done_rx).await.is_err() {
                    self.logger.error("the supervisor did not stop in time");
                    task.abort();
                }
            }
            let _ = task.await;
        }
        if let Some(helper) = self.egress.take()
            && let Err(error) = helper.stop().await
        {
            self.logger.warn(format!("fast egress cleanup: {error}"));
        }
        if let Some(cgroups) = engine.cgroups {
            let pid = std::process::id();
            match tokio::task::spawn_blocking(move || cgroups.teardown(pid)).await {
                Ok(errors) if errors.is_empty() => {
                    self.logger.info("removed the wisp cgroup subtree");
                }
                Ok(errors) => {
                    for e in errors {
                        self.logger.warn(format!("cgroup cleanup: {e}"));
                    }
                }
                Err(e) => self.logger.warn(format!("cgroup cleanup panicked: {e}")),
            }
        }
    }
}

/// Respect custom runtime aliases. BuildKit only takes the bundled executable
/// when the profile's default runtime actually refers to that implementation.
fn uses_bundled_crun(daemon: &DaemonSettings) -> bool {
    let extra = &daemon.extra;
    let runtimes = extra.get("runtimes");
    match extra
        .get("default-runtime")
        .and_then(serde_json::Value::as_str)
    {
        Some("wisp-crun") => runtimes
            .and_then(|r| r.get("wisp-crun"))
            .and_then(|r| r.get("runtimeType"))
            .is_some_and(|ty| ty == "io.containerd.wisp-crun.v2"),
        // The daemon merge supplies the pinned crun path if no alias is set.
        Some("crun") => runtimes
            .and_then(|r| r.get("crun"))
            .is_none_or(|r| r["path"] == "/usr/local/bin/crun"),
        _ => false,
    }
}

fn fast_tasks_enabled(
    fast_profile: bool,
    shared_vm: bool,
    cgroup_root: &Path,
    version: wisp_agent_proto::ProtocolVersion,
) -> bool {
    fast_profile
        && shared_vm
        && cgroup_root == Path::new("/sys/fs/cgroup")
        && version.supports(wisp_agent_proto::task::VERSION)
}

fn cgroup_error(error: CgroupError) -> AgentError {
    let code = match &error {
        CgroupError::Limits(_) => AgentErrorCode::InvalidArgument,
        CgroupError::MissingControllers { .. } => AgentErrorCode::Unsupported,
        CgroupError::Io { .. } | CgroupError::StillPopulated(_) => AgentErrorCode::Io,
    };
    AgentError::new(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use wisp_agent_proto::{PROTOCOL_VERSION, ProtocolVersion};

    #[test]
    fn only_bundled_crun_defaults_select_the_build_executor() {
        use serde_json::json;
        for (settings, expected) in [
            (json!({}), false),
            (json!({"default-runtime":"wisp"}), false),
            (json!({"default-runtime":"crun"}), true),
            (
                json!({"default-runtime":"crun","runtimes":{"crun":{"path":"/custom"}}}),
                false,
            ),
            (
                json!({"default-runtime":"wisp-crun","runtimes":{"wisp-crun":{"runtimeType":"io.containerd.wisp-crun.v2"}}}),
                true,
            ),
            (
                json!({"default-runtime":"wisp-crun","runtimes":{"wisp-crun":{"runtimeType":"other.v2"}}}),
                false,
            ),
        ] {
            let daemon = serde_json::from_value(settings).unwrap();
            assert_eq!(super::uses_bundled_crun(&daemon), expected);
        }
    }

    #[test]
    fn task_requests_require_a_dedicated_fast_profile_and_compatible_peer() {
        let enabled = |fast, shared, root: &str, version| {
            super::fast_tasks_enabled(fast, shared, Path::new(root), version)
        };
        let root = "/sys/fs/cgroup";
        assert!(enabled(true, true, root, PROTOCOL_VERSION));
        assert!(!enabled(false, true, root, PROTOCOL_VERSION));
        assert!(!enabled(true, false, root, PROTOCOL_VERSION));
        assert!(!enabled(true, true, "/tmp/test", PROTOCOL_VERSION));
        let older = ProtocolVersion { major: 1, minor: 4 };
        assert!(!enabled(true, true, root, older));
    }
}
