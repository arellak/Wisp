//! `[resources]`: the cgroup limits of the engine (ADR-012) and what wispd reports about them.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use wisp_agent_proto::Limits;

use crate::{
    size::{ByteSize, ParseSizeError},
    state::LazyStart,
};

/// The smallest `memory_max`: the idle engine alone takes about 130–180 MiB (ADR-012), and
/// pulls and builds need room on top.
pub const MEMORY_MAX_FLOOR: ByteSize = ByteSize::mib(512);
/// `cpu.max` caps dockerd and containerd too; below this the API times out under load.
pub const CPUS_FLOOR: f32 = 0.5;
/// The default `memory_max` is half the VM's memory, but at least this.
pub const DEFAULT_MEMORY_MAX_MIN: ByteSize = ByteSize::gib(2);

/// A size, or no limit at all (`unlimited`, cgroup `max`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SizeLimit {
    Bytes(ByteSize),
    Unlimited,
}

const UNLIMITED: &str = "unlimited";

impl SizeLimit {
    pub fn bytes(self) -> Option<u64> {
        match self {
            Self::Bytes(size) => Some(size.bytes()),
            Self::Unlimited => None,
        }
    }

    pub fn exact(self) -> String {
        match self {
            Self::Bytes(size) => size.exact(),
            Self::Unlimited => UNLIMITED.to_owned(),
        }
    }
}

impl From<ByteSize> for SizeLimit {
    fn from(size: ByteSize) -> Self {
        Self::Bytes(size)
    }
}

impl fmt::Display for SizeLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes(size) => size.fmt(f),
            Self::Unlimited => f.write_str(UNLIMITED),
        }
    }
}

impl FromStr for SizeLimit {
    type Err = ParseSizeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().eq_ignore_ascii_case(UNLIMITED) || s.trim().eq_ignore_ascii_case("max") {
            return Ok(Self::Unlimited);
        }
        s.parse().map(Self::Bytes)
    }
}

impl Serialize for SizeLimit {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.exact())
    }
}

impl<'de> Deserialize<'de> for SizeLimit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(u64),
            Text(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Num(n) => Ok(Self::Bytes(ByteSize(n))),
            Raw::Text(t) => t.parse().map_err(serde::de::Error::custom),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReclaimMode {
    Off,
    #[default]
    Gentle,
    Aggressive,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ResourcesConfig {
    /// Unset: half the VM's memory, at least 2 GiB (ADR-012).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<SizeLimit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_high: Option<ByteSize>,
    /// Unset: no swap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_max: Option<SizeLimit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f32>,
    pub reclaim: ReclaimMode,
}

#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum ResourcesError {
    #[error(
        "resources.memory_max ({value}) must be at least {MEMORY_MAX_FLOOR}: the engine itself \
         needs about 200MiB"
    )]
    MemoryMaxBelowFloor { value: ByteSize },
    #[error("resources.memory_high ({high}) must not exceed resources.memory_max ({max})")]
    MemoryHighAboveMax { high: ByteSize, max: ByteSize },
    #[error(
        "resources.memory_high needs resources.swap_max above 0: without swap it stalls \
         containers instead of reclaiming"
    )]
    MemoryHighWithoutSwap,
    #[error("resources.cpus ({0}) must be a positive number")]
    InvalidCpus(f32),
    #[error("resources.cpus ({0}) must be at least {CPUS_FLOOR}: it caps the engine too")]
    CpusBelowFloor(f32),
}

impl ResourcesConfig {
    /// The checks that do not need the VM's size.
    pub fn validate(&self) -> Result<(), ResourcesError> {
        if let Some(SizeLimit::Bytes(max)) = self.memory_max
            && max < MEMORY_MAX_FLOOR
        {
            return Err(ResourcesError::MemoryMaxBelowFloor { value: max });
        }
        let no_swap = matches!(self.swap_max, None | Some(SizeLimit::Bytes(ByteSize(0))));
        if self.memory_high.is_some() && no_swap {
            return Err(ResourcesError::MemoryHighWithoutSwap);
        }
        if let (Some(high), Some(SizeLimit::Bytes(max))) = (self.memory_high, self.memory_max)
            && high > max
        {
            return Err(ResourcesError::MemoryHighAboveMax { high, max });
        }
        if let Some(cpus) = self.cpus {
            if !(cpus.is_finite() && cpus > 0.0) {
                return Err(ResourcesError::InvalidCpus(cpus));
            }
            if cpus < CPUS_FLOOR {
                return Err(ResourcesError::CpusBelowFloor(cpus));
            }
        }
        Ok(())
    }

