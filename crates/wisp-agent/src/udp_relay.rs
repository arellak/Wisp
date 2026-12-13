//! `wisp-agent udp-relay`: carries datagrams between wispd's Windows listener for one
//! published UDP port and the VM's own loopback (GH-275). WSL forwards only TCP from Windows
//! `localhost`, and a port published on `127.0.0.1` or `::1` is reachable only from inside
//! the VM, like WSL's TCP relay reaches it.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UdpSocket,
    sync::mpsc,
    task::JoinHandle,
    time::Instant,
};
use wisp_agent_proto::{MAX_DATAGRAM, UDP_HEADER_LEN, UdpHeader, encode_datagram};

pub const FLOW_IDLE: Duration = Duration::from_secs(120);
pub const MAX_FLOWS: usize = 256;
const OUTBOX: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    #[error("expected <loopback address>:<port>, got {0:?}")]
    Syntax(String),
    #[error("the relay only reaches the VM's own loopback, not {0}")]
    NotLoopback(IpAddr),
    #[error("port 0 cannot be published")]
    PortZero,
}

/// A port on the VM's own loopback: `127.0.0.1:<port>` or `[::1]:<port>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target(SocketAddr);

impl Target {
    pub fn addr(self) -> SocketAddr {
        self.0
    }
}

impl FromStr for Target {
    type Err = TargetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let addr: SocketAddr = s.parse().map_err(|_| TargetError::Syntax(s.to_owned()))?;
        if !addr.ip().is_loopback() {
            return Err(TargetError::NotLoopback(addr.ip()));
        }
        if addr.port() == 0 {
            return Err(TargetError::PortZero);
        }
        Ok(Self(addr))
    }
}

struct Flow {
    socket: Arc<UdpSocket>,
    last: Arc<AtomicU64>,
    replies: JoinHandle<()>,
}

impl Drop for Flow {
    fn drop(&mut self) {
        self.replies.abort();
    }
}

struct Clock(Instant);

impl Clock {
    fn now(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

fn unspecified(target: SocketAddr) -> SocketAddr {
    match target {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    }
}

async fn open_flow(
    target: SocketAddr,
    id: u32,
    clock: &Arc<Clock>,
    outbox: &mpsc::Sender<Vec<u8>>,
) -> io::Result<Flow> {
    let socket = UdpSocket::bind(unspecified(target)).await?;
    socket.connect(target).await?;
    let socket = Arc::new(socket);
    let last = Arc::new(AtomicU64::new(clock.now()));
    let replies = tokio::spawn({
        let (socket, last, clock, outbox) =
            (socket.clone(), last.clone(), clock.clone(), outbox.clone());
        async move {
            let mut buf = vec![0; MAX_DATAGRAM];
            loop {
                let len = match socket.recv(&mut buf).await {
                    Ok(len) => len,
                    // An ICMP unreachable for an earlier datagram; the service may come back.
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset,
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => return,
                };
                last.store(clock.now(), Ordering::Relaxed);
                let Ok(frame) = encode_datagram(id, &buf[..len]) else {
                    continue;
                };
                if outbox.send(frame).await.is_err() {
                    return;
                }
            }
        }
    });
    Ok(Flow {
        socket,
        last,
        replies,
    })
}

async fn write_frames<W: AsyncWrite + Unpin>(mut output: W, mut outbox: mpsc::Receiver<Vec<u8>>) {
    while let Some(frame) = outbox.recv().await {
        if output.write_all(&frame).await.is_err() || output.flush().await.is_err() {
            return;
        }
    }
}

/// Relays until `input` ends. Datagrams for a full table of flows are dropped, as a full
/// socket buffer would drop them.
pub async fn run<R, W>(mut input: R, output: W, target: Target, idle: Duration) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let target = target.addr();
    let clock = Arc::new(Clock(Instant::now()));
    let (outbox, frames) = mpsc::channel(OUTBOX);
    let writer = tokio::spawn(write_frames(output, frames));
    let mut flows: HashMap<u32, Flow> = HashMap::new();
    let mut sweep = tokio::time::interval(idle / 4);
    let mut payload = vec![0; MAX_DATAGRAM];
    let result = loop {
        let mut header = [0; UDP_HEADER_LEN];
        tokio::select! {
            read = input.read_exact(&mut header) => {
                if let Err(e) = read {
                    break if e.kind() == io::ErrorKind::UnexpectedEof { Ok(()) } else { Err(e) };
                }
            }
            _ = sweep.tick() => {
                let cutoff = clock.now().saturating_sub(idle.as_millis() as u64);
                flows.retain(|_, flow| flow.last.load(Ordering::Relaxed) >= cutoff);
                continue;
            }
        }
        let header = UdpHeader::decode(header).map_err(io::Error::other)?;
        let datagram = &mut payload[..usize::from(header.len)];
        input.read_exact(datagram).await?;
        if !flows.contains_key(&header.flow) {
            if flows.len() >= MAX_FLOWS {
                continue;
            }
            flows.insert(
                header.flow,
                open_flow(target, header.flow, &clock, &outbox).await?,
            );
        }
        let flow = &flows[&header.flow];
        flow.last.store(clock.now(), Ordering::Relaxed);
        let _ = flow.socket.send(datagram).await;
    };
    drop(flows);
    drop(outbox);
    let _ = writer.await;
    result
}

#[cfg(test)]
mod tests {
    use tokio::io::{DuplexStream, duplex};

