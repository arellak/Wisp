use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UdpSocket,
    task::JoinHandle,
    time::Instant,
};
use tracing::{debug, warn};
use wisp_agent_proto::{MAX_DATAGRAM, UDP_HEADER_LEN, UdpHeader, encode_datagram};
use wisp_engine::relay::{Activity, RequestKind, Tracked};

pub(super) const MAX_FLOWS: usize = 256;

/// One `wisp-agent udp-relay` for one target. Dropping `guard` ends it.
pub(super) struct RelayIo {
    pub input: Box<dyn AsyncWrite + Unpin + Send>,
    pub output: Box<dyn AsyncRead + Unpin + Send>,
    pub guard: Box<dyn Send>,
}

pub(super) trait Spawner: Send + Sync + 'static {
    fn spawn(&self, target: SocketAddr) -> io::Result<RelayIo>;
}

struct Flows {
    ids: HashMap<SocketAddr, (u32, Instant)>,
    clients: HashMap<u32, SocketAddr>,
    next: u32,
    last: Instant,
}

impl Flows {
    fn new() -> Self {
        Self {
            ids: HashMap::new(),
            clients: HashMap::new(),
            next: 0,
            last: Instant::now(),
        }
    }

    fn outbound(&mut self, client: SocketAddr) -> Option<u32> {
        let now = Instant::now();
        self.last = now;
        if let Some((id, seen)) = self.ids.get_mut(&client) {
            *seen = now;
            return Some(*id);
        }
        if self.ids.len() >= MAX_FLOWS {
            return None;
        }
        let id = self.next;
        self.next = self.next.wrapping_add(1);
        self.ids.insert(client, (id, now));
        self.clients.insert(id, client);
        Some(id)
    }

    fn inbound(&mut self, id: u32) -> Option<SocketAddr> {
        let client = *self.clients.get(&id)?;
        let now = Instant::now();
        self.last = now;
        if let Some((_, seen)) = self.ids.get_mut(&client) {
            *seen = now;
        }
        Some(client)
    }

    fn expire(&mut self, idle: Duration) {
        let clients = &mut self.clients;
        self.ids.retain(|_, (id, seen)| {
            let keep = seen.elapsed() < idle;
            if !keep {
                clients.remove(id);
            }
            keep
        });
    }

    fn clear(&mut self) {
        self.ids.clear();
        self.clients.clear();
    }
}

struct Shared(Mutex<Flows>);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Flows> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Active {
    input: Box<dyn AsyncWrite + Unpin + Send>,
    replies: JoinHandle<()>,
    _guard: Box<dyn Send>,
    _usage: Tracked,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.replies.abort();
    }
}

async fn replies(
    mut output: Box<dyn AsyncRead + Unpin + Send>,
    listener: Arc<UdpSocket>,
    flows: Arc<Shared>,
) {
    let mut payload = vec![0; MAX_DATAGRAM];
    loop {
        let mut header = [0; UDP_HEADER_LEN];
        if output.read_exact(&mut header).await.is_err() {
            return;
        }
        let Ok(header) = UdpHeader::decode(header) else {
            return;
        };
        let datagram = &mut payload[..usize::from(header.len)];
        if output.read_exact(datagram).await.is_err() {
            return;
        }
        let client = flows.lock().inbound(header.flow);
        if let Some(client) = client {
            let _ = listener.send_to(datagram, client).await;
        }
    }
}

/// Windows reports an ICMP unreachable for an earlier reply as a reset on the next receive.
fn is_reset(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused,
    )
}