    /// The limits for the agent. `vm_memory` is the VM's `MemTotal`; without it, an unset
    /// `memory_max` means no limit.
    pub fn limits(&self, vm_memory: Option<u64>) -> Result<Limits, ResourcesError> {
        self.validate()?;
        let memory_max = match self.memory_max {
            Some(limit) => limit.bytes(),
            None => vm_memory.map(default_memory_max),
        };
        if let (Some(high), Some(max)) = (self.memory_high, memory_max)
            && high.bytes() > max
        {
            return Err(ResourcesError::MemoryHighAboveMax {
                high,
                max: ByteSize(max),
            });
        }
        Ok(Limits {
            memory_max,
            swap_max: self.swap_max.map_or(Some(0), SizeLimit::bytes),
            memory_high: self.memory_high.map(ByteSize::bytes),
            cpus: self.cpus.map(f64::from),
        })
    }
}

pub fn default_memory_max(vm_memory: u64) -> u64 {
    (vm_memory / 2).max(DEFAULT_MEMORY_MAX_MIN.bytes())
}

/// What `get_stats` reports: `/wisp` of the engine VM (ADR-012 §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStats {
    /// `memory.current`: the engine, containers, builds and their page cache.
    pub memory_current: u64,
    /// `memory.max`; `None` for no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<u64>,
    /// Page cache in `memory.current`.
    pub memory_file: u64,
    /// The VM's `MemTotal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_memory: Option<u64>,
    /// Processes the kernel killed for lack of memory since the engine started, at the engine's
    /// limit or at a container's own.
    pub oom_kills: u64,
    pub cpu_usage_usec: u64,
    pub cpu_throttled_usec: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reclaim: Option<ReclaimRecord>,
    /// The request that started this engine run, when a Docker API client started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lazy_start: Option<LazyStart>,
}

/// One reclaim run (GH-39).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimRecord {
    /// Seconds since the Unix epoch.
    pub at: u64,
    pub memory_before: u64,
    pub memory_after: u64,
    /// The `vmmemWSL` working set before the run and 10 s after it. The VM is shared with the
    /// user's other distros, so this is not Wisp's usage alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_working_set_before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_working_set_after: Option<u64>,
}

impl ReclaimRecord {
    pub fn reclaimed(&self) -> u64 {
        self.memory_before.saturating_sub(self.memory_after)
    }
}

/// The `oom_kill` counter went up (GH-38).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OomEvent {
    /// Kills since the last event.
    pub kills: u64,
    /// Kills since the engine started.
    pub total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<u64>,
    #[serde(default)]
    pub scope: OomScope,
}

