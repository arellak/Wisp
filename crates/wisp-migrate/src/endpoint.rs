use std::{fmt, path::PathBuf, str::FromStr, time::Duration};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::MigrateError;

/// Docker Desktop's Linux engine. `docker_engine` reaches the Windows engine in Windows
/// containers mode and may be served by Wisp itself (ADR-006), so it is not the default.
pub const DESKTOP_LINUX_ENGINE: &str = "npipe:////./pipe/dockerDesktopLinuxEngine";

const RAW_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_RAW_BODY: u64 = 64 * 1024 * 1024;

/// A Docker API endpoint, written like `DOCKER_HOST`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(into = "String")]
pub enum Host {
    NamedPipe(String),
    Tcp(String),
    Unix(PathBuf),
}

impl Host {
    pub fn named_pipe(name: &str) -> Self {
        Self::NamedPipe(name.to_owned())
    }

    /// `GET path` without the API version prefix, for answers whose shape bollard's models
    /// only know for the newest API version.
    pub async fn raw_get(&self, path: &str) -> Result<Vec<u8>, MigrateError> {
        let fail = |reason: String| MigrateError::Raw {
            host: self.to_string(),
            path: path.to_owned(),
            reason,
        };
        let exchange = async {
            match self {
                Self::NamedPipe(name) => exchange(open_pipe(name).await?, path).await,
                Self::Tcp(address) => {
                    exchange(tokio::net::TcpStream::connect(address).await?, path).await
                }
                Self::Unix(socket) => open_unix(socket, path).await,
            }
        };
        let raw = tokio::time::timeout(RAW_TIMEOUT, exchange)
            .await
            .map_err(|_| fail("no answer in time".to_owned()))?
            .map_err(|e| fail(e.to_string()))?;
        split_response(&raw).map_err(fail)
    }
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    path: &str,
) -> std::io::Result<Vec<u8>> {
    let request = format!("GET {path} HTTP/1.0\r\nHost: docker\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.take(MAX_RAW_BODY).read_to_end(&mut raw).await?;
    Ok(raw)
}

#[cfg(windows)]
async fn open_pipe(
    name: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    let address = format!(r"\\.\pipe\{name}");
    loop {
        match ClientOptions::new().open(&address) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            other => return other,
        }
    }
}

#[cfg(not(windows))]
async fn open_pipe(_name: &str) -> std::io::Result<tokio::io::DuplexStream> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "named pipes only exist on Windows",
    ))
}

#[cfg(unix)]
async fn open_unix(socket: &std::path::Path, path: &str) -> std::io::Result<Vec<u8>> {
    exchange(tokio::net::UnixStream::connect(socket).await?, path).await
}

#[cfg(not(unix))]
async fn open_unix(_socket: &std::path::Path, _path: &str) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unix sockets are not supported on this platform",
    ))
}

/// The body of an HTTP/1.0 response, which has no chunked framing; fails on a non-2xx status.
fn split_response(raw: &[u8]) -> Result<Vec<u8>, String> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("the response has no header end")?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or("the response has no status line")?;
    let body = raw[end + 4..].to_vec();
    if !(200..300).contains(&status) {
        return Err(format!(
            "HTTP {status}: {}",
            String::from_utf8_lossy(&body).trim(),
        ));
    }
    Ok(body)
}

impl FromStr for Host {
    type Err = MigrateError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = |reason| MigrateError::InvalidHost {
            host: s.to_owned(),
            reason,
        };
        if let Some(rest) = s.strip_prefix("npipe://") {
            let name = rest
                .trim_start_matches('/')
                .strip_prefix("./pipe/")
                .ok_or_else(|| invalid("a named pipe looks like npipe:////./pipe/<name>"))?;
            if name.is_empty() || name.contains(['/', '\\']) {
                return Err(invalid("the pipe name is empty or contains a slash"));
            }
            return Ok(Self::NamedPipe(name.to_owned()));
        }
        for scheme in ["tcp://", "http://"] {
            if let Some(address) = s.strip_prefix(scheme) {
                let address = address.trim_end_matches('/');
                if address.is_empty() || !address.contains(':') || address.contains('/') {
                    return Err(invalid("a TCP host looks like tcp://<host>:<port>"));
                }
                return Ok(Self::Tcp(address.to_owned()));
            }
        }
        if let Some(path) = s.strip_prefix("unix://") {
            if path.is_empty() {
                return Err(invalid("a unix socket needs a path"));
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        Err(invalid(
            "use npipe:////./pipe/<name>, tcp://<host>:<port> or unix:///<path>",
        ))
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NamedPipe(name) => write!(f, "npipe:////./pipe/{name}"),
            Self::Tcp(address) => write!(f, "tcp://{address}"),
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
        }
    }
}

impl From<Host> for String {
    fn from(host: Host) -> Self {
        host.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_parse_and_print_like_docker_host() {
        for (text, host) in [
            (
                "npipe:////./pipe/dockerDesktopLinuxEngine",
                Host::named_pipe("dockerDesktopLinuxEngine"),
            ),
            (
                "npipe://./pipe/docker_engine",
                Host::named_pipe("docker_engine"),
            ),
            (
                "tcp://127.0.0.1:2375",
                Host::Tcp("127.0.0.1:2375".to_owned()),
            ),
            (
                "http://localhost:2375/",
                Host::Tcp("localhost:2375".to_owned()),
            ),
            (
                "unix:///var/run/docker.sock",
                Host::Unix(PathBuf::from("/var/run/docker.sock")),
            ),
        ] {
            assert_eq!(text.parse::<Host>().unwrap(), host, "{text}");
        }
        assert_eq!(Host::named_pipe("x").to_string(), "npipe:////./pipe/x",);
        assert_eq!(
            DESKTOP_LINUX_ENGINE.parse::<Host>().unwrap().to_string(),
            DESKTOP_LINUX_ENGINE,
        );
    }

    #[test]
    fn bad_hosts_are_rejected() {
        for text in [
            "docker_engine",
            "npipe:////./pipe/",
            "npipe:////server/x",
            "tcp://nohost",
            "ssh://me@box",
            "unix://",
        ] {
            assert!(text.parse::<Host>().is_err(), "{text}");
        }
    }

    #[test]
    fn raw_responses_are_split_and_checked() {
        let body = split_response(b"HTTP/1.0 200 OK\r\nContent-Type: x\r\n\r\n{\"a\":1}").unwrap();
        assert_eq!(body, b"{\"a\":1}");
        let err =
            split_response(b"HTTP/1.0 404 Not Found\r\n\r\n{\"message\":\"nope\"}").unwrap_err();
        assert!(err.contains("404") && err.contains("nope"), "{err}");
        assert!(split_response(b"garbage").is_err());
    }
}
