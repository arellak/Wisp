//! What runs in the engine, read from dockerd for idle shutdown (#37).

use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tracing::{info, warn};
use wisp_engine::relay::http::{self, Framing, HttpError};
use wisp_platform::{EngineHost, engine::TransportError};

use crate::idle::ContainerSource;

const MAX_BODY: usize = 8 * 1024 * 1024;
const MEMO_FILE: &str = "engine.json";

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
struct Listed {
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

fn running(list: &[Listed]) -> Vec<RunningContainer> {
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

/// Asks dockerd directly over the engine transport, outside the relay, so these requests are
/// not counted as client activity.
pub struct DockerContainers<H> {
    engine: Arc<H>,
    restart_policies: Mutex<HashMap<String, bool>>,
    running: tokio::sync::watch::Sender<Vec<RunningContainer>>,
}

impl<H: EngineHost> DockerContainers<H> {
    pub fn new(engine: Arc<H>) -> Self {
        Self {
            engine,
            restart_policies: Mutex::default(),
            running: tokio::sync::watch::Sender::new(Vec::new()),
        }
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Vec<RunningContainer>> {
        self.running.subscribe()
    }

    async fn restarts(&self, id: &str) -> Result<bool, ContainerError> {
        let known = self
            .restart_policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .copied();
        if let Some(restarts) = known {
            return Ok(restarts);
        }
        let inspected: Inspected = self.get(&format!("/containers/{id}/json")).await?;
        let restarts = inspected.host_config.restart_policy.restarts();
        self.restart_policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned(), restarts);
        Ok(restarts)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ContainerError> {
        let transport = self.engine.transport().ok_or(ContainerError::NotRunning)?;
        let stream = transport.connect().await?;
        get_json(stream, path).await
    }
}

impl<H: EngineHost> ContainerSource for DockerContainers<H> {
    async fn active(&self) -> Result<ActiveContainers, ContainerError> {
        let listed = self.get::<Vec<Listed>>("/containers/json").await;
        if self.running.receiver_count() > 0 {
            let next = running(listed.as_deref().unwrap_or_default());
            self.running.send_replace(next);
        }
        let listed = listed?;
        let mut with_restart_policy = 0;
        for container in &listed {
            if self.restarts(&container.id).await? {
                with_restart_policy += 1;
            }
        }
        self.restart_policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|id, _| listed.iter().any(|c| c.id == *id));
        Ok(ActiveContainers {
            total: listed.len(),
            with_restart_policy,
        })
    }
}

/// One `GET` on its own connection.
pub async fn get_json<S, T>(stream: S, path: &str) -> Result<T, ContainerError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    T: DeserializeOwned,
{
    let mut stream = BufReader::new(stream);
    let request = format!("GET {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n");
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
            path: path.to_owned(),
            status: response.status,
        });
    }
    let body = match response.framing(false)? {
        Framing::UntilClose => {
            let mut body = Vec::new();
            (&mut stream)
                .take(MAX_BODY as u64 + 1)
                .read_to_end(&mut body)
                .await
                .map_err(HttpError::from)?;
            if body.len() > MAX_BODY {
                return Err(HttpError::BodyTooLarge { limit: MAX_BODY }.into());
            }
            body
        }
        framing => http::read_body(framing, &mut stream, MAX_BODY).await?,
    };
    serde_json::from_slice(&body).map_err(|source| ContainerError::Json {
        path: path.to_owned(),
        source,
    })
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
    use tokio::io::{AsyncWriteExt, duplex};

    use super::*;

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
            ["api", "db", "ffffffffffff"]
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
