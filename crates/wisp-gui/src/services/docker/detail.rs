use std::{future::Future, pin::Pin};

use futures_util::Stream;

use super::api::{ApiError, EngineClock};
use crate::state::{logs::LogSource, resources::Protocol, timestamp::Timestamp};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogChunk {
    pub source: LogSource,
    pub bytes: Vec<u8>,
}

/// `GET /containers/{id}/logs?follow=1&timestamps=1` with these limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LogQuery {
    /// On the engine's clock; Docker takes whole seconds.
    pub since: Option<Timestamp>,
    /// The number of lines from the end; all lines when `None`.
    pub tail: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountKind {
    Bind,
    Volume,
    Tmpfs,
    Npipe,
    Other,
}

impl MountKind {
    pub fn parse(kind: &str) -> Self {
        match kind {
            "bind" => Self::Bind,
            "volume" => Self::Volume,
            "tmpfs" => Self::Tmpfs,
            "npipe" => Self::Npipe,
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bind => "bind",
            Self::Volume => "volume",
            Self::Tmpfs => "tmpfs",
            Self::Npipe => "npipe",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountPoint {
    pub kind: MountKind,
    pub name: Option<String>,
    /// The engine's view: a Linux path for binds.
    pub source: String,
    pub destination: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PublishedPort {
    pub container_port: u16,
    pub protocol: Protocol,
    pub host_ip: Option<String>,
    pub host_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContainerInspect {
    pub json: serde_json::Value,
    pub env: Vec<String>,
    pub mounts: Vec<MountPoint>,
    pub ports: Vec<PublishedPort>,
}

/// The counters of one `/containers/{id}/stats` sample; rates come from two samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatsSample {
    pub read: Option<Timestamp>,
    pub cpu_total: u64,
    pub system_cpu: u64,
    pub previous_cpu_total: u64,
    pub previous_system_cpu: u64,
    pub online_cpus: u32,
    /// Usage without the page cache, as `docker stats` shows it.
    pub memory_used: u64,
    pub memory_limit: u64,
    pub net_rx: u64,
    pub net_tx: u64,
    pub block_read: u64,
    pub block_write: u64,
    pub pids: u64,
}

pub type LogStream = Pin<Box<dyn Stream<Item = Result<LogChunk, ApiError>>>>;
pub type StatsStream = Pin<Box<dyn Stream<Item = Result<StatsSample, ApiError>>>>;

/// The Docker Engine API calls behind the container detail view. Implemented over bollard in
/// [`super::BollardApi`].
pub trait DockerDetail: EngineClock {
    fn inspect_container(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<ContainerInspect, ApiError>>;

    /// Follows the log; the stream ends when the container stops.
    fn logs(&self, id: &str, query: LogQuery) -> LogStream;

    /// One sample per second while the container runs.
    fn stats(&self, id: &str) -> StatsStream;
}
