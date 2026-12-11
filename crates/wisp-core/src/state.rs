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
}
