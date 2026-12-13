use std::fmt;

use serde::Serialize;
use wisp_core::{ErrorCode, HasErrorCode};
use wisp_platform::PathError;

pub const REWRITE_ERROR_STATUS: u16 = 400;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RewriteError {
    #[error("invalid volume specification: '{spec}': {reason}")]
    Bind { spec: String, reason: PathError },
    #[error("invalid mount config for type \"{mount_type}\": {reason}")]
    Mount {
        mount_type: MountType,
        reason: PathError,
    },
    #[error("invalid volume option device '{device}': {reason}")]
    VolumeDevice { device: String, reason: PathError },
    #[error(
        "{denied} is turned off by your administrator's Wisp policy. Ask them, or run without it"
    )]
    Policy { denied: &'static str },
}

/// The `Type` of a Docker API mount; the values are matched case-sensitively, like dockerd.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MountType {
    Bind,
    Volume,
    Tmpfs,
    Npipe,
    Cluster,
}

impl MountType {
    pub fn from_api(value: &str) -> Option<Self> {
        match value {
            "bind" => Some(Self::Bind),
            "volume" => Some(Self::Volume),
            "tmpfs" => Some(Self::Tmpfs),
            "npipe" => Some(Self::Npipe),
            "cluster" => Some(Self::Cluster),
            _ => None,
        }
    }

    pub fn as_api(self) -> &'static str {
        match self {
            Self::Bind => "bind",
            Self::Volume => "volume",
            Self::Tmpfs => "tmpfs",
            Self::Npipe => "npipe",
            Self::Cluster => "cluster",
        }
    }
}

impl fmt::Display for MountType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_api())
    }
}

impl RewriteError {
    pub fn reason(&self) -> Option<&PathError> {
        match self {
            Self::Bind { reason, .. }
            | Self::Mount { reason, .. }
            | Self::VolumeDevice { reason, .. } => Some(reason),
            Self::Policy { .. } => None,
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::Policy { .. } => 403,
            _ => REWRITE_ERROR_STATUS,
        }
    }

    pub fn docker_error(&self) -> DockerErrorBody {
        DockerErrorBody {
            message: self.to_string(),
        }
    }
}

impl HasErrorCode for RewriteError {
    fn code(&self) -> ErrorCode {
        self.reason()
            .map_or(ErrorCode::PermissionDenied, HasErrorCode::code)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DockerErrorBody {
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_error_uses_moby_prefixes() {
        let err = RewriteError::Bind {
            spec: "./src:/app".to_owned(),
            reason: PathError::Relative {
                src: "./src".to_owned(),
            },
        };
        assert_eq!(err.status(), 400);
        assert_eq!(err.code(), ErrorCode::PathUnsupported);
        let json = serde_json::to_value(err.docker_error()).unwrap();
        let message = json["message"].as_str().unwrap();
        assert!(message.starts_with(
            "invalid volume specification: './src:/app': host path './src' is relative.",
        ));

        let err = RewriteError::Mount {
            mount_type: MountType::Npipe,
            reason: PathError::NamedPipe,
        };
        assert!(
            err.to_string()
                .starts_with("invalid mount config for type \"npipe\": named pipe mounts"),
        );

        let err = RewriteError::VolumeDevice {
            device: "./data".to_owned(),
            reason: PathError::Relative {
                src: "./data".to_owned(),
            },
        };
        assert!(
            err.to_string()
                .starts_with("invalid volume option device './data': host path './data'"),
        );
    }
}