    use super::*;

    /// Answers `<source port>|<payload>`, so a test sees which flow socket sent a datagram.
    async fn echo_server(addr: &str) -> (SocketAddr, JoinHandle<()>) {
        let socket = UdpSocket::bind(addr).await.unwrap();
        let local = socket.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0; 2048];
            loop {
                let (len, peer) = socket.recv_from(&mut buf).await.unwrap();
                let mut reply = format!("{}|", peer.port()).into_bytes();
                reply.extend_from_slice(&buf[..len]);
                socket.send_to(&reply, peer).await.unwrap();
            }
        });
        (local, task)
    }

    async fn read_frame(stream: &mut DuplexStream) -> (u32, String, String) {
        let mut header = [0; UDP_HEADER_LEN];
        stream.read_exact(&mut header).await.unwrap();
        let header = UdpHeader::decode(header).unwrap();
        let mut payload = vec![0; header.len.into()];
        stream.read_exact(&mut payload).await.unwrap();
        let text = String::from_utf8(payload).unwrap();
        let (port, body) = text.split_once('|').unwrap();
        (header.flow, port.to_owned(), body.to_owned())
    }

    async fn send(stream: &mut DuplexStream, flow: u32, payload: &[u8]) {
        stream
            .write_all(&encode_datagram(flow, payload).unwrap())
            .await
            .unwrap();
    }

    fn start(
        target: SocketAddr,
        idle: Duration,
    ) -> (DuplexStream, DuplexStream, JoinHandle<io::Result<()>>) {
        let (host_in, relay_in) = duplex(1 << 20);
        let (relay_out, host_out) = duplex(1 << 20);
        let target = Target::from_str(&target.to_string()).unwrap();
        let relay = tokio::spawn(run(relay_in, relay_out, target, idle));
        (host_in, host_out, relay)
    }

    #[test]
    fn only_loopback_targets_with_a_port_are_accepted() {
        assert!("127.0.0.1:53".parse::<Target>().is_ok());
        assert!("[::1]:53".parse::<Target>().is_ok());
        assert_eq!(
            "10.0.0.1:53".parse::<Target>(),
            Err(TargetError::NotLoopback("10.0.0.1".parse().unwrap())),
        );
        assert_eq!(
            "0.0.0.0:53".parse::<Target>(),
            Err(TargetError::NotLoopback("0.0.0.0".parse().unwrap())),
        );
        assert_eq!("127.0.0.1:0".parse::<Target>(), Err(TargetError::PortZero));
        assert!(matches!(
            "localhost:53".parse::<Target>(),
            Err(TargetError::Syntax(_)),
        ));
    }

    #[tokio::test]
    async fn each_flow_keeps_its_own_socket_on_both_families() {
        for addr in ["127.0.0.1:0", "[::1]:0"] {
            let (target, server) = echo_server(addr).await;
            let (mut host_in, mut host_out, relay) = start(target, FLOW_IDLE);
            send(&mut host_in, 1, b"a").await;
            let (flow, first_port, body) = read_frame(&mut host_out).await;
            assert_eq!((flow, body.as_str()), (1, "a"));
            send(&mut host_in, 2, b"b").await;
            send(&mut host_in, 1, b"c").await;
            let mut got = [
                read_frame(&mut host_out).await,
                read_frame(&mut host_out).await,
            ];
            got.sort();
            assert_eq!((got[0].0, got[0].2.as_str()), (1, "c"));
            assert_eq!(got[0].1, first_port);
            assert_eq!((got[1].0, got[1].2.as_str()), (2, "b"));
            assert_ne!(got[1].1, first_port);
            drop(host_in);
            relay.await.unwrap().unwrap();
            server.abort();
        }
    }

    #[tokio::test]
    async fn the_relay_ends_with_its_input_and_survives_a_missing_service() {
        let gone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = gone.local_addr().unwrap();
        drop(gone);
        let (mut host_in, _host_out, relay) = start(target, FLOW_IDLE);
        send(&mut host_in, 9, b"lost").await;
        send(&mut host_in, 9, b"lost").await;
        drop(host_in);
        relay.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_truncated_frame_is_an_error() {
        let (target, server) = echo_server("127.0.0.1:0").await;
        let (mut host_in, _host_out, relay) = start(target, FLOW_IDLE);
        host_in.write_all(&[0, 0, 0, 1, 0, 9, b'x']).await.unwrap();
        drop(host_in);
        assert!(relay.await.unwrap().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn an_idle_flow_is_closed_and_the_next_datagram_opens_a_new_one() {
        let (target, server) = echo_server("127.0.0.1:0").await;
        let (mut host_in, mut host_out, relay) = start(target, Duration::from_millis(200));
        send(&mut host_in, 3, b"x").await;
        let (_, before, _) = read_frame(&mut host_out).await;
        send(&mut host_in, 3, b"y").await;
        let (_, kept, _) = read_frame(&mut host_out).await;
        assert_eq!(kept, before);
        tokio::time::sleep(Duration::from_millis(600)).await;
        send(&mut host_in, 3, b"z").await;
        let (flow, after, body) = read_frame(&mut host_out).await;
        assert_eq!((flow, body.as_str()), (3, "z"));
        assert_ne!(after, before);
        drop(host_in);
        relay.await.unwrap().unwrap();
        server.abort();
    }
}
