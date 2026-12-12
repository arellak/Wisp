use wisp_core::{EngineState, ErrorCode, HasErrorCode};
use wisp_ipc::ClientError;

use crate::ui::{EnginePhase, EngineStatus, StatusTone};

#[derive(Debug, Clone, PartialEq)]
pub enum Connection {
    Connecting,
    Online {
        daemon_version: String,
        engine: EngineState,
    },
    Offline(Offline),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offline {
    pub reason: OfflineReason,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflineReason {
    NotRunning,
    Untrusted,
    VersionMismatch,
    Failed,
}

impl From<&ClientError> for Offline {
    fn from(error: &ClientError) -> Self {
        let reason = match error.code() {
            ErrorCode::IpcUnavailable => OfflineReason::NotRunning,
            ErrorCode::PermissionDenied => OfflineReason::Untrusted,
            ErrorCode::IpcVersionMismatch => OfflineReason::VersionMismatch,
            _ => OfflineReason::Failed,
        };
        Self {
            reason,
            message: error.to_string(),
        }
    }
}

impl Connection {
    pub fn daemon_version(&self) -> Option<&str> {
        match self {
            Self::Online { daemon_version, .. } => Some(daemon_version),
            _ => None,
        }
    }

    pub fn engine(&self) -> Option<&EngineState> {
        match self {
            Self::Online { engine, .. } => Some(engine),
            _ => None,
        }
    }
}

struct Status {
    phase: EnginePhase,
    tone: StatusTone,
    label: &'static str,
    detail: String,
    can_start: bool,
    can_stop: bool,
    busy: bool,
}

impl Status {
    fn new(phase: EnginePhase, tone: StatusTone, label: &'static str, detail: String) -> Self {
        Self {
            phase,
            tone,
            label,
            detail,
            can_start: false,
            can_stop: false,
            busy: false,
        }
    }
}

pub fn engine_status(connection: &Connection) -> EngineStatus {
    let status = match connection {
        Connection::Connecting => Status {
            busy: true,
            ..Status::new(
                EnginePhase::Connecting,
                StatusTone::Neutral,
                "Connecting",
                "Connecting to wispd".to_owned(),
            )
        },
        Connection::Offline(offline) => offline_status(offline),
        Connection::Online { engine, .. } => online_status(engine),
    };
    EngineStatus {
        phase: status.phase,
        tone: status.tone,
        label: status.label.into(),
        detail: status.detail.into(),
        daemon_online: matches!(connection, Connection::Online { .. }),
        can_start: status.can_start,
        can_stop: status.can_stop,
        busy: status.busy,
    }
}

fn offline_status(offline: &Offline) -> Status {
    let (tone, label, detail) = match offline.reason {
        OfflineReason::NotRunning => (
            StatusTone::Warning,
            "wispd not running",
            "The Wisp daemon is not running. Retry to start it.".to_owned(),
        ),
        OfflineReason::Untrusted => (
            StatusTone::Danger,
            "Connection refused",
            format!(
                "The control pipe belongs to another account: {}",
                offline.message,
            ),
        ),
        OfflineReason::VersionMismatch => (
            StatusTone::Danger,
            "Version mismatch",
            format!(
                "Update Wisp so the app and the daemon match: {}",
                offline.message,
            ),
        ),
        OfflineReason::Failed => (
            StatusTone::Danger,
            "wispd unreachable",
            offline.message.clone(),
        ),
    };
    Status::new(EnginePhase::Offline, tone, label, detail)
}

fn online_status(engine: &EngineState) -> Status {
    match engine {
        EngineState::NotInstalled => Status {
            can_start: true,
            ..Status::new(
                EnginePhase::NotInstalled,
                StatusTone::Warning,
                "Not installed",
                "The Wisp engine is not installed yet. Start installs it first, which takes a \
                 minute or two."
                    .to_owned(),
            )
        },
        EngineState::Stopped => Status {
            can_start: true,
            ..Status::new(
                EnginePhase::Stopped,
                StatusTone::Neutral,
                "Stopped",
                "The engine is stopped and uses no memory.".to_owned(),
            )
        },
        EngineState::Starting => Status {
            busy: true,
            ..Status::new(
                EnginePhase::Starting,
                StatusTone::Info,
                "Starting",
                "Starting the engine".to_owned(),
            )
        },
        EngineState::Running => Status {
            can_stop: true,
            ..Status::new(
                EnginePhase::Running,
                StatusTone::Success,
                "Running",
                String::new(),
            )
        },
        EngineState::Stopping => Status {
            busy: true,
            ..Status::new(
                EnginePhase::Stopping,
                StatusTone::Info,
                "Stopping",
                "Stopping the engine".to_owned(),
            )
        },
        EngineState::Failed { code, message } => Status {
            can_start: true,
            ..Status::new(
                EnginePhase::Failed,
                StatusTone::Danger,
                "Failed",
                format!("{message} ({code})"),
            )
        },
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use wisp_ipc::ProtocolVersion;

    use super::*;

    fn online(engine: EngineState) -> Connection {
        Connection::Online {
            daemon_version: "0.1.0".to_owned(),
            engine,
        }
    }

    #[test]
    fn connecting_is_busy_without_actions() {
        let status = engine_status(&Connection::Connecting);
        assert_eq!(status.phase, EnginePhase::Connecting);
        assert!(status.busy);
        assert!(!status.daemon_online);
        assert!(!status.can_start);
        assert!(!status.can_stop);
    }

    #[test]
    fn stopped_engine_can_start_only() {
        let status = engine_status(&online(EngineState::Stopped));
        assert_eq!(status.phase, EnginePhase::Stopped);
        assert_eq!(status.label, "Stopped");
        assert!(status.daemon_online);
        assert!(status.can_start);
        assert!(!status.can_stop);
        assert!(!status.busy);
    }

    #[test]
    fn running_engine_can_stop_only() {
        let status = engine_status(&online(EngineState::Running));
        assert_eq!(status.phase, EnginePhase::Running);
        assert_eq!(status.tone, StatusTone::Success);
        assert!(status.can_stop);
        assert!(!status.can_start);
    }

    #[test]
    fn transitions_are_busy_and_offer_no_action() {
        for engine in [EngineState::Starting, EngineState::Stopping] {
            let status = engine_status(&online(engine));
            assert!(status.busy);
            assert!(!status.can_start);
            assert!(!status.can_stop);
        }
    }

    #[test]
    fn not_installed_engine_can_start_and_says_it_installs() {
        let status = engine_status(&online(EngineState::NotInstalled));
        assert_eq!(status.phase, EnginePhase::NotInstalled);
        assert!(status.can_start);
        assert!(!status.can_stop);
        assert!(status.detail.contains("Start installs it first"));
    }

    #[test]
    fn failed_engine_shows_message_and_can_start_again() {
        let status = engine_status(&online(EngineState::Failed {
            code: ErrorCode::EngineStartTimeout,
            message: "dockerd did not answer".to_owned(),
        }));
        assert_eq!(status.phase, EnginePhase::Failed);
        assert_eq!(status.tone, StatusTone::Danger);
        assert_eq!(
            status.detail,
            "dockerd did not answer (engine_start_timeout)",
        );
        assert!(status.can_start);
    }

    #[test]
    fn missing_daemon_maps_to_not_running() {
        let error = ClientError::Unavailable {
            endpoint: r"\\.\pipe\wisp-test".to_owned(),
            source: io::Error::from(io::ErrorKind::NotFound),
        };
        let offline = Offline::from(&error);
        assert_eq!(offline.reason, OfflineReason::NotRunning);
        let status = engine_status(&Connection::Offline(offline));
        assert_eq!(status.phase, EnginePhase::Offline);
        assert_eq!(status.label, "wispd not running");
        assert_eq!(status.tone, StatusTone::Warning);
        assert!(!status.daemon_online);
        assert!(!status.can_start);
    }

    #[test]
    fn client_errors_map_to_reasons() {
        let cases = [
            (
                ClientError::Untrusted {
                    endpoint: "x".to_owned(),
                },
                OfflineReason::Untrusted,
            ),
            (
                ClientError::VersionMismatch {
                    client: ProtocolVersion { major: 1, minor: 0 },
                    server: ProtocolVersion { major: 2, minor: 0 },
                },
                OfflineReason::VersionMismatch,
            ),
            (ClientError::Disconnected, OfflineReason::NotRunning),
            (
                ClientError::Handshake("bad".to_owned()),
                OfflineReason::Failed,
            ),
        ];
        for (error, reason) in cases {
            assert_eq!(Offline::from(&error).reason, reason, "{error}");
        }
    }

    #[test]
    fn version_mismatch_is_danger() {
        let status = engine_status(&Connection::Offline(Offline {
            reason: OfflineReason::VersionMismatch,
            message: "wispd speaks protocol 2.0".to_owned(),
        }));
        assert_eq!(status.tone, StatusTone::Danger);
        assert!(status.detail.contains("wispd speaks protocol 2.0"));
    }
}
