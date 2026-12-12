use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    Internal,
    Io,
    ConfigParse,
    ConfigInvalid,
    PathsUnavailable,
    WslMissing,
    WslTooOld,
    Wsl1Default,
    VirtualizationDisabled,
    DistroMissing,
    DistroCorrupt,
    EngineNotRunning,
    EngineStartTimeout,
    EngineFailed,
    EngineBusy,
    AgentProtocol,
    IpcUnavailable,
    IpcProtocol,
    IpcVersionMismatch,
    IpcTimeout,
    UnknownMethod,
    NotImplemented,
    InvalidArgument,
    DockerApi,
    PathUnsupported,
    PermissionDenied,
    NotFound,
    Conflict,
    MigrationFailed,
    Cancelled,
    UpdateRejected,
    UpdateUnavailable,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Io => "io",
            Self::ConfigParse => "config_parse",
            Self::ConfigInvalid => "config_invalid",
            Self::PathsUnavailable => "paths_unavailable",
            Self::WslMissing => "wsl_missing",
            Self::WslTooOld => "wsl_too_old",
            Self::Wsl1Default => "wsl1_default",
            Self::VirtualizationDisabled => "virtualization_disabled",
            Self::DistroMissing => "distro_missing",
            Self::DistroCorrupt => "distro_corrupt",
            Self::EngineNotRunning => "engine_not_running",
            Self::EngineStartTimeout => "engine_start_timeout",
            Self::EngineFailed => "engine_failed",
            Self::EngineBusy => "engine_busy",
            Self::AgentProtocol => "agent_protocol",
            Self::IpcUnavailable => "ipc_unavailable",
            Self::IpcProtocol => "ipc_protocol",
            Self::IpcVersionMismatch => "ipc_version_mismatch",
            Self::IpcTimeout => "ipc_timeout",
            Self::UnknownMethod => "unknown_method",
            Self::NotImplemented => "not_implemented",
            Self::InvalidArgument => "invalid_argument",
            Self::DockerApi => "docker_api",
            Self::PathUnsupported => "path_unsupported",
            Self::PermissionDenied => "permission_denied",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::MigrationFailed => "migration_failed",
            Self::Cancelled => "cancelled",
            Self::UpdateRejected => "update_rejected",
            Self::UpdateUnavailable => "update_unavailable",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub trait HasErrorCode {
    fn code(&self) -> ErrorCode;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_name_matches_as_str() {
        for code in [
            ErrorCode::WslMissing,
            ErrorCode::IpcVersionMismatch,
            ErrorCode::Internal,
        ] {
            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(json, format!("\"{}\"", code.as_str()));
        }
    }
}
