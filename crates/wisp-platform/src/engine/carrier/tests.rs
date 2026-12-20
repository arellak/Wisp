use std::{net::Ipv4Addr, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    time::timeout,
};
use wisp_agent_proto::{
    AgentErrorCode, ComponentHealth, Exit, ExitReason, GuestNetwork, Limits, Outcome,
    ProtocolVersion, StreamId, Versions,
};

use super::*;

const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn forced_stop_diagnostics_keep_only_a_validated_short_container_id() {
    use wisp_agent_proto::LogSource;

    let mut line = LogLine {
        source: LogSource::Dockerd,
        level: LogLevel::Info,
        message: "Container failed to exit within 10s of signal 15 - using the force".into(),
        fields: [
            ("container".into(), "abcdef01".repeat(8)),
            ("args".into(), "private arguments".into()),
        ]
        .into(),
    };
    assert_eq!(stop_container_id(&line), Some("abcdef01abcd"));
    line.fields
        .insert("container".into(), "abcdef01abcd".into());
    assert_eq!(stop_container_id(&line), Some("abcdef01abcd"));
    line.source = LogSource::Containerd;
    assert_eq!(stop_container_id(&line), None);
    line.source = LogSource::Dockerd;
    for bad in ["not a hex id", "abc", "abcdef01abcd private arguments"] {
        line.fields.insert("container".into(), bad.into());
        assert_eq!(stop_container_id(&line), None);
    }
    line.fields
        .insert("container".into(), "abcdef01abcd".into());
    line.message = "ordinary request".into();
    assert_eq!(stop_container_id(&line), None);
}

#[test]
fn buildkit_health_errors_identify_the_session_without_logging_private_fields() {
    use wisp_agent_proto::LogSource;

    let redial = "Unavailable: connection error: desc = \"transport: Error while dialing: only one connection allowed\"";
    let mut line = LogLine {
        source: LogSource::Dockerd,
        level: LogLevel::Error,
        message: "healthcheck failed fatally".into(),
        fields: [
            (
                "error".into(),
                format!("session healthcheck failed fatally: {redial}"),
            ),
            ("span".into(), "private build command".into()),
        ]
        .into(),
    };
    assert_eq!(
        log_message(&line),
        "BuildKit session healthcheck failed fatally (single-use connection cannot be reopened)",
    );
    assert_eq!(
        log_level(&line),
        LogLevel::Debug,
        "GH-290: logged after every build",
    );
    line.source = LogSource::Containerd;
    assert_eq!(log_level(&line), LogLevel::Error);
    assert_eq!(log_message(&line), line.message);
    line.source = LogSource::Dockerd;
    line.fields.insert("error".into(), "unrelated".into());
    assert_eq!(log_message(&line), line.message);
    line.fields.insert(
        "error".into(),
        "session healthcheck failed fatally: private details".into(),
    );
    assert_eq!(
        log_message(&line),
        "BuildKit session healthcheck failed fatally",
    );
    line.fields.insert("error".into(), redial.into());
    line.level = LogLevel::Warn;
    line.message = "healthcheck failed".into();
    assert_eq!(
        log_message(&line),
        "BuildKit session healthcheck failed (single-use connection cannot be reopened)",
    );
    line.fields.clear();
    assert_eq!(log_message(&line), line.message);
}

struct FakeAgent {
    outbox: Outbox,
    inbox: Inbox,
}

impl FakeAgent {
    async fn send(&self, message: &AgentMessage) {
        self.outbox
            .send(Frame::control(message).unwrap())
            .await
            .unwrap();
    }