/// Serves one Windows loopback port. The relay starts with the first datagram and ends after
/// `idle` without traffic; while it runs, the engine counts as in use.
pub(super) async fn serve(
    listener: UdpSocket,
    spawner: Arc<dyn Spawner>,
    activity: Arc<Activity>,
    idle: Duration,
) -> io::Result<()> {
    let target = listener.local_addr()?;
    let listener = Arc::new(listener);
    let flows = Arc::new(Shared(Mutex::new(Flows::new())));
    let mut active: Option<Active> = None;
    let mut warned = false;
    let mut sweep = tokio::time::interval(idle / 4);
    let mut buf = vec![0; MAX_DATAGRAM];
    loop {
        let (len, client) = tokio::select! {
            received = listener.recv_from(&mut buf) => match received {
                Ok(received) => received,
                Err(e) if is_reset(&e) => continue,
                Err(e) => return Err(e),
            },
            _ = sweep.tick() => {
                let mut flows = flows.lock();
                flows.expire(idle);
                if active.is_some() && flows.last.elapsed() >= idle {
                    debug!(%target, "UDP relay idle, stopping it");
                    active = None;
                    flows.clear();
                }
                continue;
            }
        };
        if active.as_ref().is_some_and(|a| a.replies.is_finished()) {
            active = None;
            flows.lock().clear();
        }
        if active.is_none() {
            let usage = activity.enter(RequestKind::Usage).await;
            match spawner.spawn(target) {
                Ok(io) => {
                    debug!(%target, "UDP relay started");
                    active = Some(Active {
                        input: io.input,
                        replies: tokio::spawn(replies(io.output, listener.clone(), flows.clone())),
                        _guard: io.guard,
                        _usage: usage,
                    });
                }
                Err(error) => {
                    if !warned {
                        warn!(%target, %error, "cannot start the UDP relay in the engine");
                        warned = true;
                    }
                    continue;
                }
            }
        }
        let Some(id) = flows.lock().outbound(client) else {
            continue;
        };
        let Ok(frame) = encode_datagram(id, &buf[..len]) else {
            continue;
        };
        let relay = active.as_mut().expect("started above");
        if relay.input.write_all(&frame).await.is_err() || relay.input.flush().await.is_err() {
            active = None;
            flows.lock().clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::duplex;

    use super::*;

    /// Stands in for `wisp-agent udp-relay`: answers each frame on its flow with
    /// `<spawn number>|<payload>`.
    #[derive(Default)]
    struct Fake {
        spawned: AtomicUsize,
        fail: bool,
    }

    impl Spawner for Fake {
        fn spawn(&self, _: SocketAddr) -> io::Result<RelayIo> {
            if self.fail {
                return Err(io::Error::other("no relay"));
            }
            let number = self.spawned.fetch_add(1, Ordering::SeqCst) + 1;
            let (input, mut relay_in) = duplex(1 << 20);
            let (mut relay_out, output) = duplex(1 << 20);
            let task = tokio::spawn(async move {
                loop {
                    let mut header = [0; UDP_HEADER_LEN];
                    if relay_in.read_exact(&mut header).await.is_err() {
                        return;
                    }
                    let header = UdpHeader::decode(header).unwrap();
                    let mut payload = vec![0; header.len.into()];
                    relay_in.read_exact(&mut payload).await.unwrap();
                    let mut reply = format!("{number}|").into_bytes();
                    reply.extend_from_slice(&payload);
                    let frame = encode_datagram(header.flow, &reply).unwrap();
                    if relay_out.write_all(&frame).await.is_err() {
                        return;
                    }
                }
            });
            Ok(RelayIo {
                input: Box::new(input),
                output: Box::new(output),
                guard: Box::new(AbortOnDrop(task)),
            })
        }
    }

    struct AbortOnDrop(JoinHandle<()>);

    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    async fn start(
        spawner: Arc<Fake>,
        activity: Arc<Activity>,
        idle: Duration,
    ) -> (SocketAddr, JoinHandle<io::Result<()>>) {
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(serve(listener, spawner, activity, idle));
        (addr, task)
    }

    async fn ask(client: &UdpSocket, server: SocketAddr, text: &str) -> String {
        client.send_to(text.as_bytes(), server).await.unwrap();
        let mut buf = [0; 256];
        let len = tokio::time::timeout(Duration::from_secs(5), client.recv(&mut buf))
            .await
            .expect("a reply")
            .unwrap();
        String::from_utf8(buf[..len].to_vec()).unwrap()
    }

    #[tokio::test]
    async fn replies_go_back_to_the_client_that_asked() {
        let fake = Arc::new(Fake::default());
        let (server, task) = start(fake.clone(), Arc::default(), Duration::from_secs(60)).await;
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(ask(&a, server, "from a").await, "1|from a");
        assert_eq!(ask(&b, server, "from b").await, "1|from b");
        assert_eq!(ask(&a, server, "again").await, "1|again");
        assert_eq!(fake.spawned.load(Ordering::SeqCst), 1);
        task.abort();
    }

    #[tokio::test]
    async fn the_relay_starts_on_demand_and_stops_when_idle() {
        let fake = Arc::new(Fake::default());
        let activity = Arc::new(Activity::default());
        let (server, task) =
            start(fake.clone(), activity.clone(), Duration::from_millis(200)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(fake.spawned.load(Ordering::SeqCst), 0);
        assert_eq!(activity.usage().requests, 0);
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(ask(&client, server, "x").await, "1|x");
        assert_eq!(activity.usage().requests, 1);
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(activity.usage().requests, 0);
        assert_eq!(ask(&client, server, "y").await, "2|y");
        assert_eq!(fake.spawned.load(Ordering::SeqCst), 2);
        task.abort();
    }

    #[tokio::test]
    async fn a_relay_that_cannot_start_drops_the_datagram_and_keeps_serving() {
        let fake = Arc::new(Fake {
            fail: true,
            ..Fake::default()
        });
        let activity = Arc::new(Activity::default());
        let (server, task) = start(fake, activity.clone(), Duration::from_secs(60)).await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"x", server).await.unwrap();
        client.send_to(b"y", server).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished());
        assert_eq!(activity.usage().requests, 0);
        task.abort();
    }

    #[test]
    fn flows_are_capped_and_expire() {
        let mut flows = Flows::new();
        for port in 0..MAX_FLOWS as u16 {
            assert!(
                flows
                    .outbound(SocketAddr::from(([127, 0, 0, 1], 1000 + port)))
                    .is_some(),
            );
        }
        let extra = SocketAddr::from(([127, 0, 0, 1], 9));
        assert_eq!(flows.outbound(extra), None);
        let known = SocketAddr::from(([127, 0, 0, 1], 1000));
        assert_eq!(flows.inbound(0), Some(known));
        flows.expire(Duration::ZERO);
        assert_eq!(flows.inbound(0), None);
        assert!(flows.outbound(extra).is_some());
    }
}
