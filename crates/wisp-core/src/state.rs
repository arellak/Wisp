use serde::{Deserialize, Serialize};

use crate::error::ErrorCode;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EngineState {
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed { code: ErrorCode, message: String },
}

impl EngineState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotInstalled => "not_installed",
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Failed { .. } => "failed",
        }
    }
}

impl std::fmt::Display for EngineState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed { code, message } => write!(f, "failed ({code}): {message}"),
            other => f.write_str(other.as_str()),
        }
    }
}

/// Docker command-line front ends: the program that ran one says more than its own name.
const FRONT_ENDS: [&str; 5] = [
    "docker.exe",
    "docker-compose.exe",
    "docker-buildx.exe",
    "com.docker.cli.exe",
    "wisp.exe",
];

/// The process on the other end of a Docker API connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiClient {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Its image name, such as `docker.exe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    /// The parent's image name, only for a command-line front end such as `docker.exe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

impl ApiClient {
    pub fn is_front_end(exe: &str) -> bool {
        FRONT_ENDS.iter().any(|name| name.eq_ignore_ascii_case(exe))
    }
}

/// `docker.exe (pwsh.exe)`, `Code.exe`, `pid 1234` or `unknown client`.
impl std::fmt::Display for ApiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.exe, &self.parent, self.pid) {
            (Some(exe), Some(parent), _) => write!(f, "{exe} ({parent})"),
            (Some(exe), None, _) => f.write_str(exe),
            (None, _, Some(pid)) => write!(f, "pid {pid}"),
            (None, _, None) => f.write_str("unknown client"),
        }
    }
}

/// The Docker API request that started the stopped engine (`engine.lazy_start`, GH-171).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyStart {
    /// When the start began, in seconds since the Unix epoch.
    pub at: u64,
    pub client: ApiClient,
    /// Method and path without the API version and the query, such as `GET /containers/json`.
    pub request: String,
}

/// `started by docker.exe (pwsh.exe): GET /containers/json`
impl std::fmt::Display for LazyStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "started by {}: {}", self.client, self.request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_with_status_tag() {
        let json = serde_json::to_value(EngineState::Running).unwrap();
        assert_eq!(json, serde_json::json!({ "status": "running" }));

        let failed = EngineState::Failed {
            code: ErrorCode::EngineStartTimeout,
            message: "dockerd did not answer".to_owned(),
        };
        let json = serde_json::to_value(&failed).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "status": "failed",
                "code": "engine_start_timeout",
                "message": "dockerd did not answer",
            }),
        );
        assert_eq!(serde_json::from_value::<EngineState>(json).unwrap(), failed);
    }

    #[test]
    fn status_matches_as_str() {
        for state in [
            EngineState::NotInstalled,
            EngineState::Stopped,
            EngineState::Starting,
            EngineState::Stopping,
        ] {
            let json = serde_json::to_value(&state).unwrap();
            assert_eq!(json["status"], state.as_str());
        }
    }

    #[test]
    fn api_clients_read_like_a_process_list() {
        let client = |pid, exe: Option<&str>, parent: Option<&str>| ApiClient {
            pid,
            exe: exe.map(str::to_owned),
            parent: parent.map(str::to_owned),
        };
        assert_eq!(
            client(Some(7), Some("docker.exe"), Some("pwsh.exe")).to_string(),
            "docker.exe (pwsh.exe)",
        );
        assert_eq!(
            client(Some(7), Some("Code.exe"), None).to_string(),
            "Code.exe",
        );
        assert_eq!(client(Some(1234), None, None).to_string(), "pid 1234");
        assert_eq!(
            client(None, None, Some("pwsh.exe")).to_string(),
            "unknown client",
        );
        assert_eq!(ApiClient::default().to_string(), "unknown client");
    }

    #[test]
    fn front_ends_are_matched_in_any_case() {
        assert!(ApiClient::is_front_end("docker.exe"));
        assert!(ApiClient::is_front_end("DOCKER.EXE"));
        assert!(ApiClient::is_front_end("com.docker.cli.exe"));
        assert!(!ApiClient::is_front_end("com.docker.backend.exe"));
        assert!(!ApiClient::is_front_end("docker"));
    }

    #[test]
    fn a_lazy_start_names_client_and_request() {
        let start = LazyStart {
            at: 1_765_459_200,
            client: ApiClient {
                pid: Some(4321),
                exe: Some("docker.exe".to_owned()),
                parent: Some("pwsh.exe".to_owned()),
            },
            request: "GET /containers/json".to_owned(),
        };
        assert_eq!(
            start.to_string(),
            "started by docker.exe (pwsh.exe): GET /containers/json",
        );
        let json = serde_json::to_value(&start).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "at": 1_765_459_200,
                "client": {"pid": 4321, "exe": "docker.exe", "parent": "pwsh.exe"},
                "request": "GET /containers/json",
            }),
        );
        assert_eq!(serde_json::from_value::<LazyStart>(json).unwrap(), start);
        let unknown: LazyStart =
            serde_json::from_str(r#"{"at":1,"client":{},"request":"GET /info"}"#).unwrap();
        assert_eq!(unknown.client, ApiClient::default());
    }
}
