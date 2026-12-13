use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use bollard::{
    Docker,
    models::{
        ContainerInspectResponse, ContainerSummary, ContainerSummaryStateEnum, ImageInspect,
        ImageSummary, SystemInfo, SystemVersion,
    },
    query_parameters::{
        InspectContainerOptions, InspectImageOptions, InspectNetworkOptions,
        ListContainersOptionsBuilder, ListImagesOptions, ListVolumesOptions, RemoveImageOptions,
    },
};
use tracing::debug;

use crate::{
    MIGRATION_LABEL,
    containers::{self, ContainerSkip, Recreation, Spec},
    endpoint::Host,
    error::MigrateError,
    inventory::{Container, EngineInfo, Image, Inventory, Volume, volume_sizes},
};

const API_TIMEOUT: Duration = Duration::from_secs(120);
/// `/images/load` answers only after it read the whole upload, so streams get no deadline.
const STREAM_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 3600);

/// One Docker engine, the source or the target. Requests are unversioned, so an old engine
/// such as Docker Desktop 4.26 (API 1.43) answers in its own version.
#[derive(Debug, Clone)]
pub struct Engine {
    host: Host,
    pub(crate) api: Docker,
    pub(crate) streams: Docker,
}

impl Engine {
    pub fn connect(host: &Host) -> Result<Self, MigrateError> {
        let docker = Docker::connect_with_host(&host.to_string()).map_err(|source| {
            MigrateError::Connect {
                host: host.to_string(),
                source,
            }
        })?;
        Ok(Self {
            host: host.clone(),
            api: docker.clone().with_timeout(API_TIMEOUT),
            streams: docker.with_timeout(STREAM_TIMEOUT),
        })
    }

    pub fn host(&self) -> &Host {
        &self.host
    }

    pub(crate) fn api_error(
        &self,
        action: impl Into<String>,
    ) -> impl FnOnce(bollard::errors::Error) -> MigrateError {
        let host = self.host.to_string();
        let action = action.into();
        move |source| MigrateError::Api {
            host,
            action,
            source,
        }
    }

    pub async fn info(&self) -> Result<EngineInfo, MigrateError> {
        let info = self
            .api
            .info()
            .await
            .map_err(|source| MigrateError::Connect {
                host: self.host.to_string(),
                source,
            })?;
        let version = self
            .api
            .version()
            .await
            .map_err(self.api_error("read the version"))?;
        Ok(engine_info(info, version))
    }

    pub async fn inventory(&self) -> Result<Inventory, MigrateError> {
        let info = self.info().await?;
        debug!(host = %self.host, "list images, volumes and containers");
        let images = self
            .api
            .list_images(Some(ListImagesOptions::default()))
            .await
            .map_err(self.api_error("list images"))?
            .into_iter()
            .map(image)
            .collect();
        let volumes = self
            .api
            .list_volumes(Some(ListVolumesOptions::default()))
            .await
            .map_err(self.api_error("list volumes"))?
            .volumes
            .unwrap_or_default();
        let sizes = match self.host.raw_get("/system/df?type=volume&verbose=1").await {
            Ok(body) => serde_json::from_slice(&body)
                .map(|df| volume_sizes(&df))
                .unwrap_or_default(),
            Err(error) => {
                debug!(%error, "volume sizes are unknown");
                BTreeMap::new()
            }
        };
        let volumes = volumes
            .into_iter()
            .map(|v| Volume {
                size: sizes.get(&v.name).copied(),
                name: v.name,
                driver: v.driver,
                labels: v.labels.into_iter().collect(),
                options: v.options.into_iter().collect(),
                created_at: v.created_at,
            })
            .collect();
        let mut containers: Vec<Container> = self
            .api
            .list_containers(Some(ListContainersOptionsBuilder::new().all(true).build()))
            .await
            .map_err(self.api_error("list containers"))?
            .into_iter()
            .filter_map(container)
            .collect();
        for container in containers.iter_mut().filter(|c| c.is_standalone()) {
            container.recreation = Some(self.recreation(&container.id).await);
        }
        Ok(Inventory {
            info,
            images,
            volumes,
            containers,
        })
    }

    pub async fn inspect_image(
        &self,
        reference: &str,
    ) -> Result<Option<ImageInspect>, MigrateError> {
        match self
            .api
            .inspect_image(reference, None::<InspectImageOptions>)
            .await
        {
            Ok(image) => Ok(Some(image)),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(source) => Err(self.api_error(format!("inspect image {reference}"))(source)),
        }
    }

    pub async fn inspect_container(
        &self,
        id: &str,
    ) -> Result<ContainerInspectResponse, MigrateError> {
        self.api
            .inspect_container(id, None::<InspectContainerOptions>)
            .await
            .map_err(self.api_error(format!("inspect container {id}")))
    }

