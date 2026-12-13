//! Published UDP ports on Windows loopback (GH-275). WSL's NAT mode forwards only TCP from
//! Windows `localhost`, so wispd binds each published UDP port on `127.0.0.1` or `[::1]` and
//! carries the datagrams through `wisp-agent udp-relay` to the same port on the VM's loopback.
mod forward;
mod ports;

use std::{
    collections::{BTreeSet, HashMap},
    io,
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::UdpSocket,
    sync::watch,
    task::JoinHandle,
};
use tracing::{debug, info, warn};
use wisp_core::{Config, EngineState};
use wisp_engine::relay::{
    Activity,
    http::{self, HttpError},
};
use wisp_platform::{
    EngineHost,
    wsl::{DistroName, cli},
};

use crate::containers::{ContainerError, get_json};
use forward::{RelayIo, Spawner};
use ports::{Listed, published};

/// `{"type":["container"],"event":["start","die"]}`, URL-encoded.
const EVENTS: &str = "/events?filters=%7B%22type%22%3A%5B%22container%22%5D%2C%22event%22%3A%5B%22start%22%2C%22die%22%5D%7D";
const RELAY_IDLE: Duration = Duration::from_secs(120);
const RETRY: Duration = Duration::from_secs(2);
/// Containers often start in groups, as with Compose.
const SETTLE: Duration = Duration::from_millis(250);

struct Wsl(DistroName);

impl Spawner for Wsl {
    fn spawn(&self, target: SocketAddr) -> io::Result<RelayIo> {
        let (input, output, guard) = cli::udp_relay(&self.0, target)?.into_parts();
        Ok(RelayIo {
            input: Box::new(input),
            output: Box::new(output),
            guard,
        })
    }
}

struct AbortOnDrop(JoinHandle<io::Result<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Ports {
    spawner: Arc<dyn Spawner>,
    activity: Arc<Activity>,
    idle: Duration,
    serving: HashMap<SocketAddr, AbortOnDrop>,
    refused: BTreeSet<SocketAddr>,
}

impl Ports {
    fn new(spawner: Arc<dyn Spawner>, activity: Arc<Activity>, idle: Duration) -> Self {
        Self {
            spawner,
            activity,
            idle,
            serving: HashMap::new(),
            refused: BTreeSet::new(),
        }
    }

    async fn reconcile(&mut self, wanted: &BTreeSet<SocketAddr>) {
        self.serving
            .retain(|addr, task| wanted.contains(addr) && !task.0.is_finished());
        self.refused.retain(|addr| wanted.contains(addr));
        for &addr in wanted {
            if self.serving.contains_key(&addr) {
                continue;
            }
            match UdpSocket::bind(addr).await {
                Ok(listener) => {
                    info!(%addr, "forwarding a published UDP port");
                    self.refused.remove(&addr);
                    let task = tokio::spawn(forward::serve(
                        listener,
                        self.spawner.clone(),
                        self.activity.clone(),
                        self.idle,
                    ));
                    self.serving.insert(addr, AbortOnDrop(task));
                }
                Err(error) => {
                    if self.refused.insert(addr) {
                        warn!(%addr, %error, "cannot forward a published UDP port; another program on Windows uses it");
                    }
                }
            }
        }
    }
}

/// Sends `GET` for the event stream and returns once dockerd has answered its head.
async fn open_events<S>(stream: S) -> Result<BufReader<S>, ContainerError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stream = BufReader::new(stream);
    let request = format!("GET {EVENTS} HTTP/1.1\r\nHost: docker\r\n\r\n");
    stream
        .get_mut()
        .write_all(request.as_bytes())
        .await
        .map_err(HttpError::from)?;
    stream.get_mut().flush().await.map_err(HttpError::from)?;
    let head = http::read_head(&mut stream)
        .await?
        .ok_or(HttpError::UnexpectedEof)?;
    let response = http::parse_response(&head)?;
    if response.status != 200 {
        return Err(ContainerError::Status {
            path: EVENTS.to_owned(),
            status: response.status,
        });
    }
    Ok(stream)
}

