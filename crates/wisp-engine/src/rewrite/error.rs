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
        mount_type: String,
        reason: PathError,
    },
    #[error("invalid volume option device '{device}': {reason}")]
    VolumeDevice { device: String, reason: PathError },
}

impl RewriteError {
    pub fn reason(&self) -> &PathError {
        match self {
            Self::Bind { reason, .. }
            | Self::Mount { reason, .. }
            | Self::VolumeDevice { reason, .. } => reason,
        }
    }

    pub fn status(&self) -> u16 {
        REWRITE_ERROR_STATUS
    }

    pub fn docker_error(&self) -> DockerErrorBody {
        DockerErrorBody {
            message: self.to_string(),
        }
    }
}

impl HasErrorCode for RewriteError {
    fn code(&self) -> ErrorCode {
        self.reason().code()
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
            mount_type: "npipe".to_owned(),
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