    /// Whether a standalone container can be recreated elsewhere; reading is all it does.
    async fn recreation(&self, id: &str) -> Recreation {
        let spec = async {
            let inspect = self.inspect_container(id).await?;
            let image = match inspect.image.as_deref() {
                Some(image) => self.inspect_image(image).await?.and_then(|i| i.config),
                None => None,
            };
            Ok::<_, MigrateError>(containers::spec(&inspect, image.as_ref()))
        };
        match spec.await {
            Ok(spec) => Spec::recreation(&spec),
            Err(error) => Recreation::Impossible {
                reason: ContainerSkip::Unreadable {
                    error: error.to_string(),
                },
            },
        }
    }

    pub async fn has_network(&self, name: &str) -> Result<bool, MigrateError> {
        match self
            .api
            .inspect_network(name, None::<InspectNetworkOptions>)
            .await
        {
            Ok(_) => Ok(true),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(false),
            Err(source) => Err(self.api_error(format!("inspect network {name}"))(source)),
        }
    }

    pub async fn inspect_volume(
        &self,
        name: &str,
    ) -> Result<Option<bollard::models::Volume>, MigrateError> {
        match self.api.inspect_volume(name).await {
            Ok(volume) => Ok(Some(volume)),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(source) => Err(self.api_error(format!("inspect volume {name}"))(source)),
        }
    }

    /// Removes helper containers and images that an interrupted run left behind.
    pub async fn remove_helpers(&self) -> Result<usize, MigrateError> {
        let filters = HashMap::from([("label".to_owned(), vec![MIGRATION_LABEL.to_owned()])]);
        let helpers = self
            .api
            .list_containers(Some(
                ListContainersOptionsBuilder::new()
                    .all(true)
                    .filters(&filters)
                    .build(),
            ))
            .await
            .map_err(self.api_error("list helper containers"))?;
        let mut removed = 0;
        for id in helpers.into_iter().filter_map(|c| c.id) {
            self.remove_container(&id).await?;
            removed += 1;
        }
        let images = self
            .api
            .list_images(Some(ListImagesOptions {
                filters: Some(filters),
                ..ListImagesOptions::default()
            }))
            .await
            .map_err(self.api_error("list helper images"))?;
        for image in images {
            self.remove_image(&image.id).await?;
            removed += 1;
        }
        Ok(removed)
    }

    /// `v=true` removes only the anonymous volumes the container itself caused; moby keeps
    /// every volume mounted by name, which the copied volume always is.
    pub(crate) async fn remove_container(&self, id: &str) -> Result<(), MigrateError> {
        match self
            .api
            .remove_container(id, Some(wisp_volume_helper::remove_options()))
            .await
        {
            Ok(())
            | Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            Err(source) => Err(self.api_error(format!("remove helper container {id}"))(
                source,
            )),
        }
    }

    pub(crate) async fn remove_image(&self, reference: &str) -> Result<(), MigrateError> {
        self.api
            .remove_image(reference, None::<RemoveImageOptions>, None)
            .await
            .map(drop)
            .map_err(self.api_error(format!("remove helper image {reference}")))
    }
}

fn engine_info(info: SystemInfo, version: SystemVersion) -> EngineInfo {
    let containerd_store = info.driver_status.iter().flatten().any(|pair| {
        pair.iter()
            .any(|value| value.contains("io.containerd.snapshotter"))
    }) || info
        .driver
        .as_deref()
        .is_some_and(|driver| driver.starts_with("overlayfs") || driver == "stargz");
    EngineInfo {
        id: info.id.unwrap_or_default(),
        name: info.name.unwrap_or_default(),
        operating_system: info.operating_system.unwrap_or_default(),
        os_type: info.os_type.unwrap_or_default(),
        server_version: info.server_version.unwrap_or_default(),
        api_version: version.api_version.unwrap_or_default(),
        arch: version.arch.unwrap_or_default(),
        containerd_store,
    }
}

fn image(summary: ImageSummary) -> Image {
    Image {
        id: summary.id,
        repo_tags: summary.repo_tags,
        repo_digests: summary.repo_digests,
        size: u64::try_from(summary.size).unwrap_or_default(),
        labels: summary.labels.into_iter().collect(),
    }
}

/// A container labelled as a migration helper is Wisp's own, left by an interrupted run, and
/// never something to recreate or to count as a volume's user (GH-279).
fn container(summary: ContainerSummary) -> Option<Container> {
    if summary
        .labels
        .as_ref()
        .is_some_and(|labels| labels.contains_key(MIGRATION_LABEL))
    {
        return None;
    }
    let id = summary.id?;
    let name = summary.names.iter().flatten().next().map_or_else(
        || id.chars().take(12).collect(),
        |n| n.trim_start_matches('/').to_owned(),
    );
    Some(Container {
        name,
        image: summary.image.unwrap_or_default(),
        running: matches!(
            summary.state,
            Some(
                ContainerSummaryStateEnum::RUNNING
                    | ContainerSummaryStateEnum::PAUSED
                    | ContainerSummaryStateEnum::RESTARTING
            ),
        ),
        volumes: summary
            .mounts
            .into_iter()
            .flatten()
            .filter_map(|mount| mount.name)
            .collect(),
        labels: summary.labels.unwrap_or_default().into_iter().collect(),
        recreation: None,
        id,
    })
}