    async fn frame(&mut self) -> Frame {
        timeout(LIMIT, self.inbox.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn message(&mut self) -> HostMessage {
        loop {
            let frame = self.frame().await;
            if frame.stream.is_control() && frame.kind == FrameKind::Data {
                return frame.decode_control().unwrap();
            }
        }
    }
}

fn running_health() -> Health {
    let running = ComponentHealth {
        state: ComponentState::Running,
        pid: Some(1),
        restarts: 0,
        last_exit: None,
    };
    Health {
        containerd: running.clone(),
        dockerd: running,
        versions: Versions {
            agent: "0.1.0".to_owned(),
            dockerd: Some("29.10.2".to_owned()),
            containerd: None,
        },
    }
}

fn hello(major: u16) -> AgentMessage {
    hello_version(ProtocolVersion {
        major,
        minor: PROTOCOL_VERSION.minor,
    })
}

fn hello_version(protocol_version: ProtocolVersion) -> AgentMessage {
    AgentMessage::Hello(AgentHello {
        protocol_version,
        agent_version: "0.1.0".to_owned(),
        boot_id: Some("boot".to_owned()),
        mem_total: Some(8 << 30),
        network: Some(GuestNetwork {
            default_gateway: Some(Ipv4Addr::new(192, 0, 2, 1)),
            addresses: vec![Ipv4Addr::new(192, 0, 2, 77)],
        }),
    })
}

/// Returns the link and a fake agent that has already sent its magic and `hello`.
async fn start(settings: AgentSettings, hello: AgentMessage) -> (CarrierLink, FakeAgent) {
    let (to_agent, mut agent_in) = duplex(1 << 20);
    let (agent_out, from_agent) = duplex(1 << 20);
    let link = CarrierConnector::new(settings).connect(AgentIo {
        to_agent: Box::new(to_agent),
        from_agent: Box::new(from_agent),
    });
    let (outbox, _writer) = wire::spawn_writer(agent_out);
    outbox.send(Frame::control(&hello).unwrap()).await.unwrap();
    let agent = tokio::spawn(async move {
        wire::read_magic(&mut agent_in).await.unwrap();
        let (inbox, _reader) = wire::spawn_reader(agent_in);
        inbox
    });
    let mut link = link;
    let deadline = Instant::now() + LIMIT;
    let info = link.handshake(deadline).await;
    let inbox = agent.await.unwrap();
    let fake = FakeAgent { outbox, inbox };
    if let Ok(info) = info {
        assert_eq!(info.version, "0.1.0");
    }
    (link, fake)
}

fn stdio_settings() -> AgentSettings {
    AgentSettings {
        transport: EngineTransport::Stdio,
        engine: EngineSettings {
            daemon: Default::default(),
            limits: Limits {
                memory_max: Some(2 << 30),
                swap_max: Some(0),
                memory_high: None,
                cpus: None,
            },
            host_gateway: None,
        },
        resources: None,
        host_gateway: false,
    }
}

#[tokio::test(start_paused = true)]
async fn configures_waits_for_ready_relays_a_stream_and_shuts_down() {
    let (mut link, mut agent) = start(stdio_settings(), hello(1)).await;
    let HostMessage::Config(config) = agent.message().await else {
        panic!("expected config");
    };
    assert_eq!(config.protocol_version, PROTOCOL_VERSION);
    assert_eq!(config.vsock_port, None);
    assert_eq!(config.engine.limits.memory_max, Some(2 << 30));
    assert!(link.transport().is_none());

    agent
        .send(&AgentMessage::Event(Event::Log(LogLine {
            source: wisp_agent_proto::LogSource::Dockerd,
            level: LogLevel::Info,
            message: "API listen on /var/run/docker.sock".to_owned(),
            fields: Default::default(),
        })))
        .await;
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: Some(wisp_agent_proto::StartTimings {
                prepared_ms: 20,
                containerd_ms: 230,
                dockerd_ms: 1100,
            }),
        }))
        .await;
    assert_eq!(link.timings(), None);
    link.wait_ready(Instant::now() + LIMIT).await.unwrap();
    assert_eq!(
        link.timings().and_then(|t| t.agent).map(|a| a.dockerd_ms),
        Some(1100),
    );
    let transport = link.transport().unwrap();
    assert_eq!(transport.kind(), super::super::TransportKind::StdioMux);

    let mut stream = transport.connect().await.unwrap();
    stream
        .write_all(b"GET /_ping HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
    let open = agent.frame().await;
    assert_eq!((open.stream, open.kind), (StreamId(1), FrameKind::Open));
    let mut request = Vec::new();
    loop {
        let frame = agent.frame().await;
        match frame.kind {
            FrameKind::Data => request.extend_from_slice(&frame.payload),
            FrameKind::Fin => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(request, b"GET /_ping HTTP/1.1\r\n\r\n");
    agent
        .outbox
        .send(Frame::data(
            StreamId(1),
            b"HTTP/1.1 200 OK\r\n\r\nOK".to_vec(),
        ))
        .await
        .unwrap();
    agent.outbox.send(Frame::fin(StreamId(1))).await.unwrap();
    let mut response = Vec::new();
    timeout(LIMIT, stream.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response, b"HTTP/1.1 200 OK\r\n\r\nOK");

    let shutdown = tokio::spawn(async move {
        let result = link.shutdown(Duration::from_secs(30)).await;
        (link, result)
    });
    let (id, timeout_asked) = match agent.message().await {
        HostMessage::Request {
            id,
            request: Request::Shutdown { timeout },
        } => (id, timeout),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(timeout_asked, Duration::from_secs(20));
    agent
        .send(&AgentMessage::Response {
            id,
            outcome: Outcome::Result(Reply::Ok),
        })
        .await;
    agent
        .send(&AgentMessage::Exiting(Exit {
            reason: ExitReason::Shutdown,
            error: None,
        }))
        .await;
    // Keep both the agent's stdout and an old transport open. Neither owns
    // the lifetime of wispd's writer once the agent has acknowledged exit.
    let (link, result) = timeout(WRITER_GRACE / 2, shutdown).await.unwrap().unwrap();
    result.unwrap();
    assert!(link.transport().is_none());
    assert!(matches!(
        transport.connect().await,
        Err(TransportError::Closed),
    ));
    assert!(timeout(LIMIT, agent.inbox.recv()).await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn terminal_health_arriving_before_a_stale_ready_prevents_start() {
    let (mut link, mut agent) = start(stdio_settings(), hello(1)).await;
    agent.message().await;
    let mut health = running_health();
    health.dockerd.state = ComponentState::Failed;
    agent
        .send(&AgentMessage::Event(Event::Health(health)))
        .await;
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: None,
        }))
        .await;
    let error = link.wait_ready(Instant::now() + LIMIT).await.unwrap_err();
    assert!(error.to_string().contains("dockerd"), "{error}");
    assert!(link.transport().is_none());
}

#[tokio::test(start_paused = true)]
async fn only_terminal_component_failures_end_supervision() {
    for name in ["dockerd", "containerd"] {
        let (mut link, mut agent) = start(stdio_settings(), hello(1)).await;
        agent.message().await;
        agent
            .send(&AgentMessage::Ready(Ready {
                vsock_port: None,
                health: running_health(),
                timings: None,
            }))
            .await;
        link.wait_ready(Instant::now() + LIMIT).await.unwrap();
        let mut health = running_health();
        for state in [
            ComponentState::Restarting,
            ComponentState::Running,
            ComponentState::Failed,
        ] {
            let component = if name == "dockerd" {
                &mut health.dockerd
            } else {
                &mut health.containerd
            };
            component.state = state;
            component.last_exit = Some("exit status 137".into());
            agent
                .send(&AgentMessage::Event(Event::Health(health.clone())))
                .await;
            let failure = timeout(LIMIT, link.failure()).await;
            if state == ComponentState::Failed {
                let message = failure.unwrap().to_string();
                assert!(message.contains(name), "{message}");
                assert!(message.contains("exit status 137"), "{message}");
            } else {
                assert!(failure.is_err(), "unexpected failure: {failure:?}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_writer_ends_the_carrier_even_with_a_live_reader() {
    let (mut link, mut agent) = start(stdio_settings(), hello(1)).await;
    agent.message().await;
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: None,
        }))
        .await;
    link.wait_ready(Instant::now() + LIMIT).await.unwrap();
    link.running.as_ref().unwrap().writer.abort();
    assert!(matches!(
        timeout(LIMIT, link.failure()).await.unwrap(),
        AgentError::Closed,
    ));
}

#[tokio::test(start_paused = true)]
async fn a_full_outbox_cannot_block_failure_reports() {
    let (outbox, mut wire) = mpsc::channel(1);
    outbox.send(Frame::ping(7)).await.unwrap();
    let mux = Mux::new(outbox.clone());
    let (tx, inbox) = mpsc::channel(1);
    let (calls, calls_rx) = mpsc::channel(1);
    let (exit, _) = watch::channel(false);
    let (fail, failed) = oneshot::channel();
    let task = tokio::spawn(dispatch(inbox, outbox, mux, calls_rx, exit, fail, None));
    let (reply, answer) = oneshot::channel();
    calls
        .send(Call {
            request: Request::Health,
            reply,
        })
        .await
        .unwrap();
    // The dispatcher has accepted the request, but cannot yet send it.
    let _permit = calls.reserve().await.unwrap();
    let mut health = running_health();
    health.containerd.state = ComponentState::Failed;
    let event = AgentMessage::Event(Event::Health(health));
    tx.send(Ok(Frame::control(&event).unwrap())).await.unwrap();
    let error = timeout(LIMIT, failed).await.unwrap().unwrap();
    assert!(error.to_string().contains("containerd"), "{error}");
    assert_eq!(wire.recv().await.unwrap().nonce().unwrap(), 7);
    let request = timeout(LIMIT, wire.recv()).await.unwrap().unwrap();
    let HostMessage::Request { id, .. } = request.decode_control().unwrap() else {
        panic!("expected the queued request");
    };
    let response = AgentMessage::Response {
        id,
        outcome: Outcome::Result(Reply::Health(running_health())),
    };
    tx.send(Ok(Frame::control(&response).unwrap()))
        .await
        .unwrap();
    assert!(matches!(answer.await.unwrap(), Ok(Reply::Health(_))));
    drop(tx);
    task.await.unwrap();
}

#[test]
fn cancelled_polls_release_reply_senders_without_disrupting_shutdown() {
    let (outbox, mut wire) = mpsc::channel(1);
    let mut pending = PendingReplies::new();
    let exited = watch::Sender::new(false);
    let (reply, mut health) = oneshot::channel();
    Call {
        request: Request::Health,
        reply,
    }
    .send(1, outbox.try_reserve().unwrap(), &mut pending);
    wire.try_recv().unwrap();
    for id in 2..100 {
        let (reply, answer) = oneshot::channel();
        Call {
            request: Request::Stats,
            reply,
        }
        .send(id, outbox.try_reserve().unwrap(), &mut pending);
        wire.try_recv().unwrap();
        drop(answer);
        assert_eq!(pending.len(), 2, "only Health and this poll remain");
    }

    let (reply, mut shutdown) = oneshot::channel();
    let request = Request::Shutdown {
        timeout: Duration::from_secs(20),
    };
    Call {
        request: request.clone(),
        reply,
    }
    .send(100, outbox.try_reserve().unwrap(), &mut pending);
    assert_eq!(
        wire.try_recv()
            .unwrap()
            .decode_control::<HostMessage>()
            .unwrap(),
        HostMessage::Request { id: 100, request },
    );
    assert_eq!(pending.len(), 2);
    let mut respond = |id, reply| {
        let frame = Frame::control(&AgentMessage::Response {
            id,
            outcome: Outcome::Result(reply),
        })
        .unwrap();
        assert!(on_control(frame, &outbox, &mut pending, &exited, None).is_none());
    };
    respond(99, Reply::Ok);
    assert!(matches!(
        shutdown.try_recv(),
        Err(oneshot::error::TryRecvError::Empty),
    ));
    respond(100, Reply::Ok);
    respond(1, Reply::Health(running_health()));
    assert!(matches!(shutdown.try_recv(), Ok(Ok(Reply::Ok))));
    assert!(matches!(health.try_recv(), Ok(Ok(Reply::Health(_)))));
    assert!(pending.is_empty());
}

#[test]
fn an_accepted_mutation_is_sent_even_if_its_caller_has_left() {
    let (outbox, mut wire) = mpsc::channel(1);
    let mut pending = PendingReplies::new();
    let (reply, answer) = oneshot::channel();
    drop(answer);
    let request = Request::ApplyLimits(Limits::default());
    Call {
        request: request.clone(),
        reply,
    }
    .send(7, outbox.try_reserve().unwrap(), &mut pending);
    assert_eq!(
        wire.try_recv()
            .unwrap()
            .decode_control::<HostMessage>()
            .unwrap(),
        HostMessage::Request { id: 7, request },
    );
    assert!(pending.is_empty());
}

#[tokio::test]
async fn request_errors_keep_the_agent_error() {
    use wisp_core::{ErrorCode, HasErrorCode};

    let (mut link, mut agent) = start(stdio_settings(), hello(1)).await;
    agent.message().await;
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: None,
        }))
        .await;
    link.wait_ready(Instant::now() + LIMIT).await.unwrap();
    let control = link.control().unwrap();
    let request = tokio::spawn(async move { control.request(Request::Health).await });
    let HostMessage::Request { id, .. } = agent.message().await else {
        panic!("expected a request");
    };
    agent
        .send(&AgentMessage::Response {
            id,
            outcome: Outcome::Error(wisp_agent_proto::AgentError::new(
                AgentErrorCode::InvalidArgument,
                "dockerd rejects the settings: unknown key",
            )),
        })
        .await;
    match timeout(LIMIT, request).await.unwrap().unwrap() {
        Err(error @ AgentError::Agent(_)) => {
            assert_eq!(error.code(), ErrorCode::ConfigInvalid);
            assert!(error.to_string().contains("unknown key"), "{error}");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn start_failed_is_reported() {
    let (mut link, mut agent) = start(stdio_settings(), hello(1)).await;
    agent.message().await;
    agent
        .send(&AgentMessage::StartFailed {
            error: wisp_agent_proto::AgentError::new(
                AgentErrorCode::Unsupported,
                "cgroup v2 is not mounted",
            ),
        })
        .await;
    match link.wait_ready(Instant::now() + LIMIT).await {
        Err(AgentError::Agent(reported)) => {
            assert_eq!(reported.code, AgentErrorCode::Unsupported);
            assert!(reported.message.contains("cgroup v2"));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn an_incompatible_agent_is_refused() {
    let (to_agent, _agent_in) = duplex(1 << 16);
    let (agent_out, from_agent) = duplex(1 << 16);
    let mut link = CarrierConnector::new(stdio_settings()).connect(AgentIo {
        to_agent: Box::new(to_agent),
        from_agent: Box::new(from_agent),
    });
    let (outbox, _writer) = wire::spawn_writer(agent_out);
    outbox
        .send(Frame::control(&hello_version(ProtocolVersion { major: 2, minor: 0 })).unwrap())
        .await
        .unwrap();
    match link.handshake(Instant::now() + LIMIT).await {
        Err(AgentError::Protocol(message)) => assert!(message.contains("protocol 2.0")),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn auto_falls_back_to_stdio_without_a_vsock_listener() {
    let settings = AgentSettings {
        transport: EngineTransport::Auto,
        ..stdio_settings()
    };
    let (mut link, mut agent) = start(settings, hello(1)).await;
    let HostMessage::Config(config) = agent.message().await else {
        panic!("expected config");
    };
    let port = config.vsock_port.unwrap();
    assert!((VSOCK_PORT_BASE..VSOCK_PORT_BASE + VSOCK_PORT_SPAN).contains(&port));
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: None,
        }))
        .await;
    link.wait_ready(Instant::now() + LIMIT).await.unwrap();
    assert_eq!(
        link.transport().unwrap().kind(),
        super::super::TransportKind::StdioMux,
    );
}

#[tokio::test]
async fn hvsocket_without_a_listener_fails_the_start() {
    let settings = AgentSettings {
        transport: EngineTransport::Hvsocket,
        ..stdio_settings()
    };
    let (mut link, mut agent) = start(settings, hello(1)).await;
    agent.message().await;
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: None,
        }))
        .await;
    assert!(matches!(
        link.wait_ready(Instant::now() + LIMIT).await,
        Err(AgentError::Transport(TransportError::Discovery(_))),
    ));
}

#[tokio::test]
async fn an_agent_without_probe_proofs_is_never_probed() {
    let old = ProtocolVersion { major: 1, minor: 0 };
    for (transport, falls_back) in [
        (EngineTransport::Hvsocket, false),
        (EngineTransport::Auto, true),
    ] {
        let settings = AgentSettings {
            transport,
            ..stdio_settings()
        };
        let (mut link, mut agent) = start(settings, hello_version(old)).await;
        let HostMessage::Config(config) = agent.message().await else {
            panic!("expected config");
        };
        agent
            .send(&AgentMessage::Ready(Ready {
                vsock_port: config.vsock_port,
                health: running_health(),
                timings: None,
            }))
            .await;
        let result = link.wait_ready(Instant::now() + LIMIT).await;
        if falls_back {
            result.unwrap();
            assert_eq!(
                link.transport().unwrap().kind(),
                super::super::TransportKind::StdioMux,
            );
        } else {
            match result {
                Err(AgentError::Transport(TransportError::Discovery(message))) => {
                    assert!(message.contains("protocol 1.0"), "{message}");
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn a_dead_carrier_closes_streams_and_shutdown_succeeds() {
    let (mut link, mut agent) = start(stdio_settings(), hello(1)).await;
    agent.message().await;
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: None,
        }))
        .await;
    link.wait_ready(Instant::now() + LIMIT).await.unwrap();
    let transport = link.transport().unwrap();
    let mut stream = transport.connect().await.unwrap();
    drop(agent);
    assert!(matches!(
        timeout(LIMIT, link.failure()).await.unwrap(),
        AgentError::Closed,
    ));
    let mut buf = Vec::new();
    timeout(LIMIT, stream.read_to_end(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        link.shutdown(Duration::from_secs(5)).await,
        Err(AgentError::Closed),
    ));
}

#[test]
fn settings_follow_the_config() {
    let mut config = Config::default();
    config.engine.transport = EngineTransport::Stdio;
    config.resources.memory_max = Some(wisp_core::ByteSize::gib(2).into());
    config.resources.swap_max = Some(wisp_core::ByteSize::gib(1).into());
    config.resources.memory_high = Some(wisp_core::ByteSize::mib(1536));
    config.resources.cpus = Some(1.5);
    config.docker.daemon.debug = Some(true);
    let settings = AgentSettings::from_config(&config);
    assert_eq!(settings.transport, EngineTransport::Stdio);
    assert_eq!(settings.resources.as_ref(), Some(&config.resources));
    assert_eq!(settings.engine.daemon, config.docker.daemon);
    assert!(settings.host_gateway);
}

#[tokio::test]
async fn unresolved_gateway_requests_network_updates_only_when_enabled() {
    for enabled in [true, false] {
        let settings = AgentSettings {
            host_gateway: enabled,
            ..stdio_settings()
        };
        let AgentMessage::Hello(mut greeting) = hello(1) else {
            unreachable!()
        };
        greeting.network = Some(GuestNetwork::default());
        let (_link, mut agent) = start(settings, AgentMessage::Hello(greeting)).await;
        let HostMessage::Config(config) = agent.message().await else {
            panic!("expected config");
        };
        assert_eq!(config.engine.host_gateway, None);
        assert_eq!(config.watch_network, enabled);
    }
}

#[tokio::test]
async fn network_events_reach_an_existing_control_handle() {
    let (mut link, mut agent) = start(stdio_settings(), hello(1)).await;
    let HostMessage::Config(mut config) = agent.message().await else {
        panic!("expected config");
    };
    // Simulate a mirrored address without depending on the test machine's interfaces.
    let started = link.started.as_mut().unwrap();
    config.engine.host_gateway = Some(Ipv4Addr::new(192, 0, 2, 77).into());
    started.gateway = GatewayUpdates::new(&started.hello, &config.engine);
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: None,
        }))
        .await;
    link.wait_ready(Instant::now() + LIMIT).await.unwrap();
    let control = link.control().unwrap();
    assert_eq!(control.host_gateway(), HostGateway::Configured);
    let mut changes = link.running.as_ref().unwrap().gateway.clone().unwrap();
    agent
        .send(&AgentMessage::Event(
            Event::Network(GuestNetwork::default()),
        ))
        .await;
    timeout(LIMIT, changes.changed()).await.unwrap().unwrap();
    assert_eq!(control.host_gateway(), HostGateway::Unavailable);
}

#[test]
fn gateway_discovery_retries_without_ever_publishing_an_unverified_router() {
    let AgentMessage::Hello(hello) = hello(1) else {
        unreachable!()
    };
    let network = hello.network.as_ref().unwrap();
    let router = network.default_gateway.unwrap();
    let shared = network.addresses[0];
    let mut engine = EngineSettings::default();
    let updates = GatewayUpdates::new(&hello, &engine).unwrap();
    let rx = updates.latest.subscribe();
    assert_eq!(*rx.borrow(), HostGateway::Unavailable);
    updates.update(network, |_| false);
    assert_eq!(*rx.borrow(), HostGateway::Unavailable);
    updates.update(network, |ip| ip == shared);
    assert_eq!(*rx.borrow(), HostGateway::Updated(shared));
    updates.update(network, |_| false);
    assert_eq!(*rx.borrow(), HostGateway::Unavailable);
    let delayed_nat = GatewayUpdates::new(&hello, &engine).unwrap();
    delayed_nat.update(network, |ip| ip == router);
    assert_eq!(*delayed_nat.latest.borrow(), HostGateway::Updated(router));
    engine.host_gateway = Some(router.into());
    assert!(GatewayUpdates::new(&hello, &engine).is_none());
    engine.host_gateway = None;
    engine.daemon = engine.daemon.with_host_gateway(Some(shared.into()));
    assert!(GatewayUpdates::new(&hello, &engine).is_none());
}

#[test]
fn mirrored_gateway_ignores_routers_and_tracks_only_shared_addresses() {
    let AgentMessage::Hello(mut hello) = hello(1) else {
        unreachable!()
    };
    let initial = Ipv4Addr::new(192, 0, 2, 77);
    let next = Ipv4Addr::new(192, 0, 2, 78);
    let router = Ipv4Addr::new(192, 0, 2, 1);
    let mut engine = EngineSettings {
        host_gateway: Some(initial.into()),
        ..Default::default()
    };
    let updates = GatewayUpdates::new(&hello, &engine).unwrap();
    let rx = updates.latest.subscribe();
    assert_eq!(*rx.borrow(), HostGateway::Configured);
    let mut network = GuestNetwork {
        default_gateway: Some(router),
        addresses: vec![Ipv4Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST, router, next],
    };
    updates.update(&network, |ip| ip == router);
    assert_eq!(*rx.borrow(), HostGateway::Unavailable);
    updates.update(&network, |_| true);
    assert_eq!(*rx.borrow(), HostGateway::Updated(next));
    network.addresses = vec![initial];
    updates.update(&network, |ip| ip == initial);
    assert_eq!(*rx.borrow(), HostGateway::Configured);

    hello.protocol_version = wisp_agent_proto::METRICS_VERSION;
    assert!(GatewayUpdates::new(&hello, &engine).is_none());
    hello.protocol_version = PROTOCOL_VERSION;
    engine.daemon = engine.daemon.with_host_gateway(Some(next.into()));
    assert!(GatewayUpdates::new(&hello, &engine).is_none());
}

#[tokio::test]
async fn the_default_cap_follows_the_vm_size_from_the_hello() {
    let settings = AgentSettings::from_config(&Config {
        engine: wisp_core::config::EngineConfig {
            transport: EngineTransport::Stdio,
            ..Default::default()
        },
        ..Config::default()
    });
    let (mut link, mut agent) = start(settings, hello(1)).await;
    let HostMessage::Config(config) = agent.message().await else {
        panic!("expected config");
    };
    assert_eq!(
        config.engine.limits,
        Limits {
            memory_max: Some(4 << 30),
            swap_max: Some(0),
            memory_high: None,
            cpus: None,
        },
    );
    agent
        .send(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: running_health(),
            timings: None,
        }))
        .await;
    link.wait_ready(Instant::now() + LIMIT).await.unwrap();
    assert_eq!(link.control().unwrap().vm_memory(), Some(8 << 30));
}

