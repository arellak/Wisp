//! What wispd's resource monitor publishes on the `metrics` topic (GH-41). CPU is in percent
//! of one core, like `docker stats`; I/O counters are totals since the cgroup was created.

use serde::{Deserialize, Serialize};

use crate::disk::DiskReport;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MetricsSample {
    /// Unix time in milliseconds.
    pub at: u64,
    pub host: HostUsage,
    /// Absent if the engine is stopped or its agent could not supply metrics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm: Option<VmUsage>,
    /// The engine and all containers in /wisp. Absence does not imply a stopped engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<EngineUsage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<ContainerUsage>,
    /// Best effort every 30 s and after transitions, without `docker system df`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<DiskReport>,
}

/// Client-side cache for the optional disk reading between 30 s refreshes.
#[derive(Debug, Clone, Default)]
pub struct RecentDisk {
    at: u64,
    has_engine: bool,
    report: Option<DiskReport>,
}

impl RecentDisk {
    pub fn update(&mut self, sample: &MetricsSample) {
        // Allow one sample of jitter. A slow or failed refresh must not leave the
        // previous reading on screen indefinitely.
        const MAX_AGE_MS: u64 = 32_000;
        if let Some(report) = &sample.disk {
            self.at = sample.at;
            self.has_engine = sample.engine.is_some();
            self.report = Some(report.clone());
        } else if self.has_engine != sample.engine.is_some()
            // A whole restart can occur between samples, resetting the CPU baseline.
            || sample.engine.is_some_and(|engine| engine.cpu_percent.is_none())
            || sample.at < self.at
            || sample.at.saturating_sub(self.at) > MAX_AGE_MS
        {
            self.report = None;
        }
    }

    pub fn report(&self) -> Option<&DiskReport> {
        self.report.as_ref()
    }
}

/// Windows processes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct HostUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wispd: Option<ProcessUsage>,
    /// `vmmemWSL`: the WSL VM, shared with the user's other distros.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmmem: Option<ProcessUsage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct ProcessUsage {
    pub working_set: u64,
    /// `None` in the first sample after a pause: a rate needs two readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct VmUsage {
    pub mem_total: u64,
    pub mem_available: u64,
    pub cpus: u32,
    /// Load average over 1, 5 and 15 minutes.
    pub load: [f64; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct EngineUsage {
    pub memory: MemoryUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    pub block_io: IoTotals,
    pub pids: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryUsage {
    /// `current` without the inactive page cache: what `docker stats` shows as usage.
    pub used: u64,
    pub current: u64,
    /// `None` without a limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    pub anon: u64,
    pub file: u64,
}

impl MemoryUsage {
    pub fn new(current: u64, inactive_file: u64, max: Option<u64>, anon: u64, file: u64) -> Self {
        Self {
            used: current.saturating_sub(inactive_file),
            current,
            max,
            anon,
            file,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IoTotals {
    pub read_bytes: u64,
    pub write_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NetTotals {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ContainerUsage {
    /// The full container id.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub memory: MemoryUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    pub block_io: IoTotals,
    /// `None` for `--network host` and containers without a process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<NetTotals>,
    pub pids: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_cpu_baseline_drops_the_old_disk_after_a_coalesced_restart() {
        let mut disk = RecentDisk::default();
        let mut sample = MetricsSample {
            at: 1_000,
            engine: Some(EngineUsage::default()),
            disk: Some(DiskReport::default()),
            ..MetricsSample::default()
        };
        disk.update(&sample);
        assert!(disk.report().is_some(), "a fresh report needs no baseline");
        sample.disk = None;
        sample.at += 2_000;
        sample.engine.as_mut().unwrap().cpu_percent = Some(0.0);
        disk.update(&sample);
        assert!(disk.report().is_some(), "a quiet engine still has a rate");
        sample.at += 2_000;
        sample.engine.as_mut().unwrap().cpu_percent = None;
        disk.update(&sample);
        assert!(disk.report().is_none());
    }

    #[test]
    fn used_memory_leaves_out_the_inactive_cache() {
        let memory = MemoryUsage::new(100, 30, Some(1000), 60, 40);
        assert_eq!(memory.used, 70);
        assert_eq!(MemoryUsage::new(10, 30, None, 0, 0).used, 0);
    }

    #[test]
    fn wire_shape_is_stable() {
        let sample = MetricsSample {
            at: 1_765_459_200_000,
            host: HostUsage {
                wispd: Some(ProcessUsage {
                    working_set: 20 << 20,
                    cpu_percent: Some(0.5),
                }),
                vmmem: None,
            },
            engine: Some(EngineUsage {
                memory: MemoryUsage::new(300, 100, None, 150, 150),
                cpu_percent: None,
                block_io: IoTotals::default(),
                pids: 30,
            }),
            ..MetricsSample::default()
        };
        let json = serde_json::to_value(&sample).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "at": 1_765_459_200_000_u64,
                "host": {"wispd": {"working_set": 20 << 20, "cpu_percent": 0.5}},
                "engine": {
                    "memory": {"used": 200, "current": 300, "anon": 150, "file": 150},
                    "block_io": {"read_bytes": 0, "write_bytes": 0},
                    "pids": 30,
                },
            }),
        );
        assert_eq!(
            serde_json::from_value::<MetricsSample>(json).unwrap(),
            sample,
        );
    }
}
