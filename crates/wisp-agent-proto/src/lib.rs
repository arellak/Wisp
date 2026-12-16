//! Wire protocol between wispd and `wisp-agent` (ADR-011). Sans-I/O: callers own the sockets.
//! The format is described in `docs/agent-protocol.md`.

pub mod control;
pub mod daemon;
mod duration;
mod hmac;
pub mod mux;
pub mod preamble;
pub mod task;
mod token;
pub mod udp;

pub use control::{
    AgentConfig, AgentError, AgentErrorCode, AgentHello, AgentMessage, CgroupMemory, CgroupMetrics,
    ChangedPaths, ComponentHealth, ComponentState, ContainerMetrics, CpuStats, DiskStats,
    EngineSettings, Event, Exit, ExitReason, FILE_EVENTS_VERSION, FileEventsReport, FsUsage,
    GuestNetwork, Health, HostMessage, IoBytes, Limits, LimitsError, LogLevel, LogLine, LogSource,
    METRICS_VERSION, MemoryStats, Metrics, MountSources, MountsReport, NETWORK_VERSION, NetBytes,
    Outcome, PROBE_PROOF_VERSION, PROTOCOL_VERSION, ProtocolVersion, Ready, ReclaimMode,
    ReclaimReport, Reply, Request, RequestId, StartTimings, Stats, TrimReport, Versions, VmMetrics,
};
pub use daemon::{ApplyMode, DaemonChange, DaemonConfigError, DaemonSettings, OwnedKey};
pub use mux::{
    CARRIER_MAGIC, Frame, FrameDecoder, FrameHeader, FrameKind, HEADER_LEN, INITIAL_WINDOW,
    MAX_DATA_LEN, MAX_PAYLOAD_LEN, MuxError, ResetCode, StreamId, Target, check_magic,
};
pub use preamble::{
    PREAMBLE_LEN, PREAMBLE_MAGIC, PROBE_ACK_MAGIC, PROBE_NONCE_LEN, Preamble, PreambleError,
    PreambleKind, ProbeAck, ProbeError, ProbeNonce, ProbeProof,
};
pub use token::{ParseTokenError, TOKEN_LEN, Token};
pub use udp::{MAX_DATAGRAM, UDP_HEADER_LEN, UdpFrameError, UdpHeader, encode_datagram};
