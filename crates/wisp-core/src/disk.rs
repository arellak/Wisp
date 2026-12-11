//! What `wisp disk` and the `disk_*` IPC methods report (GH-40).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

const GIB: u64 = 1 << 30;
/// Below this much free space on the drive that holds the VHDX, Wisp warns.
pub const LOW_SPACE_CEILING: u64 = 10 * GIB;
/// On drives under 100 GiB, warn below a tenth of the drive instead.
const LOW_SPACE_FRACTION: u64 = 10;
/// More allocated than used inside ext4 by this much is worth a compaction.
pub const SLACK_WORTH_COMPACTING: u64 = 2 * GIB;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DiskReport {
    /// `None` when the engine distro is not installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vhdx: Option<VhdxUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostDrive>,
    /// Read from the agent; `None` while the engine is stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<FilesystemUsage>,
    /// `docker system df`; `None` while the engine is stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<DockerUsage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<DiskWarning>,
}

impl DiskReport {
    /// Fills `warnings` from the measured values.
    pub fn assess(&mut self) {
        self.warnings.clear();
        if let Some(host) = &self.host
            && host.is_low()
        {
            self.warnings.push(DiskWarning::LowHostSpace {
                free_bytes: host.free_bytes,
                threshold_bytes: low_space_threshold(host.total_bytes),
            });
        }
        let Some(vhdx) = &self.vhdx else {
            return;
        };
        if !vhdx.sparse {
            self.warnings.push(DiskWarning::NotSparse);
        }
        if let Some(fs) = &self.filesystem {
            let slack = vhdx.allocated_bytes.saturating_sub(fs.used_bytes);
            if slack >= SLACK_WORTH_COMPACTING {
                self.warnings.push(DiskWarning::Slack { bytes: slack });
            }
        }
    }
}

/// The distro's `ext4.vhdx` on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VhdxUsage {
    pub path: PathBuf,
    /// The file's length.
    pub logical_bytes: u64,
    /// What the file occupies on the drive; less than `logical_bytes` once sparse ranges exist.
    pub allocated_bytes: u64,
    pub sparse: bool,
}

/// The drive that holds the VHDX.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostDrive {
    pub path: PathBuf,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

impl HostDrive {
    pub fn is_low(&self) -> bool {
        self.free_bytes < low_space_threshold(self.total_bytes)
    }
}

pub fn low_space_threshold(total_bytes: u64) -> u64 {
    LOW_SPACE_CEILING.min(total_bytes / LOW_SPACE_FRACTION)
}

/// The ext4 filesystem inside the VHDX, as `df` sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemUsage {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DockerUsage {
    pub images: UsageRow,
    pub containers: UsageRow,
    pub volumes: UsageRow,
    pub build_cache: UsageRow,
}

impl DockerUsage {
    pub fn reclaimable_bytes(&self) -> u64 {
        [self.images, self.containers, self.volumes, self.build_cache]
            .iter()
            .map(|row| row.reclaimable_bytes)
            .sum()
    }
}

/// One line of `docker system df`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct UsageRow {
    pub total: u64,
    pub active: u64,
    pub size_bytes: u64,
    pub reclaimable_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiskWarning {
    LowHostSpace {
        free_bytes: u64,
        threshold_bytes: u64,
    },
    /// Freed blocks stay allocated in the VHDX.
    NotSparse,
    /// The VHDX holds this much more than ext4 uses.
    Slack { bytes: u64 },
}

/// The result of `disk_trim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimResult {
    /// What the guest kernel reports; see `wisp_agent_proto::TrimReport`.
    pub discarded_bytes: u64,
    pub elapsed_ms: u64,
    pub allocated_before: u64,
    pub allocated_after: u64,
}

impl TrimResult {
    pub fn released_bytes(&self) -> u64 {
        self.allocated_before.saturating_sub(self.allocated_after)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactMethod {
    /// A sparse VHDX: the engine trimmed ext4 and NTFS released the ranges.
    Trim,
    /// `wsl --manage <distro> --compact` on the stopped distro, then sparse mode.
    WslCompact,
}

/// Params of `disk_compact` (since IPC 1.4). A request without them stops a running engine, as
/// in 1.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactParams {
    pub running_engine: RunningEngine,
}

/// What a compaction that has to stop the engine does when it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunningEngine {
    /// The client confirmed the stop, or the engine was not running when it asked.
    #[default]
    Stop,
    /// Fail with `conflict` instead: the engine started after the client last looked, so the
    /// user was not asked whether its containers may stop.
    Keep,
}

/// The result of `disk_compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactResult {
    pub method: CompactMethod,
    pub allocated_before: u64,
    pub allocated_after: u64,
    pub sparse: bool,
}

impl CompactResult {
    pub fn released_bytes(&self) -> u64 {
        self.allocated_before.saturating_sub(self.allocated_after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(
        free: u64,
        total: u64,
        allocated: u64,
        used: Option<u64>,
        sparse: bool,
    ) -> DiskReport {
        let mut report = DiskReport {
            vhdx: Some(VhdxUsage {
                path: PathBuf::from(r"C:\wisp\ext4.vhdx"),
                logical_bytes: allocated,
                allocated_bytes: allocated,
                sparse,
            }),
            host: Some(HostDrive {
                path: PathBuf::from(r"C:\"),
                free_bytes: free,
                total_bytes: total,
            }),
            filesystem: used.map(|used| FilesystemUsage {
                total_bytes: 1 << 40,
                used_bytes: used,
                available_bytes: (1 << 40) - used,
            }),
            docker: None,
            warnings: Vec::new(),
        };
        report.assess();
        report
    }

    #[test]
    fn the_low_space_threshold_is_10_gib_or_10_percent_on_small_drives() {
        assert_eq!(low_space_threshold(1 << 40), LOW_SPACE_CEILING);
        assert_eq!(low_space_threshold(60 * GIB), 6 * GIB);
        assert_eq!(low_space_threshold(0), 0);
    }

    #[test]
    fn a_healthy_sparse_disk_has_no_warnings() {
        let report = report(200 * GIB, 1 << 40, 3 * GIB, Some(2 * GIB), true);
        assert_eq!(report.warnings, []);
    }

    #[test]
    fn warns_about_a_full_drive_and_a_non_sparse_disk() {
        let report = report(5 * GIB, 500 * GIB, GIB, Some(GIB), false);
        assert_eq!(
            report.warnings,
            [
                DiskWarning::LowHostSpace {
                    free_bytes: 5 * GIB,
                    threshold_bytes: 10 * GIB,
                },
                DiskWarning::NotSparse,
            ],
        );
    }

    #[test]
    fn slack_needs_the_filesystem_usage() {
        let with_fs = report(200 * GIB, 1 << 40, 20 * GIB, Some(5 * GIB), true);
        assert_eq!(with_fs.warnings, [DiskWarning::Slack { bytes: 15 * GIB }]);
        let stopped = report(200 * GIB, 1 << 40, 20 * GIB, None, true);
        assert_eq!(stopped.warnings, []);
    }

    #[test]
    fn released_bytes_never_underflow() {
        let trim = TrimResult {
            discarded_bytes: 1 << 40,
            elapsed_ms: 900,
            allocated_before: 100,
            allocated_after: 140,
        };
        assert_eq!(trim.released_bytes(), 0);
    }

    #[test]
    fn warnings_are_tagged_on_the_wire() {
        assert_eq!(
            serde_json::to_value(DiskWarning::Slack { bytes: 3 }).unwrap(),
            serde_json::json!({"kind": "slack", "bytes": 3}),
        );
    }
}
