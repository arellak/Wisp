use std::{future::Future, pin::Pin};

use futures_util::Stream;

use super::api::ApiError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerOp {
    Start,
    Stop,
    Restart,
    Pause,
    Unpause,
    Remove { volumes: bool },
}

impl ContainerOp {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Pause => "pause",
            Self::Unpause => "resume",
            Self::Remove { .. } => "remove",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneScope {
    Dangling,
    Unused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PruneReport {
    pub deleted: usize,
    pub reclaimed: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullMessage {
    pub id: Option<String>,
    pub status: String,
    pub current: Option<i64>,
    pub total: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PortProtocol {
    Tcp,
    Udp,
    Sctp,
}

impl PortProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Sctp => "sctp",
        }
    }
}

/// One `-p` flag: `[ip:][host_port:]container_port[/protocol]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSpec {
    pub host_ip: Option<String>,
    pub host_port: Option<u16>,
    pub container_port: u16,
    pub protocol: PortProtocol,
}

impl PortSpec {
    /// The key the Docker API uses in `ExposedPorts` and `PortBindings`, e.g. `80/tcp`.
    pub fn key(&self) -> String {
        format!("{}/{}", self.container_port, self.protocol.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RestartPolicy {
    #[default]
    No,
    Always,
    UnlessStopped,
    OnFailure,
}

impl RestartPolicy {
    pub const ALL: [Self; 4] = [Self::No, Self::Always, Self::UnlessStopped, Self::OnFailure];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Always => "always",
            Self::UnlessStopped => "unless-stopped",
            Self::OnFailure => "on-failure",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvidiaGpu {
    All,
    Index(u32),
}

/// What `docker run -d` sends for the flags the Run dialog offers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunSpec {
    pub gpu: Option<NvidiaGpu>,
    pub image: String,
    pub name: Option<String>,
    pub ports: Vec<PortSpec>,
    pub env: Vec<String>,
    /// `-v source:target[:options]`, sent verbatim like the CLI does.
    pub binds: Vec<String>,
    /// `-v /target`: anonymous volumes.
    pub volumes: Vec<String>,
    pub restart: RestartPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLayer {
    pub created: i64,
    pub created_by: String,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImageDetail {
    pub id: String,
    pub layers: Vec<ImageLayer>,
    pub labels: Vec<(String, String)>,
}

pub type PullStream = Pin<Box<dyn Stream<Item = Result<PullMessage, ApiError>>>>;

/// The Docker Engine API calls behind the GUI's actions. Implemented over bollard in
/// [`super::BollardApi`].
pub trait DockerControl {
    fn container(&self, id: &str, op: ContainerOp) -> impl Future<Output = Result<(), ApiError>>;

    /// Removes a tag, or the image when `reference` is an ID or its last tag.
    fn remove_image(
        &self,
        reference: &str,
        force: bool,
    ) -> impl Future<Output = Result<(), ApiError>>;

    fn tag_image(
        &self,
        source: &str,
        repository: &str,
        tag: &str,
    ) -> impl Future<Output = Result<(), ApiError>>;

    fn prune_images(
        &self,
        scope: PruneScope,
    ) -> impl Future<Output = Result<PruneReport, ApiError>>;

    /// `reference` carries a tag or digest; without one the engine would pull every tag.
    fn pull(&self, reference: &str) -> PullStream;

    /// Creates and starts a container; returns its ID.
    fn run(&self, spec: &RunSpec) -> impl Future<Output = Result<String, ApiError>>;

    fn inspect_image(&self, reference: &str)
    -> impl Future<Output = Result<ImageDetail, ApiError>>;
}
