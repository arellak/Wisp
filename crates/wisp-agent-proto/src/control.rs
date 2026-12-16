//! JSON messages on the control stream (stream 0).

use std::{
    collections::BTreeMap,
    fmt,
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    daemon::{DaemonChange, DaemonSettings},
    duration::millis,
    token::Token,
};

pub type RequestId = u64;

pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 6 };
pub const NETWORK_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 3 };
/// The first version whose agent answers a probe with a proof of the token instead of
/// expecting the token itself (GH-24).
pub const PROBE_PROOF_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 1 };
/// The first version whose agent answers `metrics` (GH-41); an older one ignores it.
pub const METRICS_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 2 };
/// The first version whose agent answers `watch_mounts` and `file_events` (GH-74).
pub const FILE_EVENTS_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 4 };

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    pub fn is_compatible_with(self, other: Self) -> bool {
        self.major == other.major
    }

    /// Same major and at least `feature`'s minor.
    pub fn supports(self, feature: Self) -> bool {
        self.is_compatible_with(feature) && self >= feature
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// wispd → agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    /// Sent once, right after the agent's `hello`. The agent then starts the engine.
    Config(Box<AgentConfig>),
    Request {
        id: RequestId,
        request: Request,
    },
}

/// agent → wispd.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessage {
    /// The first control message, right after the carrier magic.
    Hello(AgentHello),
    /// containerd and dockerd answer on their sockets.
    Ready(Ready),
    /// The engine could not be started. The agent keeps serving requests until `shutdown`.
    StartFailed {
        error: AgentError,
    },
    Response {
        id: RequestId,
        #[serde(flatten)]
        outcome: Outcome,
    },
    Event(Event),
    /// The last message before the agent exits.
    Exiting(Exit),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentHello {
    pub protocol_version: ProtocolVersion,
    pub agent_version: String,
    /// `/proc/sys/kernel/random/boot_id`: changes when the VM restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    /// `MemTotal` of the VM in bytes, the base of the default `memory_max` (ADR-012).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total: Option<u64>,
    /// The guest's IPv4 routes and addresses; wispd derives the host's address from them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<GuestNetwork>,
}

/// From `/proc/net/route` and `/proc/net/fib_trie`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuestNetwork {
    /// The gateway of the IPv4 default route with the lowest metric.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_gateway: Option<Ipv4Addr>,
    /// The guest's own addresses in the subnets on the default route's interface.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<Ipv4Addr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub protocol_version: ProtocolVersion,
    /// Data connections on vsock must present this token in their preamble.
    pub token: Token,
    /// The agent listens on `AF_VSOCK` `VMADDR_CID_ANY:<port>` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock_port: Option<u32>,
    #[serde(default)]
    pub engine: EngineSettings,
    /// Send guest route snapshots only to a host that requested them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watch_network: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct EngineSettings {
    /// `[docker.daemon]` from config.toml, merged with `daemon::merge`. Settings that touch
    /// a key Wisp owns make the start fail.
    pub daemon: DaemonSettings,
    pub limits: Limits,
    /// The Windows host's address as containers reach it (GH-28): dockerd's
    /// `host-gateway-ip`, unless `daemon` sets one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_gateway: Option<IpAddr>,
}

/// Cgroup limits for `/sys/fs/cgroup/wisp` (ADR-012). `None` means no limit (`max`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Limits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<u64>,
    /// `None` leaves swap unlimited; wispd sends `Some(0)` by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_max: Option<u64>,
    /// Containers only (`/wisp/containers`), and only with `swap_max > 0`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_high: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LimitsError {
    #[error("memory_high needs swap_max > 0; without swap it stalls the engine (ADR-012)")]
    HighWithoutSwap,
    #[error("memory_high must not exceed memory_max")]
    HighAboveMax,
    #[error("cpus must be a positive number")]
    InvalidCpus,
}