/// Any bytes on the stream mean a container started or stopped.
async fn next_event<S: AsyncRead + Unpin>(events: &mut S) -> Result<(), ContainerError> {
    let mut buf = [0; 4096];
    match events.read(&mut buf).await.map_err(HttpError::from)? {
        0 => Err(HttpError::UnexpectedEof.into()),
        _ => Ok(()),
    }
}

async fn sync<H: EngineHost>(engine: &H, ports: &mut Ports) -> Result<(), ContainerError> {
    let transport = engine.transport().ok_or(ContainerError::NotRunning)?;
    let mut events = open_events(transport.connect().await?).await?;
    loop {
        let list: Vec<Listed> = get_json(transport.connect().await?, "/containers/json").await?;
        ports.reconcile(&published(&list)).await;
        next_event(&mut events).await?;
        tokio::time::sleep(SETTLE).await;
    }
}

async fn follow<H: EngineHost>(engine: Arc<H>, mut ports: Ports) {
    loop {
        if let Err(error) = sync(engine.as_ref(), &mut ports).await {
            debug!(%error, "following published UDP ports again");
        }
        tokio::time::sleep(RETRY).await;
    }
}

pub async fn run<H: EngineHost>(
    engine: Arc<H>,
    distro: DistroName,
    mut config: watch::Receiver<Config>,
    activity: Arc<Activity>,
) {
    let mut states = engine.subscribe();
    let spawner: Arc<dyn Spawner> = Arc::new(Wsl(distro));
    loop {
        let running = *states.borrow_and_update() == EngineState::Running;
        let enabled = config.borrow_and_update().docker.forward_udp;
        let follower = (running && enabled).then(|| {
            let ports = Ports::new(spawner.clone(), activity.clone(), RELAY_IDLE);
            tokio::spawn(follow(engine.clone(), ports))
        });
        let closed = tokio::select! {
            result = states.changed() => result.is_err(),
            result = config.wait_for(|c| c.docker.forward_udp != enabled) => result.is_err(),
        };
        if let Some(follower) = follower {
            follower.abort();
        }
        if closed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::duplex;

    use super::*;

    #[derive(Default)]
    struct Unused(AtomicUsize);

    impl Spawner for Unused {
        fn spawn(&self, _: SocketAddr) -> io::Result<RelayIo> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("not in this test"))
        }
    }

    fn free_port() -> SocketAddr {
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    #[tokio::test]
    async fn ports_follow_the_published_set_and_a_taken_port_is_skipped() {
        let mut ports = Ports::new(Arc::new(Unused::default()), Arc::default(), RELAY_IDLE);
        let free = free_port();
        let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let taken_addr = taken.local_addr().unwrap();
        ports.reconcile(&BTreeSet::from([free, taken_addr])).await;
        assert!(ports.serving.contains_key(&free));
        assert!(!ports.serving.contains_key(&taken_addr));
        assert!(ports.refused.contains(&taken_addr));
        assert!(std::net::UdpSocket::bind(free).is_err());

        drop(taken);
        ports.reconcile(&BTreeSet::from([taken_addr])).await;
        assert!(!ports.serving.contains_key(&free));
        assert!(ports.serving.contains_key(&taken_addr));
        assert!(ports.refused.is_empty());
        tokio::task::yield_now().await;
        assert!(std::net::UdpSocket::bind(free).is_ok());
    }

    #[tokio::test]
    async fn the_event_stream_wakes_on_any_event_and_fails_when_it_ends() {
        let (client, mut server) = duplex(4096);
        let dockerd = tokio::spawn(async move {
            let mut request = vec![0; 4096];
            let len = server.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..len]).into_owned();
            server
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            server.write_all(b"5\r\n{...}\r\n").await.unwrap();
            request
        });
        let mut events = open_events(client).await.unwrap();
        let request = dockerd.await.unwrap();
        assert!(request.starts_with(&format!("GET {EVENTS} HTTP/1.1\r\n")));
        next_event(&mut events).await.unwrap();
        assert!(next_event(&mut events).await.is_err());
    }

    #[tokio::test]
    async fn an_error_status_is_reported() {
        let (client, mut server) = duplex(4096);
        tokio::spawn(async move {
            let mut request = [0; 4096];
            let _ = server.read(&mut request).await;
            server
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        assert!(matches!(
            open_events(client).await,
            Err(ContainerError::Status { status: 500, .. }),
        ));
    }
}