#[tokio::test]
async fn limits_that_do_not_fit_the_vm_fail_the_start() {
    let mut config = Config::default();
    config.resources.memory_high = Some(wisp_core::ByteSize::gib(6));
    config.resources.swap_max = Some(wisp_core::ByteSize::gib(1).into());
    let (to_agent, _agent_in) = duplex(1 << 20);
    let (agent_out, from_agent) = duplex(1 << 20);
    let mut link = CarrierConnector::new(AgentSettings::from_config(&config)).connect(AgentIo {
        to_agent: Box::new(to_agent),
        from_agent: Box::new(from_agent),
    });
    let (outbox, _writer) = wire::spawn_writer(agent_out);
    outbox
        .send(Frame::control(&hello(1)).unwrap())
        .await
        .unwrap();
    let error = link.handshake(Instant::now() + LIMIT).await.unwrap_err();
    assert!(matches!(error, AgentError::Resources(_)), "{error}");
    assert_eq!(
        wisp_core::HasErrorCode::code(&error),
        wisp_core::ErrorCode::ConfigInvalid,
    );
}

#[test]
fn a_settings_source_is_read_at_every_connect() {
    let current = Arc::new(std::sync::Mutex::new(stdio_settings()));
    let connector = CarrierConnector::with_source({
        let current = current.clone();
        move || current.lock().unwrap().clone()
    });
    let io = || {
        let (a, b) = duplex(64);
        AgentIo {
            to_agent: Box::new(a),
            from_agent: Box::new(b),
        }
    };
    assert_eq!(
        connector.connect(io()).settings.transport,
        EngineTransport::Stdio,
    );
    current.lock().unwrap().transport = EngineTransport::Hvsocket;
    assert_eq!(
        connector.connect(io()).settings.transport,
        EngineTransport::Hvsocket,
    );
}
