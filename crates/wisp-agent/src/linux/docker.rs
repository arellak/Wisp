//! Minimal HTTP/1.0 client for dockerd's socket: readiness and version only.

use std::io;

use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};
use wisp_agent_proto::Versions;

use crate::daemon_json::DOCKER_SOCKET;

const MAX_RESPONSE: u64 = 1024 * 1024;

async fn get(uri: &str) -> io::Result<(u16, Vec<u8>)> {
    let mut stream = UnixStream::connect(DOCKER_SOCKET).await?;
    stream
        .write_all(format!("GET {uri} HTTP/1.0\r\nHost: docker\r\n\r\n").as_bytes())
        .await?;
    let mut response = Vec::new();
    (&mut stream)
        .take(MAX_RESPONSE)
        .read_to_end(&mut response)
        .await?;
    parse_response(&response)
}

fn parse_response(response: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response");
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(invalid)?;
    let head = std::str::from_utf8(&response[..split]).map_err(|_| invalid())?;
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(invalid)?;
    Ok((status, response[split + 4..].to_vec()))
}

pub async fn ping() -> io::Result<()> {
    match get("/_ping").await? {
        (200, body) if body == b"OK" => Ok(()),
        (status, _) => Err(io::Error::other(format!("/_ping answered {status}"))),
    }
}

#[derive(Deserialize)]
struct VersionResponse {
    #[serde(rename = "Version")]
    version: Option<String>,
    #[serde(rename = "Components", default)]
    components: Vec<ComponentVersion>,
}

#[derive(Deserialize)]
struct ComponentVersion {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Version")]
    version: String,
}

pub async fn versions(agent: &str) -> Versions {
    let parsed = match get("/version").await {
        Ok((200, body)) => serde_json::from_slice::<VersionResponse>(&body).ok(),
        _ => None,
    };
    let mut versions = Versions {
        agent: agent.to_owned(),
        ..Versions::default()
    };
    if let Some(parsed) = parsed {
        versions.dockerd = parsed.version;
        versions.containerd = parsed
            .components
            .into_iter()
            .find(|c| c.name == "containerd")
            .map(|c| c.version);
    }
    versions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_and_body() {
        let (status, body) =
            parse_response(b"HTTP/1.0 200 OK\r\nApi-Version: 1.52\r\n\r\nOK").unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"OK");
        assert!(parse_response(b"garbage").is_err());
    }
}
