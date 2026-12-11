//! Just enough of the Docker Engine API over the Wisp pipe for `doctor` and `disk compact`.
//! Callers only query a running engine: with `engine.lazy_start`, a request to a stopped engine
//! would start it.

use std::{io, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    time::timeout,
};
use wisp_engine::relay::http::{self, Framing, HttpError, ResponseHead};

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum DockerApiError {
    #[error("cannot open \\\\.\\pipe\\{pipe}: {source}")]
    Open {
        pipe: String,
        #[source]
        source: io::Error,
    },
    #[error("the Docker API did not answer within {}s", REQUEST_TIMEOUT.as_secs())]
    Timeout,
    #[error("the Docker API answered `{path}` with HTTP {status}: {body}")]
    Status {
        path: String,
        status: u16,
        body: String,
    },
    #[error("invalid Docker API response: {0}")]
    Http(#[from] HttpError),
    #[error("the connection closed before a response arrived")]
    NoResponse,
    #[error("invalid Docker API JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub head: ResponseHead,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ping {
    pub api_version: Option<String>,
    pub os_type: Option<String>,
}

/// An entry of `GET /containers/json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ContainerSummary {
    #[serde(rename = "Names", default)]
    pub names: Vec<String>,
    #[serde(rename = "Image", default)]
    pub image: String,
}

impl ContainerSummary {
    pub fn name(&self) -> &str {
        self.names
            .first()
            .map_or("", |name| name.trim_start_matches('/'))
    }
}

pub async fn get<S>(stream: S, path: &str) -> Result<Response, DockerApiError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    timeout(REQUEST_TIMEOUT, exchange(stream, path))
        .await
        .map_err(|_| DockerApiError::Timeout)?
}

async fn exchange<S>(stream: S, path: &str) -> Result<Response, DockerApiError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stream = BufReader::new(stream);
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: docker\r\nUser-Agent: wisp-cli/{}\r\nConnection: close\r\n\r\n",
        wisp_core::VERSION,
    );
    stream
        .get_mut()
        .write_all(request.as_bytes())
        .await
        .map_err(HttpError::from)?;
    let head = loop {
        let raw = http::read_head(&mut stream)
            .await?
            .ok_or(DockerApiError::NoResponse)?;
        let head = http::parse_response(&raw)?;
        if !head.is_interim() {
            break head;
        }
    };
    let body = match head.framing(false)? {
        Framing::UntilClose => {
            let mut body = Vec::new();
            (&mut stream)
                .take(MAX_BODY as u64)
                .read_to_end(&mut body)
                .await
                .map_err(HttpError::from)?;
            body
        }
        framing => http::read_body(framing, &mut stream, MAX_BODY).await?,
    };
    let response = Response { head, body };
    if !(200..300).contains(&response.head.status) {
        return Err(DockerApiError::Status {
            path: path.to_owned(),
            status: response.head.status,
            body: String::from_utf8_lossy(&response.body).trim().to_owned(),
        });
    }
    Ok(response)
}

pub async fn ping_over<S>(stream: S) -> Result<Ping, DockerApiError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let response = get(stream, "/_ping").await?;
    Ok(Ping {
        api_version: response.header("Api-Version").map(str::to_owned),
        os_type: response.header("OSType").map(str::to_owned),
    })
}

pub async fn running_containers_over<S>(stream: S) -> Result<Vec<ContainerSummary>, DockerApiError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let response = get(stream, "/containers/json").await?;
    Ok(serde_json::from_slice(&response.body)?)
}

#[cfg(windows)]
pub async fn open(
    pipe: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, DockerApiError> {
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    let address = format!(r"\\.\pipe\{pipe}");
    let open_error = |source| DockerApiError::Open {
        pipe: pipe.to_owned(),
        source,
    };
    let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
    loop {
        match ClientOptions::new().open(&address) {
            Ok(client) => return Ok(client),
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(open_error(e)),
        }
    }
}

#[cfg(not(windows))]
pub async fn open(pipe: &str) -> Result<tokio::io::DuplexStream, DockerApiError> {
    Err(DockerApiError::Open {
        pipe: pipe.to_owned(),
        source: io::Error::new(
            io::ErrorKind::Unsupported,
            "the Docker API pipe only exists on Windows",
        ),
    })
}

pub async fn ping(pipe: &str) -> Result<Ping, DockerApiError> {
    ping_over(open(pipe).await?).await
}

pub async fn running_containers(pipe: &str) -> Result<Vec<ContainerSummary>, DockerApiError> {
    running_containers_over(open(pipe).await?).await
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, duplex};

    use super::*;

    async fn serve(response: &'static [u8]) -> tokio::io::DuplexStream {
        let (client, server) = duplex(64 * 1024);
        tokio::spawn(async move {
            let mut server = BufReader::new(server);
            let mut line = String::new();
            loop {
                line.clear();
                server.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            server.get_mut().write_all(response).await.unwrap();
        });
        client
    }

    #[tokio::test]
    async fn ping_reads_the_api_version_header() {
        let stream = serve(
            b"HTTP/1.1 200 OK\r\nApi-Version: 1.52\r\nOstype: linux\r\nContent-Length: 2\r\n\r\nOK",
        )
        .await;
        assert_eq!(
            ping_over(stream).await.unwrap(),
            Ping {
                api_version: Some("1.52".to_owned()),
                os_type: Some("linux".to_owned()),
            },
        );
    }

    #[tokio::test]
    async fn get_decodes_a_chunked_body() {
        let stream = serve(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n\
              1c\r\n{\"Version\":\"29.1.3\",\"ApiVers\r\n\
              3e\r\nion\":\"1.52\",\"Os\":\"linux\",\"Arch\":\"amd64\",\"KernelVersion\":\"6.6\"}\r\n\
              0\r\n\r\n",
        )
        .await;
        let response = get(stream, "/version").await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["ApiVersion"], "1.52");
        assert_eq!(body["KernelVersion"], "6.6");
    }

    #[tokio::test]
    async fn an_error_status_keeps_the_daemon_message() {
        let stream = serve(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 43\r\n\r\n{\"message\":\"Wisp engine is stopped. Run x\"}",
        )
        .await;
        match ping_over(stream).await {
            Err(DockerApiError::Status { status, body, .. }) => {
                assert_eq!(status, 503);
                assert!(body.contains("engine is stopped"), "{body}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn running_containers_are_named_without_the_slash() {
        let stream = serve(
            b"HTTP/1.1 200 OK\r\nContent-Length: 76\r\n\r\n[{\"Names\":[\"/web\"],\"Image\":\"nginx\"},{\"Names\":[\"/db\"],\"Image\":\"postgres:17\"}]",
        )
        .await;
        let containers = running_containers_over(stream).await.unwrap();
        let names: Vec<_> = containers.iter().map(ContainerSummary::name).collect();
        assert_eq!(names, ["web", "db"]);
        assert_eq!(containers[1].image, "postgres:17");
    }
}
