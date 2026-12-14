//! What runs in the engine, read from dockerd for idle shutdown (#37).

use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tracing::{debug, info, warn};
use wisp_engine::relay::http::{self, Framing, HttpError};
use wisp_platform::{
    EngineHost,
    engine::{EngineStream, Transport, TransportError},
};

use crate::idle::ContainerSource;

const MAX_BODY: usize = 8 * 1024 * 1024;
const MEMO_FILE: &str = "engine.json";
/// `{"type":["container"],"event":["update"]}`, URL-encoded.
const UPDATE_FILTER: &str =
    "%7B%22type%22%3A%5B%22container%22%5D%2C%22event%22%3A%5B%22update%22%5D%7D";
/// Events are asked for up to this far behind the Windows clock, so a guest clock that runs a
/// little behind does not make dockerd hold the answer until it catches up.
const CLOCK_MARGIN_SECS: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ActiveContainers {
    /// Running, paused or restarting: `GET /containers/json` without `all`.
    pub total: usize,
    pub with_restart_policy: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum ContainerError {
    #[error("the engine is not running")]
    NotRunning,
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("the Docker API request failed: {0}")]
    Http(#[from] HttpError),
    #[error("dockerd answered {path} with status {status}")]
    Status { path: String, status: u16 },
    #[error("dockerd answered {path} with unexpected JSON: {source}")]
    Json {
        path: String,
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Deserialize)]
pub struct Listed {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Names", default)]
    names: Option<Vec<String>>,
    #[serde(rename = "State", default)]
    state: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct RunningContainer {
    pub name: String,
    pub id: String,
}

pub fn running(list: &[Listed]) -> Vec<RunningContainer> {
    let mut result: Vec<_> = list
        .iter()
        .filter(|c| {
            c.state == "running" && c.id.len() == 64 && c.id.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .map(|c| {
            let name = c
                .names
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|name| name.trim_start_matches('/'))
                .find(|name| {
                    !name.is_empty() && !name.contains('/') && !name.contains(char::is_control)
                })
                .unwrap_or(&c.id[..12]);
            RunningContainer {
                name: name.to_owned(),
                id: c.id.clone(),
            }
        })
        .collect();
    result.sort_unstable();
    result
}

#[derive(Deserialize)]
struct Inspected {
    #[serde(rename = "HostConfig")]
    host_config: HostConfig,
}

#[derive(Deserialize)]
struct HostConfig {
    #[serde(rename = "RestartPolicy", default)]
    restart_policy: RestartPolicy,
}

#[derive(Deserialize, Default)]
struct RestartPolicy {
    #[serde(rename = "Name", default)]
    name: String,
}

impl RestartPolicy {
    fn restarts(&self) -> bool {
        !matches!(self.name.as_str(), "" | "no")
    }
}

#[derive(Deserialize)]
struct DockerEvent {
    #[serde(rename = "Actor")]
    actor: Actor,
}

#[derive(Deserialize)]
struct Actor {
    #[serde(rename = "ID")]
    id: String,
}

/// The ids in a body of `GET /events`, one JSON object per event.
fn event_ids(body: &[u8], path: &str) -> Result<Vec<String>, ContainerError> {
    serde_json::Deserializer::from_slice(body)
        .into_iter::<DockerEvent>()
        .map(|event| {
            event
                .map(|event| event.actor.id)
                .map_err(|source| ContainerError::Json {
                    path: path.to_owned(),
                    source,
                })
        })
        .collect()
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Restart policies by container id, valid up to `checked`, the time in Unix seconds up to
/// which dockerd's `update` events have been read.
#[derive(Debug, Default)]
struct PolicyCache {
    known: HashMap<String, bool>,
    checked: Option<u64>,
}

/// Asks dockerd directly over the engine transport, outside the relay, so these requests are
/// not counted as client activity.
pub struct DockerContainers<H> {
    engine: Arc<H>,
    restart_policies: Mutex<PolicyCache>,
    pub running: tokio::sync::watch::Sender<Vec<RunningContainer>>,
    pub count: tokio::sync::watch::Sender<Option<usize>>,
    clock: fn() -> u64,
}

impl<H: EngineHost> DockerContainers<H> {
    pub fn new(engine: Arc<H>) -> Self {
        Self {
            engine,
            restart_policies: Mutex::default(),
            running: tokio::sync::watch::Sender::new(Vec::new()),
            count: tokio::sync::watch::Sender::new(None),
            clock: unix_secs,
        }
    }

    fn policies(&self) -> std::sync::MutexGuard<'_, PolicyCache> {
        self.restart_policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// `docker update --restart` changes a running container's policy, so the policies of
    /// containers with an `update` event since the last check are read again (GH-93).
    async fn forget_updated(&self, gets: &mut DockerGets) {
        let until = (self.clock)().saturating_sub(CLOCK_MARGIN_SECS);
        let Some(since) = self.policies().checked.replace(until) else {
            return;
        };
        if since >= until {
            self.policies().checked = Some(since);
            return;
        }
        let path = format!("/events?since={since}&until={until}&filters={UPDATE_FILTER}");
        match gets
            .body(&path)
            .await
            .and_then(|body| event_ids(&body, &path))
        {
            Ok(updated) => {
                let mut policies = self.policies();
                for id in updated {
                    policies.known.remove(&id);
                }
            }
            Err(e) => {
                debug!(error = %e, "cannot read dockerd's update events; reading every restart policy again");
                self.policies().known.clear();
            }
        }
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Vec<RunningContainer>> {
        self.running.subscribe()
    }

    async fn restarts(&self, gets: &mut DockerGets, id: &str) -> Result<bool, ContainerError> {
        if let Some(restarts) = self.policies().known.get(id).copied() {
            return Ok(restarts);
        }
        let inspected: Inspected = gets.json(&format!("/containers/{id}/json")).await?;
        let restarts = inspected.host_config.restart_policy.restarts();
        self.policies().known.insert(id.to_owned(), restarts);
        Ok(restarts)
    }

    fn publish(&self, listed: Option<&[Listed]>) {
        if self.count.receiver_count() > 0 {
            let _ = self.count.send(listed.map(<[Listed]>::len));
        }
        if self.running.receiver_count() > 0 {
            self.running
                .send_replace(running(listed.unwrap_or_default()));
        }
    }
}

impl<H: EngineHost> ContainerSource for DockerContainers<H> {
    async fn active(&self) -> Result<ActiveContainers, ContainerError> {
        let Some(transport) = self.engine.transport() else {
            self.publish(None);
            return Err(ContainerError::NotRunning);
        };
        let mut gets = DockerGets::new(transport);
        self.forget_updated(&mut gets).await;
        let listed = gets.json::<Vec<Listed>>("/containers/json").await;
        self.publish(listed.as_deref().ok());
        let listed = listed?;
        let mut with_restart_policy = 0;
        for container in &listed {
            if self.restarts(&mut gets, &container.id).await? {
                with_restart_policy += 1;
            }
        }
        self.policies()
            .known
            .retain(|id, _| listed.iter().any(|c| c.id == *id));
        Ok(ActiveContainers {
            total: listed.len(),
            with_restart_policy,
        })
    }
}

/// A streaming `GET` of dockerd's events, after its response head.
pub async fn open_events(
    transport: &dyn Transport,
    path: &str,
) -> Result<BufReader<EngineStream>, ContainerError> {
    events_on(transport.connect().await?, path).await
}

pub async fn events_on<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    path: &str,
) -> Result<BufReader<S>, ContainerError> {
    let mut stream = BufReader::new(stream);
    let request = format!("GET {path} HTTP/1.1\r\nHost: docker\r\n\r\n");
    stream
        .get_mut()
        .write_all(request.as_bytes())
        .await
        .map_err(HttpError::from)?;
    stream.get_mut().flush().await.map_err(HttpError::from)?;
    let head = http::read_head(&mut stream)
        .await?
        .ok_or(http::HttpError::UnexpectedEof)?;
    let response = http::parse_response(&head)?;
    if response.status != 200 {
        return Err(ContainerError::Status {
            path: "/events".to_owned(),
            status: response.status,
        });
    }
    Ok(stream)
}

/// One fresh list covers every event during the tray and UDP followers' settle
/// delay. Keep the deadline fixed so a busy Compose project cannot starve them.
pub async fn next_event<S: AsyncRead + Unpin>(events: &mut S) -> Result<(), ContainerError> {
    let mut buf = [0; 4096];
    if events.read(&mut buf).await.map_err(HttpError::from)? == 0 {
        return Err(HttpError::UnexpectedEof.into());
    }
    let settle = tokio::time::sleep(Duration::from_millis(250));
    tokio::pin!(settle);
    loop {
        tokio::select! {
            biased;
            () = &mut settle => return Ok(()),
            read = events.read(&mut buf) => {
                if read.map_err(HttpError::from)? == 0 {
                    return Ok(());
                }
            }
        }
    }
}

pub async fn get_json<S, T>(stream: S, path: &str) -> Result<T, ContainerError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    T: DeserializeOwned,
{
    let (body, _) = get_body(&mut BufReader::new(stream), path, false).await?;
    parse_json(&body, path)
}

/// One private HTTP/1.1 connection per event follower or container scan. The event
/// stream itself and client traffic never go over this connection.
pub struct DockerGets {
    transport: Arc<dyn Transport>,
    idle: Option<BufReader<EngineStream>>,
}

impl DockerGets {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self {
            transport,
            idle: None,
        }
    }

    pub async fn json<T: DeserializeOwned>(&mut self, path: &str) -> Result<T, ContainerError> {
        let body = self.body(path).await?;
        parse_json(&body, path)
    }

    async fn body(&mut self, path: &str) -> Result<Vec<u8>, ContainerError> {
        // Taking before awaiting makes cancellation discard a partially read response.
        if let Some(mut stream) = self.idle.take() {
            match get_body(&mut stream, path, true).await {
                Ok((body, reusable)) => {
                    self.idle = reusable.then_some(stream);
                    return Ok(body);
                }
                // dockerd can time out an idle connection. Retry a read-only GET once.
                Err(ContainerError::Http(HttpError::Io(_) | HttpError::UnexpectedEof)) => {}
                Err(e) => return Err(e),
            }
        }
        let mut stream = BufReader::new(self.transport.connect().await?);
        let (body, reusable) = get_body(&mut stream, path, true).await?;
        self.idle = reusable.then_some(stream);
        Ok(body)
    }
}

fn parse_json<T: DeserializeOwned>(body: &[u8], path: &str) -> Result<T, ContainerError> {
    serde_json::from_slice(body).map_err(|source| ContainerError::Json {
        path: path.to_owned(),
        source,
    })
}

async fn get_body<S>(
    stream: &mut BufReader<S>,
    path: &str,
    persistent: bool,
) -> Result<(Vec<u8>, bool), ContainerError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let connection = if persistent {
        ""
    } else {
        "Connection: close\r\n"
    };
    let request = format!("GET {path} HTTP/1.1\r\nHost: docker\r\n{connection}\r\n");
    stream
        .get_mut()
        .write_all(request.as_bytes())
        .await
        .map_err(HttpError::from)?;
    stream.get_mut().flush().await.map_err(HttpError::from)?;
    let head = http::read_head(stream)
        .await?
        .ok_or(HttpError::UnexpectedEof)?;
    let response = http::parse_response(&head)?;
    if response.status != 200 {
        return Err(ContainerError::Status {
            path: path.to_owned(),
            status: response.status,
        });
    }
    let framing = response.framing(false)?;
    let body = match framing {
        Framing::UntilClose => {
            let mut body = Vec::new();
            (&mut *stream)
                .take(MAX_BODY as u64 + 1)
                .read_to_end(&mut body)
                .await
                .map_err(HttpError::from)?;
            if body.len() > MAX_BODY {
                return Err(HttpError::BodyTooLarge { limit: MAX_BODY }.into());
            }
            body
        }
        framing => http::read_body(framing, stream, MAX_BODY).await?,
    };
    let reusable = persistent
        && framing != Framing::UntilClose
        && stream.buffer().is_empty()
        && head.starts_with(b"HTTP/1.1 ")
        && !response.headers.iter().any(|header| {
            header.name.eq_ignore_ascii_case("connection")
                && header
                    .value
                    .split(',')
                    .any(|value| value.trim().eq_ignore_ascii_case("close"))
        });
    Ok((body, reusable))
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Memo {
    restart_policy_containers: usize,
}

/// Remembers across wispd restarts whether containers with a restart policy were running, so
/// the engine can start at login to bring them back (`keep_running_with_restart_policies`).
#[derive(Debug)]
pub struct RestartMemo {
    path: PathBuf,
    last: Mutex<Option<usize>>,
}

impl RestartMemo {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            path: state_dir.join(MEMO_FILE),
            last: Mutex::new(None),
        }
    }

    pub fn restart_policy_containers(&self) -> usize {
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Memo>(&bytes).ok())
            .map_or(0, |memo| memo.restart_policy_containers)
    }

    pub fn record(&self, count: usize) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if *last == Some(count) {
            return;
        }
        match self.write(count) {
            Ok(()) => {
                if last.is_some() || count > 0 {
                    info!(count, "containers with a restart policy are running");
                }
                *last = Some(count);
            }
            Err(e) => warn!(error = %e, path = %self.path.display(), "cannot save the engine memo"),
        }
    }

    fn write(&self, count: usize) -> io::Result<()> {
        let json = serde_json::to_vec(&Memo {
            restart_policy_containers: count,
        })
        .map_err(io::Error::other)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::{
        io::{AsyncWriteExt, duplex},
        sync::watch,
    };
    use wisp_core::EngineState;
    use wisp_platform::{
        HostError,
        engine::{ConnectFuture, EngineStream, Transport, TransportKind},
    };

    use super::*;

    const ID: &str = "c0ffee";

    /// Answers `/containers/json`, `/containers/{id}/json` and `/events` like dockerd, and records
    /// the paths it was asked for.
    #[derive(Default)]
    struct FakeDockerd {
        connections: AtomicU64,
        keep_alive: bool,
        policy: Mutex<&'static str>,
        updated: Mutex<Vec<&'static str>>,
        paths: Mutex<Vec<String>>,
    }

    impl FakeDockerd {
        fn answer(&self, path: &str) -> String {
            self.paths.lock().unwrap().push(path.to_owned());
            if path.starts_with("/events?") {
                return self
                    .updated
                    .lock()
                    .unwrap()
                    .drain(..)
                    .map(|id| {
                        format!(
                            r#"{{"Type":"container","Action":"update","Actor":{{"ID":"{id}"}}}}"#,
                        ) + "\n"
                    })
                    .collect();
            }
            if path == "/containers/json" {
                return format!(r#"[{{"Id":"{ID}"}}]"#);
            }
            format!(
                r#"{{"HostConfig":{{"RestartPolicy":{{"Name":"{}"}}}}}}"#,
                self.policy.lock().unwrap(),
            )
        }

        fn inspections(&self) -> usize {
            self.paths
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.starts_with("/containers/c0ffee/json"))
                .count()
        }
    }

    struct FakeTransport(Arc<FakeDockerd>);

    impl Transport for FakeTransport {
        fn kind(&self) -> TransportKind {
            TransportKind::StdioMux
        }

        fn connect(&self) -> ConnectFuture<'_> {
            let dockerd = self.0.clone();
            Box::pin(async move {
                dockerd.connections.fetch_add(1, Ordering::Relaxed);
                let (ours, theirs) = duplex(1 << 16);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(theirs);
                    while let Some(head) = http::read_head(&mut reader).await.unwrap() {
                        let request = http::parse_request(&head).unwrap();
                        let body = dockerd.answer(&request.target);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len(),
                        );
                        reader
                            .get_mut()
                            .write_all(response.as_bytes())
                            .await
                            .unwrap();
                        if !dockerd.keep_alive
                            || request.headers.iter().any(|header| {
                                header.name.eq_ignore_ascii_case("Connection")
                                    && header.value.eq_ignore_ascii_case("close")
                            })
                        {
                            break;
                        }
                    }
                });
                Ok(Box::new(ours) as EngineStream)
            })
        }
    }

    struct FakeEngine {
        state: watch::Sender<EngineState>,
        dockerd: Arc<FakeDockerd>,
    }

    impl EngineHost for FakeEngine {
        fn state(&self) -> EngineState {
            self.state.borrow().clone()
        }

        fn subscribe(&self) -> watch::Receiver<EngineState> {
            self.state.subscribe()
        }

        async fn refresh(&self) -> EngineState {
            self.state()
        }

        async fn start(&self) -> Result<(), HostError> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), HostError> {
            Ok(())
        }

        fn transport(&self) -> Option<Arc<dyn Transport>> {
            Some(Arc::new(FakeTransport(self.dockerd.clone())))
        }
    }

    static NOW: AtomicU64 = AtomicU64::new(1_000);

    #[tokio::test]
    async fn a_container_scan_reuses_the_list_connection_for_inspections() {
        for keep_alive in [true, false] {
            let dockerd = Arc::new(FakeDockerd {
                keep_alive,
                ..Default::default()
            });
            let engine = Arc::new(FakeEngine {
                state: watch::Sender::new(EngineState::Running),
                dockerd: dockerd.clone(),
            });
            let containers = DockerContainers::new(engine);
            assert_eq!(containers.active().await.unwrap().total, 1);
            assert_eq!(dockerd.inspections(), 1);
            assert_eq!(
                dockerd.connections.load(Ordering::Relaxed),
                if keep_alive { 1 } else { 2 },
            );
        }
    }

    fn fake_clock() -> u64 {
        NOW.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn an_updated_restart_policy_is_read_again() {
        let dockerd = Arc::new(FakeDockerd::default());
        *dockerd.policy.lock().unwrap() = "no";
        let engine = Arc::new(FakeEngine {
            state: watch::Sender::new(EngineState::Running),
            dockerd: dockerd.clone(),
        });
        let containers = DockerContainers {
            clock: fake_clock,
            ..DockerContainers::new(engine)
        };
        assert_eq!(containers.active().await.unwrap().with_restart_policy, 0);
        NOW.fetch_add(30, Ordering::SeqCst);
        assert_eq!(containers.active().await.unwrap().with_restart_policy, 0);
        assert_eq!(dockerd.inspections(), 1, "the policy is cached");

        *dockerd.policy.lock().unwrap() = "always";
        dockerd.updated.lock().unwrap().push(ID);
        NOW.fetch_add(30, Ordering::SeqCst);
        assert_eq!(
            containers.active().await.unwrap().with_restart_policy,
            1,
            "docker update --restart always is seen",
        );
        assert_eq!(dockerd.inspections(), 2);
        let events: Vec<String> = dockerd
            .paths
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with("/events"))
            .cloned()
            .collect();
        assert_eq!(
            events,
            [
                format!("/events?since=999&until=1029&filters={UPDATE_FILTER}"),
                format!("/events?since=1029&until=1059&filters={UPDATE_FILTER}"),
            ],
            "consecutive windows without gaps",
        );
    }

    #[test]
    fn update_events_are_read_one_object_after_the_other() {
        let body = b"{\"Type\":\"container\",\"Action\":\"update\",\"Actor\":{\"ID\":\"a\",\"Attributes\":{}}}\n{\"Actor\":{\"ID\":\"b\"}}\n";
        assert_eq!(event_ids(body, "/events").unwrap(), ["a", "b"]);
        assert!(event_ids(b"", "/events").unwrap().is_empty());
        assert!(event_ids(b"{", "/events").is_err());
    }

    async fn answer(response: &'static [u8]) -> Result<serde_json::Value, ContainerError> {
        let (client, mut dockerd) = duplex(1 << 16);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(&mut dockerd);
            let head = http::read_head(&mut reader).await.unwrap().unwrap();
            drop(reader);
            dockerd.write_all(response).await.unwrap();
            dockerd.shutdown().await.unwrap();
            head
        });
        let result = get_json(client, "/containers/json").await;
        let head = server.await.unwrap();
        assert!(head.starts_with(b"GET /containers/json HTTP/1.1\r\n"));
        result
    }

    #[tokio::test]
    async fn only_complete_persistent_responses_can_be_reused() {
        for (response, reusable) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]", true),
            (
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[]\r\n0\r\nFoo: x\r\n\r\n",
                true,
            ),
            (
                "HTTP/1.1 200 OK\r\nConnection: keep-alive, Close\r\nContent-Length: 2\r\n\r\n[]",
                false,
            ),
            ("HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n[]", false),
            ("HTTP/1.1 200 OK\r\n\r\n[]", false),
            ("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]extra", false),
        ] {
            let (client, mut server) = duplex(1024);
            server.write_all(response.as_bytes()).await.unwrap();
            server.shutdown().await.unwrap();
            let (body, reuse) = get_body(&mut BufReader::new(client), "/containers/json", true)
                .await
                .unwrap();
            assert_eq!(body, b"[]");
            assert_eq!(reuse, reusable, "{response:?}");
        }
    }

    #[tokio::test]
    async fn an_error_status_on_a_reused_socket_is_never_retried() {
        let dockerd = Arc::new(FakeDockerd::default());
        let mut gets = DockerGets::new(Arc::new(FakeTransport(dockerd.clone())));
        let (client, mut server) = duplex(1024);
        gets.idle = Some(BufReader::new(Box::new(client)));
        server
            .write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        assert!(matches!(
            gets.body("/containers/json").await,
            Err(ContainerError::Status { status: 503, .. }),
        ));
        assert!(gets.idle.is_none());
        assert_eq!(dockerd.connections.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn reads_length_chunked_and_close_delimited_bodies() {
        let length = answer(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n[{\"Id\":\"a\"}]")
            .await
            .unwrap();
        assert_eq!(length[0]["Id"], "a");
        let chunked =
            answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n[]\r\n0\r\n\r\n")
                .await
                .unwrap();
        assert_eq!(chunked, serde_json::json!([]));
        let until_close = answer(b"HTTP/1.1 200 OK\r\n\r\n[1]").await.unwrap();
        assert_eq!(until_close, serde_json::json!([1]));
    }

    #[tokio::test]
    async fn errors_keep_the_status() {
        let err = answer(b"HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap_err();
        assert!(matches!(err, ContainerError::Status { status: 500, .. }));
    }

    #[test]
    fn tray_only_lists_running_containers_with_full_ids() {
        let list: Vec<Listed> = serde_json::from_value(serde_json::json!([
            {"Id": "a".repeat(64), "Names": ["/db"], "State": "running"},
            {"Id": "b".repeat(64), "Names": ["/a"], "State": "paused"},
            {"Id": "c".repeat(64), "Names": ["/db/link", "/api"], "State": "running"},
            {"Id": "--help", "State": "running"},
            {"Id": "f".repeat(64), "State": "running", "Names": null},
        ]))
        .unwrap();
        let items = running(&list);
        assert_eq!(
            items.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["api", "db", "ffffffffffff"],
        );
        assert_eq!(items[0].id, "c".repeat(64));
    }

    #[test]
    fn restart_policies() {
        for (name, restarts) in [
            ("", false),
            ("no", false),
            ("always", true),
            ("unless-stopped", true),
            ("on-failure", true),
        ] {
            let policy = RestartPolicy {
                name: name.to_owned(),
            };
            assert_eq!(policy.restarts(), restarts, "{name}");
        }
    }

    #[test]
    fn the_memo_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let memo = RestartMemo::new(dir.path().to_owned());
        assert_eq!(memo.restart_policy_containers(), 0);
        memo.record(2);
        assert_eq!(
            RestartMemo::new(dir.path().to_owned()).restart_policy_containers(),
            2,
        );
        memo.record(0);
        assert_eq!(memo.restart_policy_containers(), 0);
    }
}
