//! A synchronous wispd stand-in: speaks the agent carrier over `wsl.exe` stdio.

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, ExitStatus, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use wisp_agent_proto::{
    AgentError, AgentHello, AgentMessage, CARRIER_MAGIC, Event, Frame, FrameDecoder, FrameKind,
    HostMessage, LogLevel, LogSource, Reply, Request, RequestId, check_magic,
};

use crate::wsl::{self, User};
use wisp_platform::wsl::decode_output;

const HELLO_TIMEOUT: Duration = Duration::from_secs(20);

enum Incoming {
    Frame(Frame),
    Failed(String),
    Closed,
}

/// WSL distros share one network namespace; dockerd's firewall rules and `ip_forward` land
/// there unless the agent runs in a namespace of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Shared,
    Isolated,
}

pub struct AgentSession {
    child: Child,
    stdin: Option<ChildStdin>,
    incoming: mpsc::Receiver<Incoming>,
    streams: VecDeque<Frame>,
    pub history: Vec<(Instant, AgentMessage)>,
    pub hello: AgentHello,
    next_id: RequestId,
    closed: bool,
}

impl AgentSession {
    pub fn start(distro: &str, network: Network) -> anyhow::Result<Self> {
        let mut command = match network {
            Network::Shared => {
                wsl::exec(distro, User::Root, "/usr/local/bin/wisp-agent", &["serve"])?
            }
            Network::Isolated => wsl::exec(
                distro,
                User::Root,
                "/usr/bin/unshare",
                &["-n", "/usr/local/bin/wisp-agent", "serve"],
            )?,
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot start wsl.exe")?;
        let stdout = child.stdout.take().context("stdout is not piped")?;
        let stderr = child.stderr.take().context("stderr is not piped")?;
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                println!("    | {line}");
            }
        });
        let (tx, incoming) = mpsc::channel();
        thread::spawn(move || read_carrier(stdout, &tx));
        let mut session = Self {
            child,
            stdin: None,
            incoming,
            streams: VecDeque::new(),
            history: Vec::new(),
            hello: AgentHello {
                protocol_version: wisp_agent_proto::PROTOCOL_VERSION,
                agent_version: String::new(),
                boot_id: None,
                mem_total: None,
                network: None,
            },
            next_id: 1,
            closed: false,
        };
        session.stdin = session.child.stdin.take();
        session.hello = session.wait_for(HELLO_TIMEOUT, |m| match m {
            AgentMessage::Hello(hello) => Some(hello.clone()),
            _ => None,
        })?;
        let stdin = session.stdin.as_mut().context("stdin is not piped")?;
        stdin.write_all(&CARRIER_MAGIC)?;
        stdin.flush()?;
        Ok(session)
    }

    pub fn send_frame(&mut self, frame: &Frame) -> anyhow::Result<()> {
        let stdin = self.stdin.as_mut().context("stdin is closed")?;
        stdin.write_all(&frame.encode()?)?;
        stdin.flush()?;
        Ok(())
    }

    pub fn send(&mut self, message: &HostMessage) -> anyhow::Result<()> {
        self.send_frame(&Frame::control(message)?)
    }

    pub fn request(
        &mut self,
        request: Request,
        timeout: Duration,
    ) -> anyhow::Result<Result<Reply, AgentError>> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&HostMessage::Request { id, request })?;
        self.wait_for(timeout, |m| match m {
            AgentMessage::Response { id: got, outcome } if *got == id => Some(match outcome {
                wisp_agent_proto::Outcome::Result(reply) => Ok(reply.clone()),
                wisp_agent_proto::Outcome::Error(error) => Err(error.clone()),
            }),
            _ => None,
        })
    }

    /// Returns the first control message for which `pick` returns `Some`. Every message
    /// lands in `history`; log events are also printed.
    pub fn wait_for<T>(
        &mut self,
        timeout: Duration,
        mut pick: impl FnMut(&AgentMessage) -> Option<T>,
    ) -> anyhow::Result<T> {
        let deadline = Instant::now() + timeout;
        loop {
            let frame = self.next_frame(deadline)?;
            if !frame.stream.is_control() {
                self.streams.push_back(frame);
                continue;
            }
            if frame.kind != FrameKind::Data {
                continue;
            }
            let message: AgentMessage = frame.decode_control()?;
            print_log(&message);
            let picked = pick(&message);
            self.history.push((Instant::now(), message));
            if let Some(value) = picked {
                return Ok(value);
            }
        }
    }

    pub fn stream_frame(&mut self, timeout: Duration) -> anyhow::Result<Frame> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(frame) = self.streams.pop_front() {
                return Ok(frame);
            }
            let frame = self.next_frame(deadline)?;
            if frame.stream.is_control() {
                if frame.kind == FrameKind::Data {
                    let message: AgentMessage = frame.decode_control()?;
                    print_log(&message);
                    self.history.push((Instant::now(), message));
                }
                continue;
            }
            return Ok(frame);
        }
    }

    fn next_frame(&mut self, deadline: Instant) -> anyhow::Result<Frame> {
        if self.closed {
            bail!("the agent closed the carrier");
        }
        let wait = deadline.saturating_duration_since(Instant::now());
        match self.incoming.recv_timeout(wait) {
            Ok(Incoming::Frame(frame)) => Ok(frame),
            Ok(Incoming::Failed(error)) => {
                self.closed = true;
                bail!("carrier failed: {error}")
            }
            Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => {
                self.closed = true;
                bail!("the agent closed the carrier")
            }
            Err(RecvTimeoutError::Timeout) => bail!("timed out waiting for the agent"),
        }
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> anyhow::Result<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() > deadline {
                bail!("wsl.exe did not exit within {timeout:?}");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for AgentSession {
    fn drop(&mut self) {
        self.stdin = None;
        if self.wait_exit(Duration::from_secs(40)).is_err() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn read_carrier(mut stdout: impl Read, tx: &mpsc::Sender<Incoming>) {
    let mut magic = [0; CARRIER_MAGIC.len()];
    if let Err(e) = stdout.read_exact(&mut magic) {
        let _ = tx.send(Incoming::Failed(format!("no carrier magic: {e}")));
        return;
    }
    if check_magic(&magic).is_err() {
        let mut rest = magic.to_vec();
        let _ = stdout.read_to_end(&mut rest);
        let _ = tx.send(Incoming::Failed(format!(
            "not an agent carrier: {}",
            decode_output(&rest).trim(),
        )));
        return;
    }
    let mut decoder = FrameDecoder::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = match stdout.read(&mut buf) {
            Ok(0) => {
                let _ = tx.send(Incoming::Closed);
                return;
            }
            Ok(n) => n,
            Err(e) => {
                let _ = tx.send(Incoming::Failed(e.to_string()));
                return;
            }
        };
        decoder.push(&buf[..n]);
        loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    if tx.send(Incoming::Frame(frame)).is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(Incoming::Failed(e.to_string()));
                    return;
                }
            }
        }
    }
}

fn print_log(message: &AgentMessage) {
    if let AgentMessage::Event(Event::Log(line)) = message
        && line.source != LogSource::Agent
        && line.level <= LogLevel::Warn
    {
        println!("    {:?}/{:?}: {}", line.source, line.level, line.message);
    }
}