impl Limits {
    pub fn validate(&self) -> Result<(), LimitsError> {
        if self.memory_high.is_some() && !self.swap_max.is_none_or(|swap| swap > 0) {
            return Err(LimitsError::HighWithoutSwap);
        }
        if let (Some(high), Some(max)) = (self.memory_high, self.memory_max)
            && high > max
        {
            return Err(LimitsError::HighAboveMax);
        }
        if self
            .cpus
            .is_some_and(|cpus| !(cpus.is_finite() && cpus > 0.0))
        {
            return Err(LimitsError::InvalidCpus);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "name", content = "params", rename_all = "snake_case")]
pub enum Request {
    Health,
    FastTask(crate::task::TaskRequest),
    Stats,
    /// `/wisp`, every container cgroup and the VM's memory and load, in one read.
    Metrics,
    Reclaim(ReclaimMode),
    ApplyLimits(Limits),
    /// New `[docker.daemon]` settings for the running engine. The agent rewrites
    /// `daemon.json` and sends dockerd SIGHUP when every changed key is reloadable; otherwise
    /// it changes nothing and answers `restart`.
    ApplyDaemon(Box<DaemonSettings>),
    /// `FITRIM` on the filesystem that holds the engine data, so a sparse VHDX hands the freed
    /// blocks back to the host. Requests and streams keep flowing while it runs.
    Trim,
    /// Size and free space of the filesystem that holds the engine data.
    FsUsage,
    /// The bind sources on Windows drives that file events are bridged for. Replaces the
    /// previous set; an empty list releases everything.
    WatchMounts(MountSources),
    /// Paths under the watched sources that changed on Windows. The agent produces an inotify
    /// event for each one that exists, without changing its content or times.
    FileEvents(ChangedPaths),
    /// Stop dockerd (it stops containers), then containerd, then exit. The reply comes first;
    /// processes still running after `timeout` are killed.
    Shutdown {
        #[serde(rename = "timeout_ms", with = "millis")]
        timeout: Duration,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Result(Reply),
    Error(AgentError),
}

impl From<Result<Reply, AgentError>> for Outcome {
    fn from(result: Result<Reply, AgentError>) -> Self {
        match result {
            Ok(reply) => Self::Result(reply),
            Err(error) => Self::Error(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Ok,
    FastTask(crate::task::TaskResult),
    Health(Health),
    Stats(Stats),
    Metrics(Metrics),
    Reclaim(ReclaimReport),
    Daemon(DaemonChange),
    Trim(TrimReport),
    FsUsage(FsUsage),
    Mounts(MountsReport),
    FileEvents(FileEventsReport),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "payload", rename_all = "snake_case")]
pub enum Event {
    Log(LogLine),
    Network(GuestNetwork),
    /// Sent whenever a component changes state.
    Health(Health),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ready {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vsock_port: Option<u32>,
    pub health: Health,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<StartTimings>,
}

/// When the engine's start phases ended, in milliseconds after the agent received `config`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartTimings {
    /// cgroups and the guest environment are ready, containerd is spawned.
    pub prepared_ms: u64,
    pub containerd_ms: u64,
    pub dockerd_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub containerd: ComponentHealth,
    pub dockerd: ComponentHealth,
    pub versions: Versions,
}

impl Health {
    pub fn is_ready(&self) -> bool {
        self.containerd.state == ComponentState::Running
            && self.dockerd.state == ComponentState::Running
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ComponentHealth {
    pub state: ComponentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Restarts since the agent started.
    pub restarts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ComponentState {
    #[default]
    NotStarted,
    Starting,
    Running,
    /// Crashed; waiting for the backoff before the next start.
    Restarting,
    /// Crashed more than 5 times in 60 s; not restarted again.
    Failed,
    Stopping,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Versions {
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containerd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub source: LogSource,
    pub level: LogLevel,
    pub message: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogSource {
    Agent,
    Containerd,
    Dockerd,
}

impl LogSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Containerd => "containerd",
            Self::Dockerd => "dockerd",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReclaimMode {
    /// `memory.reclaim` of the unmapped page cache in `/wisp`, with `swappiness=0`.
    Light,
    /// `light`, then `/proc/sys/vm/compact_memory`. That is VM-wide, so an agent in a VM
    /// shared with other distros (WSL) refuses it with `unsupported`.
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimReport {
    pub mode: ReclaimMode,
    /// 0 when there was too little reclaimable cache to bother.
    pub requested_bytes: u64,
    pub memory_before: u64,
    pub memory_after: u64,
    pub compacted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub memory: MemoryStats,
    pub cpu: CpuStats,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<DiskStats>,
}

/// From `/wisp`'s `memory.current`, `memory.max`, `memory.stat` and `memory.events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryStats {
    pub current: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    pub anon: u64,
    pub file: u64,
    pub file_mapped: u64,
    pub oom: u64,
    /// Every kill in `/wisp` and below, container limits included.
    pub oom_kill: u64,
    /// `oom` of `memory.events.local`: how often `/wisp`'s own `memory.max` ran out (GH-308).
    /// `None` when the kernel has no local events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_oom: Option<u64>,
}

/// From `/wisp`'s `cpu.stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CpuStats {
    pub usage_usec: u64,
    pub nr_throttled: u64,
    pub throttled_usec: u64,
}

/// One reading for wispd's resource monitor. Counters are cumulative; wispd turns them into rates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    /// The agent's monotonic clock when it read the counters, so rates do not depend on the
    /// carrier's latency.
    pub at_usec: u64,
    pub vm: VmMetrics,
    /// `/wisp`: the engine and all containers.
    pub engine: CgroupMetrics,
    pub containers: Vec<ContainerMetrics>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct VmMetrics {
    pub mem_total: u64,
    pub mem_available: u64,
    /// Online CPUs of the VM.
    pub cpus: u32,
    /// `/proc/loadavg`: 1, 5 and 15 minutes.
    pub load: [f64; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CgroupMetrics {
    pub memory: CgroupMemory,
    /// `usage_usec` of `cpu.stat`.
    pub cpu_usage_usec: u64,
    /// Summed over all devices of `io.stat`.
    pub io: IoBytes,
    /// `pids.current`.
    pub pids: u64,
    /// The inode of the cgroup's directory. The kernel gives every new cgroup a new one, so a
    /// container that restarted between two readings shows a different id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CgroupMemory {
    pub current: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    pub anon: u64,
    pub file: u64,
    /// Docker reports `current - inactive_file` as a container's memory usage.
    pub inactive_file: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct IoBytes {
    pub read: u64,
    pub write: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerMetrics {
    /// The full container id: the name of its cgroup under `/wisp/containers`.
    pub id: String,
    /// From dockerd's `config.v2.json`, without the leading `/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub usage: CgroupMetrics,
    /// All interfaces of the container's network namespace except `lo`; `None` when it shares
    /// the VM's namespace (`--network host`) or has no process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<NetBytes>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct NetBytes {
    pub rx: u64,
    pub tx: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskStats {
    pub path: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrimReport {
    pub path: String,
    /// What the kernel reports: every free range it passed down, which after a fresh mount is
    /// all free space. The host file shrinks by much less.
    pub trimmed_bytes: u64,
    #[serde(rename = "elapsed_ms", with = "millis")]
    pub elapsed: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsUsage {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSources {
    /// Absolute guest paths, such as `/mnt/c/src/app`.
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedPaths {
    /// Absolute guest paths under a watched source.
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountsReport {
    /// Directories the agent holds open under all sources.
    pub pinned: u32,
    /// The directory limit was reached; deeper directories get no events.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEventsReport {
    pub touched: u32,
    /// Paths that no longer exist, or that are not under a watched source.
    pub skipped: u32,
    pub failed: u32,
    pub pinned: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exit {
    pub reason: ExitReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    /// A `shutdown` request.
    Shutdown,
    /// The control channel reached EOF.
    HostClosed,
    /// SIGTERM or SIGINT.
    Signal,
    Fatal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message} ({code})")]
pub struct AgentError {
    pub code: AgentErrorCode,
    pub message: String,
    /// The issue that implements the missing part, for `not_implemented`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u32>,
}

impl AgentError {
    pub fn new(code: AgentErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            issue: None,
        }
    }

    pub fn not_implemented(what: &str, issue: u32) -> Self {
        Self {
            code: AgentErrorCode::NotImplemented,
            message: format!("{what} is not implemented yet (GH-{issue})"),
            issue: Some(issue),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentErrorCode {
    InvalidArgument,
    /// The request needs a running engine or a `config` first.
    NotReady,
    NotImplemented,
    /// Not available on this kernel or platform (e.g. no cgroup v2 controller).
    Unsupported,
    Io,
    Protocol,
    Internal,
}

impl fmt::Display for AgentErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::InvalidArgument => "invalid_argument",
            Self::NotReady => "not_ready",
            Self::NotImplemented => "not_implemented",
            Self::Unsupported => "unsupported",
            Self::Io => "io",
            Self::Protocol => "protocol",
            Self::Internal => "internal",
        };
        f.write_str(text)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::token::TOKEN_LEN;

    #[test]
    fn log_source_names_match_the_wire() {
        for source in [LogSource::Agent, LogSource::Containerd, LogSource::Dockerd] {
            assert_eq!(json!(source), json!(source.as_str()));
        }
    }

    fn health() -> Health {
        Health {
            containerd: ComponentHealth {
                state: ComponentState::Running,
                pid: Some(10),
                restarts: 0,
                last_exit: None,
            },
            dockerd: ComponentHealth {
                state: ComponentState::Restarting,
                pid: None,
                restarts: 2,
                last_exit: Some("signal 9".to_owned()),
            },
            versions: Versions {
                agent: "0.1.0".to_owned(),
                dockerd: Some("29.10.2".to_owned()),
                containerd: Some("v2.2.1".to_owned()),
            },
        }
    }

    fn round_trip<T>(value: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + fmt::Debug,
    {
        let json = serde_json::to_string(value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(&back, value, "{json}");
    }

    #[test]
    fn host_messages_round_trip() {
        let daemon = DaemonSettings {
            registry_mirrors: Some(vec!["https://m.example".to_owned()]),
            ..DaemonSettings::default()
        };
        round_trip(&HostMessage::Config(Box::new(AgentConfig {
            protocol_version: PROTOCOL_VERSION,
            watch_network: true,
            token: Token::from_bytes([1; TOKEN_LEN]),
            vsock_port: Some(0x1234_5678),
            engine: EngineSettings {
                daemon,
                limits: Limits {
                    memory_max: Some(2 << 30),
                    swap_max: Some(0),
                    memory_high: None,
                    cpus: Some(2.5),
                },
                host_gateway: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 208, 1))),
            },
        })));
        for request in [
            Request::Health,
            Request::FastTask(crate::task::TaskRequest::Prune {}),
            Request::Stats,
            Request::Metrics,
            Request::Reclaim(ReclaimMode::Full),
            Request::ApplyLimits(Limits::default()),
            Request::ApplyDaemon(Box::default()),
            Request::Trim,
            Request::FsUsage,
            Request::WatchMounts(MountSources {
                sources: vec!["/mnt/c/src/app".to_owned()],
            }),
            Request::FileEvents(ChangedPaths {
                paths: vec!["/mnt/c/src/app/index.js".to_owned()],
            }),
            Request::Shutdown {
                timeout: Duration::from_secs(20),
            },
        ] {
            round_trip(&HostMessage::Request { id: 7, request });
        }
    }

    #[test]
    fn old_configs_never_enable_network_events() {
        let old = AgentConfig {
            protocol_version: METRICS_VERSION,
            token: Token::from_bytes([1; TOKEN_LEN]),
            vsock_port: None,
            engine: EngineSettings::default(),
            watch_network: false,
        };
        assert!(!old.protocol_version.supports(NETWORK_VERSION));
        let wire = serde_json::to_value(&old).unwrap();
        assert!(wire.get("watch_network").is_none());
        assert_eq!(serde_json::from_value::<AgentConfig>(wire).unwrap(), old);
    }

    #[test]
    fn hello_carries_the_guest_network_and_old_hellos_still_parse() {
        let hello = AgentHello {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "0.1.0".to_owned(),
            boot_id: None,
            mem_total: None,
            network: Some(GuestNetwork {
                default_gateway: Some(Ipv4Addr::new(192, 168, 208, 1)),
                addresses: vec![Ipv4Addr::new(192, 168, 210, 79)],
            }),
        };
        round_trip(&AgentMessage::Hello(hello.clone()));
        round_trip(&AgentMessage::Event(Event::Network(
            hello.network.clone().unwrap(),
        )));
        assert_eq!(
            serde_json::to_value(&hello.network).unwrap(),
            json!({"default_gateway": "192.168.208.1", "addresses": ["192.168.210.79"]}),
        );
        let old: AgentMessage = serde_json::from_value(json!({
            "type": "hello",
            "protocol_version": {"major": 1, "minor": 1},
            "agent_version": "0.1.0",
        }))
        .unwrap();
        let AgentMessage::Hello(old) = old else {
            panic!("not a hello");
        };
        assert_eq!(old.network, None);
    }

    #[test]
    fn agent_messages_round_trip() {
        round_trip(&AgentMessage::Ready(Ready {
            vsock_port: None,
            health: health(),
            timings: None,
        }));
        round_trip(&AgentMessage::Ready(Ready {
            vsock_port: Some(4),
            health: health(),
            timings: Some(StartTimings {
                prepared_ms: 20,
                containerd_ms: 230,
                dockerd_ms: 1100,
            }),
        }));
        round_trip(&AgentMessage::Response {
            id: 3,
            outcome: Outcome::Error(AgentError::not_implemented("x", 39)),
        });
        round_trip(&AgentMessage::Response {
            id: 4,
            outcome: Outcome::Result(Reply::Stats(Stats {
                memory: MemoryStats::default(),
                cpu: CpuStats::default(),
                disk: None,
            })),
        });
        round_trip(&AgentMessage::Response {
            id: 8,
            outcome: Outcome::Result(Reply::Metrics(Metrics {
                at_usec: 12_000_000,
                vm: VmMetrics {
                    mem_total: 8 << 30,
                    mem_available: 6 << 30,
                    cpus: 8,
                    load: [0.5, 0.25, 0.0],
                },
                engine: CgroupMetrics::default(),
                containers: vec![ContainerMetrics {
                    id: "ab".repeat(32),
                    name: Some("web".to_owned()),
                    usage: CgroupMetrics {
                        memory: CgroupMemory {
                            current: 1 << 20,
                            max: Some(1 << 30),
                            ..CgroupMemory::default()
                        },
                        cpu_usage_usec: 5,
                        io: IoBytes { read: 1, write: 2 },
                        pids: 3,
                        cgroup_id: Some(4242),
                    },
                    net: Some(NetBytes { rx: 10, tx: 20 }),
                }],
            })),
        });
        round_trip(&AgentMessage::Response {
            id: 5,
            outcome: Outcome::Result(Reply::Trim(TrimReport {
                path: "/".to_owned(),
                trimmed_bytes: 1 << 40,
                elapsed: Duration::from_millis(850),
            })),
        });
        round_trip(&AgentMessage::Response {
            id: 6,
            outcome: Outcome::Result(Reply::FsUsage(FsUsage {
                total_bytes: 1 << 40,
                used_bytes: 1 << 30,
                available_bytes: (1 << 40) - (1 << 31),
            })),
        });
        round_trip(&AgentMessage::Response {
            id: 9,
            outcome: Outcome::Result(Reply::Mounts(MountsReport {
                pinned: 12,
                truncated: true,
            })),
        });
        round_trip(&AgentMessage::Response {
            id: 10,
            outcome: Outcome::Result(Reply::FileEvents(FileEventsReport {
                touched: 2,
                skipped: 1,
                failed: 0,
                pinned: 1,
            })),
        });
        round_trip(&AgentMessage::Event(Event::Log(LogLine {
            source: LogSource::Dockerd,
            level: LogLevel::Warn,
            message: "hi".to_owned(),
            fields: BTreeMap::from([("module".to_owned(), "grpc".to_owned())]),
        })));
        round_trip(&AgentMessage::Exiting(Exit {
            reason: ExitReason::Shutdown,
            error: None,
        }));
    }

    #[test]
    fn wire_shape_is_stable() {
        let shutdown = HostMessage::Request {
            id: 1,
            request: Request::Shutdown {
                timeout: Duration::from_millis(1500),
            },
        };
        assert_eq!(
            serde_json::to_value(&shutdown).unwrap(),
            json!({"type": "request", "id": 1, "request": {"name": "shutdown", "params": {"timeout_ms": 1500}}}),
        );
        let health = HostMessage::Request {
            id: 2,
            request: Request::Health,
        };
        assert_eq!(
            serde_json::to_value(&health).unwrap(),
            json!({"type": "request", "id": 2, "request": {"name": "health"}}),
        );
        let ok = AgentMessage::Response {
            id: 2,
            outcome: Outcome::Result(Reply::Ok),
        };
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            json!({"type": "response", "id": 2, "result": "ok"}),
        );
        let apply = HostMessage::Request {
            id: 3,
            request: Request::ApplyDaemon(Box::new(DaemonSettings {
                debug: Some(true),
                ..DaemonSettings::default()
            })),
        };
        assert_eq!(
            serde_json::to_value(&apply).unwrap(),
            json!({"type": "request", "id": 3, "request": {"name": "apply_daemon", "params": {"debug": true}}}),
        );
        let applied = AgentMessage::Response {
            id: 3,
            outcome: Outcome::Result(Reply::Daemon(DaemonChange {
                mode: crate::daemon::ApplyMode::Reload,
                changed: vec!["debug".to_owned()],
            })),
        };
        assert_eq!(
            serde_json::to_value(&applied).unwrap(),
            json!({"type": "response", "id": 3, "result": {"daemon": {"mode": "reload", "changed": ["debug"]}}}),
        );
        round_trip(&applied);
        let events = HostMessage::Request {
            id: 4,
            request: Request::FileEvents(ChangedPaths {
                paths: vec!["/mnt/c/app/a.js".to_owned()],
            }),
        };
        assert_eq!(
            serde_json::to_value(&events).unwrap(),
            json!({"type": "request", "id": 4, "request": {"name": "file_events", "params": {"paths": ["/mnt/c/app/a.js"]}}}),
        );
        let watch = HostMessage::Request {
            id: 5,
            request: Request::WatchMounts(MountSources::default()),
        };
        assert_eq!(
            serde_json::to_value(&watch).unwrap(),
            json!({"type": "request", "id": 5, "request": {"name": "watch_mounts", "params": {"sources": []}}}),
        );
    }

    #[test]
    fn limits_validation() {
        Limits::default().validate().unwrap();
        let high_no_swap = Limits {
            memory_high: Some(1 << 30),
            swap_max: Some(0),
            ..Limits::default()
        };
        assert_eq!(high_no_swap.validate(), Err(LimitsError::HighWithoutSwap));
        let high_above_max = Limits {
            memory_high: Some(4 << 30),
            memory_max: Some(2 << 30),
            swap_max: Some(1 << 30),
            cpus: None,
        };
        assert_eq!(high_above_max.validate(), Err(LimitsError::HighAboveMax));
        let cpus = Limits {
            cpus: Some(0.0),
            ..Limits::default()
        };
        assert_eq!(cpus.validate(), Err(LimitsError::InvalidCpus));
    }

    #[test]
    fn health_readiness() {
        let mut h = health();
        assert!(!h.is_ready());
        h.dockerd.state = ComponentState::Running;
        assert!(h.is_ready());
    }
}