/// Which limit ran out (GH-308). `/wisp` counts the kills of its containers too.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OomScope {
    /// The engine's `resources.memory_max`.
    Engine,
    /// The engine stayed under its limit, so a container's own limit ran out.
    Container,
    /// The agent cannot tell.
    #[default]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn size_limits_parse_and_print() {
        assert_eq!("unlimited".parse(), Ok(SizeLimit::Unlimited));
        assert_eq!("MAX".parse(), Ok(SizeLimit::Unlimited));
        assert_eq!("4GiB".parse(), Ok(SizeLimit::Bytes(ByteSize::gib(4))));
        assert!("lots".parse::<SizeLimit>().is_err());
        for limit in [SizeLimit::Unlimited, SizeLimit::Bytes(ByteSize(1_000_001))] {
            let json = serde_json::to_string(&limit).unwrap();
            assert_eq!(serde_json::from_str::<SizeLimit>(&json).unwrap(), limit);
        }
        assert_eq!(
            serde_json::from_str::<SizeLimit>("1024").unwrap(),
            SizeLimit::Bytes(ByteSize(1024)),
        );
        assert_eq!(SizeLimit::Unlimited.to_string(), "unlimited");
    }

    #[test]
    fn the_default_cap_is_half_the_vm_but_at_least_2_gib() {
        let config = ResourcesConfig::default();
        let limits = config.limits(Some(16 * GIB)).unwrap();
        assert_eq!(
            limits,
            Limits {
                memory_max: Some(8 * GIB),
                swap_max: Some(0),
                memory_high: None,
                cpus: None,
            },
        );
        assert_eq!(
            config.limits(Some(3 * GIB)).unwrap().memory_max,
            Some(2 * GIB),
        );
        assert_eq!(config.limits(None).unwrap().memory_max, None);
    }

    #[test]
    fn explicit_limits_win_over_the_defaults() {
        let config = ResourcesConfig {
            memory_max: Some(SizeLimit::Unlimited),
            swap_max: Some(SizeLimit::Unlimited),
            cpus: Some(1.5),
            ..ResourcesConfig::default()
        };
        let limits = config.limits(Some(16 * GIB)).unwrap();
        assert_eq!(limits.memory_max, None);
        assert_eq!(limits.swap_max, None);
        assert_eq!(limits.cpus, Some(1.5));
        let config = ResourcesConfig {
            memory_max: Some(SizeLimit::Bytes(ByteSize::mib(512))),
            memory_high: Some(ByteSize::mib(400)),
            swap_max: Some(SizeLimit::Bytes(ByteSize::gib(1))),
            ..ResourcesConfig::default()
        };
        let limits = config.limits(None).unwrap();
        assert_eq!(limits.memory_max, Some(512 << 20));
        assert_eq!(limits.memory_high, Some(400 << 20));
        assert_eq!(limits.swap_max, Some(GIB));
        limits.validate().unwrap();
    }

    #[test]
    fn validation_names_the_problem() {
        let small = ResourcesConfig {
            memory_max: Some(SizeLimit::Bytes(ByteSize::mib(256))),
            ..ResourcesConfig::default()
        };
        assert_eq!(
            small.validate(),
            Err(ResourcesError::MemoryMaxBelowFloor {
                value: ByteSize::mib(256),
            }),
        );
        let high_without_swap = ResourcesConfig {
            memory_high: Some(ByteSize::gib(1)),
            ..ResourcesConfig::default()
        };
        assert_eq!(
            high_without_swap.validate(),
            Err(ResourcesError::MemoryHighWithoutSwap),
        );
        let explicit_zero_swap = ResourcesConfig {
            swap_max: Some(SizeLimit::Bytes(ByteSize(0))),
            ..high_without_swap.clone()
        };
        assert_eq!(
            explicit_zero_swap.validate(),
            Err(ResourcesError::MemoryHighWithoutSwap),
        );
        let high_above_max = ResourcesConfig {
            memory_max: Some(SizeLimit::Bytes(ByteSize::gib(1))),
            memory_high: Some(ByteSize::gib(2)),
            swap_max: Some(SizeLimit::Unlimited),
            ..ResourcesConfig::default()
        };
        assert!(matches!(
            high_above_max.validate(),
            Err(ResourcesError::MemoryHighAboveMax { .. }),
        ));
        for (cpus, expected) in [
            (0.0, ResourcesError::InvalidCpus(0.0)),
            (-1.0, ResourcesError::InvalidCpus(-1.0)),
            (0.25, ResourcesError::CpusBelowFloor(0.25)),
        ] {
            let config = ResourcesConfig {
                cpus: Some(cpus),
                ..ResourcesConfig::default()
            };
            assert_eq!(config.validate(), Err(expected));
        }
        assert!(matches!(
            ResourcesConfig {
                cpus: Some(f32::NAN),
                ..ResourcesConfig::default()
            }
            .validate(),
            Err(ResourcesError::InvalidCpus(_)),
        ));
    }

    #[test]
    fn memory_high_is_checked_against_the_default_cap_too() {
        let config = ResourcesConfig {
            memory_high: Some(ByteSize::gib(6)),
            swap_max: Some(SizeLimit::Bytes(ByteSize::gib(1))),
            ..ResourcesConfig::default()
        };
        config.validate().unwrap();
        assert_eq!(
            config.limits(Some(8 * GIB)),
            Err(ResourcesError::MemoryHighAboveMax {
                high: ByteSize::gib(6),
                max: ByteSize::gib(4),
            }),
        );
        assert_eq!(
            config.limits(Some(16 * GIB)).unwrap().memory_high,
            Some(6 * GIB),
        );
    }

    #[test]
    fn reclaimed_bytes_never_underflow() {
        let record = ReclaimRecord {
            at: 0,
            memory_before: 100,
            memory_after: 150,
            vm_working_set_before: None,
            vm_working_set_after: None,
        };
        assert_eq!(record.reclaimed(), 0);
    }
}
