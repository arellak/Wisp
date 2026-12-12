//! The auto-update payloads (GH-60, since 1.7).

use serde::{Deserialize, Serialize};
use wisp_core::ErrorCode;

/// What wispd knows about updates; the reply of `get_update` and the `update` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    /// The running wispd's version.
    pub current: String,
    /// When the last check finished, in seconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<u64>,
    /// The version msiexec installed but that needs a restart of Windows to finish (exit code
    /// 3010 or 1641). Since 1.9.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reboot_required: Option<String>,
    pub phase: UpdatePhase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdatePhase {
    /// `updates.check` is off, or this build has no update key.
    Disabled {
        reason: String,
    },
    /// No check ran yet, or the last one found nothing newer.
    Idle,
    Checking,
    /// A newer release was found; its installer is being downloaded and verified.
    Downloading {
        version: String,
    },
    /// The installer is downloaded and verified; `install_update` runs it.
    Available(UpdateOffer),
    /// wispd is about to exit for msiexec.
    Installing {
        version: String,
    },
    Failed {
        code: ErrorCode,
        message: String,
    },
    /// The engine of this version failed its health check after an update; `downgrade_update`
    /// goes back to `version`.
    RollbackOffered(RollbackOffer),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateOffer {
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// Bytes of the downloaded installer.
    pub size: u64,
    pub min_distro_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackOffer {
    /// The version before the update.
    pub version: String,
    /// Why the update counts as failed: the engine's error.
    pub message: String,
}

/// Params of `install_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallUpdate {
    /// The version the user agreed to; a different offer is refused with `conflict`.
    pub version: String,
    /// The user saw the warning: running containers stop with the engine.
    #[serde(default)]
    pub stop_containers: bool,
}

/// Params of `downgrade_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DowngradeUpdate {
    pub version: String,
}
