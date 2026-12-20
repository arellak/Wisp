use std::{future::Future, pin::Pin, time::SystemTime};

use futures_util::Stream;

use super::events::DockerEvent;
use crate::state::resources::{Container, Image, Network, Snapshot, Volume};

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error(
        "GPU access requires an NVIDIA GPU with its Windows driver for WSL, or a Linux engine with the NVIDIA container runtime. Clear NVIDIA GPU to run without it."
    )]
    NoNvidiaRuntime,
    #[error(transparent)]
    Docker(#[from] bollard::errors::Error),
    #[error("the Docker events stream ended")]
    StreamEnded,
    #[error(
        "Docker stopped responding. The request may still complete. Check the container state before retrying."
    )]
    ShutdownUnconfirmed,
    #[error("The destination volume already exists or changed. Choose a new name.")]
    VolumeConflict,
    #[error(
        "The volume changed during setup. Refresh the volume list and check the selection before retrying."
    )]
    VolumeChanged,
    #[error(
        "A container still uses this volume. Remove the containers listed under Containers first; stopped containers count too."
    )]
    VolumeInUse,
    #[error(
        "Only plain local volumes can be emptied. This volume uses a driver or driver options that keep its data outside the engine."
    )]
    VolumeNotEmptiable,
    #[error("cannot encode the engine's answer: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cannot {action} {}: {source}", path.display())]
    File {
        action: &'static str,
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// The engine's clock. The VM clock can lag behind Windows (#86), so anything sent to the engine
/// as a point in time is taken from here, not from [`SystemTime::now`].
pub trait EngineClock {
    fn engine_time(&self) -> impl Future<Output = Result<SystemTime, ApiError>>;
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<DockerEvent, ApiError>>>>;

/// The Docker Engine API calls the GUI makes. Implemented over bollard in [`super::BollardApi`].
pub trait DockerApi: EngineClock {
    /// Lists all containers, or only those with the given IDs.
    fn containers(
        &self,
        ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<Container>, ApiError>>;

    fn images(&self) -> impl Future<Output = Result<Vec<Image>, ApiError>>;

    fn volumes(&self) -> impl Future<Output = Result<Vec<Volume>, ApiError>>;

    fn networks(&self) -> impl Future<Output = Result<Vec<Network>, ApiError>>;

    /// Streams container, image, volume and network events, replaying those since `since`, a time
    /// on the engine's clock.
    fn events(&self, since: SystemTime) -> EventStream;
}

pub async fn snapshot(api: &impl DockerApi) -> Result<Snapshot, ApiError> {
    let (containers, images, volumes, networks) = tokio::try_join!(
        api.containers(None),
        api.images(),
        api.volumes(),
        api.networks(),
    )?;
    Ok(Snapshot {
        containers,
        images,
        volumes,
        networks,
    })
}
