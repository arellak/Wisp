use std::{future::Future, path::Path};

use super::{api::ApiError, control::PruneReport};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VolumeSpec {
    pub name: String,
    pub driver: String,
    pub labels: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkSpec {
    pub name: String,
    pub subnet: Option<String>,
    pub gateway: Option<String>,
    pub internal: bool,
    pub labels: Vec<(String, String)>,
}

/// What `docker volume prune` removes: only anonymous volumes by default, all unused ones
/// with `--all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumePrune {
    Anonymous,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VolumeDetail {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
    pub scope: String,
    pub created: String,
    pub labels: Vec<(String, String)>,
    pub options: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IpamPool {
    pub subnet: String,
    pub gateway: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkEndpoint {
    pub container: String,
    pub ipv4: String,
    pub ipv6: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkDetail {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub created: String,
    pub internal: bool,
    pub attachable: bool,
    pub ipv6: bool,
    pub pools: Vec<IpamPool>,
    pub labels: Vec<(String, String)>,
    pub endpoints: Vec<NetworkEndpoint>,
}

/// The Docker Engine API calls behind the Volumes and Networks pages. Implemented over bollard
/// in [`super::BollardApi`].
pub trait DockerObjects {
    fn create_volume(&self, spec: &VolumeSpec) -> impl Future<Output = Result<(), ApiError>>;

    fn remove_volume(&self, name: &str) -> impl Future<Output = Result<(), ApiError>>;

    fn prune_volumes(
        &self,
        scope: VolumePrune,
    ) -> impl Future<Output = Result<PruneReport, ApiError>>;

    /// `docker system df -v` for volumes: it walks every volume, so it runs only on request.
    fn volume_sizes(&self) -> impl Future<Output = Result<Vec<(String, i64)>, ApiError>>;

    fn inspect_volume(&self, name: &str) -> impl Future<Output = Result<VolumeDetail, ApiError>>;

    fn clone_volume(
        &self,
        source: &str,
        target: &str,
    ) -> impl Future<Output = Result<u64, ApiError>>;

    /// Empties the volume if it still has the creation time `created` and no container uses it.
    fn empty_volume(&self, name: &str, created: &str)
    -> impl Future<Output = Result<(), ApiError>>;

    /// Writes the volume's files as a tar archive to `path`, replacing a file there only with
    /// `replace`; returns the bytes written.
    fn export_volume(
        &self,
        name: &str,
        path: &Path,
        replace: bool,
    ) -> impl Future<Output = Result<u64, ApiError>>;

    /// Unpacks the tar archive at `path` into the volume, creating it when it does not exist;
    /// returns the bytes read.
    fn import_volume(&self, name: &str, path: &Path)
    -> impl Future<Output = Result<u64, ApiError>>;

    fn create_network(&self, spec: &NetworkSpec) -> impl Future<Output = Result<(), ApiError>>;

    fn remove_network(&self, id: &str) -> impl Future<Output = Result<(), ApiError>>;

    /// Returns the number of networks removed.
    fn prune_networks(&self) -> impl Future<Output = Result<usize, ApiError>>;

    fn inspect_network(&self, id: &str) -> impl Future<Output = Result<NetworkDetail, ApiError>>;
}
