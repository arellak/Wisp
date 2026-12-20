use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bollard::{
    Docker,
    models::{
        ContainerSummary, ContainerSummaryStateEnum, EventMessage, EventMessageTypeEnum,
        ImageSummary, Ipam, Network as NetworkSummary, PortSummary, PortSummaryTypeEnum,
        Volume as VolumeSummary,
    },
    query_parameters::{
        EventsOptionsBuilder, InspectContainerOptions, ListContainersOptionsBuilder,
        ListImagesOptions, ListNetworksOptions, ListVolumesOptions,
    },
};
use futures_util::StreamExt;
use tracing::{debug, warn};

use super::{
    api::{ApiError, DockerApi, EngineClock, EventStream},
    archive::VolumeArchive,
    events::{DockerEvent, EventType},
    oom_checks::{Listing, OomCheck, OomChecks},
};
use crate::state::{
    resources::{
        ANONYMOUS_VOLUME_LABEL, COMPOSE_PROJECT_LABEL, ComposeLabels, Container, ContainerState,
        Image, Network, PortMapping, Protocol, Volume,
    },
    timestamp::Timestamp,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// For volume work and container actions that can spend a long time in graceful shutdown.
const LONG_TIMEOUT: Duration = Duration::from_secs(6 * 3600);

/// Talks to the Docker API on wispd's relay pipe (ADR-006). Requests are unversioned, so the
/// engine answers in its own API version.
#[derive(Debug, Clone)]
pub struct BollardApi {
    pub(super) docker: Docker,
    oom_checks: Arc<OomChecks>,
}

impl BollardApi {
    pub fn for_pipe(pipe: &str) -> Result<Self, ApiError> {
        let docker = Docker::connect_with_host(&format!("npipe:////./pipe/{pipe}"))?
            .with_timeout(REQUEST_TIMEOUT);
        Ok(Self {
            docker,
            oom_checks: Arc::default(),
        })
    }
}

impl BollardApi {
    pub(crate) fn long_requests(&self) -> Docker {
        self.docker.clone().with_timeout(LONG_TIMEOUT)
    }

    pub(super) fn archive(&self) -> VolumeArchive {
        VolumeArchive::new(self.long_requests())
    }

    async fn oom_check(&self, id: String) -> Option<OomCheck> {
        debug!(id, "Docker API: inspect container");
        match self
            .docker
            .inspect_container(&id, None::<InspectContainerOptions>)
            .await
        {
            Ok(inspect) => {
                let state = inspect.state.unwrap_or_default();
                Some(OomCheck {
                    finished_at: state.finished_at.as_deref().and_then(Timestamp::parse),
                    oom_killed: state.oom_killed.unwrap_or_default(),
                })
            }
            Err(error) => {
                debug!(id, %error, "cannot inspect the container");
                None
            }
        }
    }
}

impl EngineClock for BollardApi {
    /// `SystemTime` in `/info` is dockerd's `time.Now()`, the same clock that stamps events.
    async fn engine_time(&self) -> Result<SystemTime, ApiError> {
        debug!("Docker API: info");
        let info = self.docker.info().await?;
        let parsed = info.system_time.as_deref().and_then(Timestamp::parse);
        Ok(match parsed {
            Some(time) => time.to_system(),
            None => {
                warn!(
                    system_time = ?info.system_time,
                    "the engine reported no usable time, using the Windows clock",
                );
                SystemTime::now()
            }
        })
    }
}

impl DockerApi for BollardApi {
    async fn containers(&self, ids: Option<&[String]>) -> Result<Vec<Container>, ApiError> {
        let mut options = ListContainersOptionsBuilder::new().all(true);
        if let Some(ids) = ids {
            options = options.filters(&HashMap::from([("id", ids.to_vec())]));
        }
        debug!(
            ids = ids.map_or(0, <[String]>::len),
            "Docker API: list containers",
        );
        let listed = self.docker.list_containers(Some(options.build())).await?;
        let mut containers: Vec<Container> = listed.into_iter().filter_map(container).collect();
        let listing = if ids.is_some() {
            Listing::Refresh
        } else {
            Listing::Full
        };
        let now = if listing == Listing::Full && !self.oom_checks.is_empty() {
            self.engine_time().await.ok().map(Timestamp::from_system)
        } else {
            None
        };
        self.oom_checks
            .resolve(&mut containers, listing, now, |id| self.oom_check(id))
            .await;
        Ok(containers)
    }

    async fn images(&self) -> Result<Vec<Image>, ApiError> {
        debug!("Docker API: list images");
        let listed = self
            .docker
            .list_images(Some(ListImagesOptions::default()))
            .await?;
        Ok(listed.into_iter().map(image).collect())
    }

    async fn volumes(&self) -> Result<Vec<Volume>, ApiError> {
        debug!("Docker API: list volumes");
        let listed = self
            .docker
            .list_volumes(Some(ListVolumesOptions::default()))
            .await?;
        Ok(listed
            .volumes
            .unwrap_or_default()
            .into_iter()
            .map(volume)
            .collect())
    }

    async fn networks(&self) -> Result<Vec<Network>, ApiError> {
        debug!("Docker API: list networks");
        let listed = self
            .docker
            .list_networks(Some(ListNetworksOptions::default()))
            .await?;
        Ok(listed.into_iter().filter_map(network).collect())
    }

    fn events(&self, since: SystemTime) -> EventStream {
        let since = since
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
            .to_string();
        let types = HashMap::from([("type", EventType::ALL.map(EventType::as_str).to_vec())]);
        let options = EventsOptionsBuilder::new()
            .since(&since)
            .filters(&types)
            .build();
        debug!(since = %since, "Docker API: subscribe to events");
        let stream = self
            .docker
            .events(Some(options))
            .filter_map(|message| async move {
                match message {
                    Ok(message) => event(message).map(Ok),
                    Err(error) => Some(Err(ApiError::from(error))),
                }
            });
        Box::pin(stream)
    }
}

fn event(message: EventMessage) -> Option<DockerEvent> {
    let kind = match message.typ? {
        EventMessageTypeEnum::CONTAINER => EventType::Container,
        EventMessageTypeEnum::IMAGE => EventType::Image,
        EventMessageTypeEnum::VOLUME => EventType::Volume,
        EventMessageTypeEnum::NETWORK => EventType::Network,
        _ => return None,
    };
    let id = message.actor.and_then(|actor| actor.id).unwrap_or_default();
    DockerEvent::parse(kind, message.action.as_deref()?, &id)
}

fn container(summary: ContainerSummary) -> Option<Container> {
    let labels = summary.labels.unwrap_or_default();
    let name = summary
        .names
        .and_then(|names| names.into_iter().next())
        .map(|name| name.trim_start_matches('/').to_owned())
        .unwrap_or_default();
    Some(Container {
        id: summary.id?,
        name,
        image: summary.image.unwrap_or_default(),
        image_id: summary.image_id.unwrap_or_default(),
        state: summary
            .state
            .map_or(ContainerState::Unknown, container_state),
        oom_killed: false,
        status: summary.status.unwrap_or_default(),
        created: summary.created.unwrap_or_default(),
        ports: summary
            .ports
            .unwrap_or_default()
            .into_iter()
            .map(port)
            .collect(),
        compose: ComposeLabels::from_labels(&labels),
        volumes: summary
            .mounts
            .unwrap_or_default()
            .into_iter()
            .filter(|mount| mount.typ.as_deref() == Some("volume"))
            .filter_map(|mount| mount.name)
            .collect(),
        transition: None,
    })
}

fn container_state(state: ContainerSummaryStateEnum) -> ContainerState {
    match state {
        ContainerSummaryStateEnum::CREATED => ContainerState::Created,
        ContainerSummaryStateEnum::RUNNING => ContainerState::Running,
        ContainerSummaryStateEnum::PAUSED => ContainerState::Paused,
        ContainerSummaryStateEnum::RESTARTING => ContainerState::Restarting,
        ContainerSummaryStateEnum::REMOVING => ContainerState::Removing,
        ContainerSummaryStateEnum::EXITED | ContainerSummaryStateEnum::STOPPED => {
            ContainerState::Exited
        }
        ContainerSummaryStateEnum::DEAD => ContainerState::Dead,
        _ => ContainerState::Unknown,
    }
}

fn port(summary: PortSummary) -> PortMapping {
    PortMapping {
        public: summary.public_port,
        private: summary.private_port,
        protocol: match summary.typ {
            Some(PortSummaryTypeEnum::UDP) => Protocol::Udp,
            Some(PortSummaryTypeEnum::SCTP) => Protocol::Sctp,
            _ => Protocol::Tcp,
        },
    }
}

fn image(summary: ImageSummary) -> Image {
    Image {
        id: summary.id,
        tags: summary.repo_tags,
        created: summary.created,
        size: summary.size,
    }
}

fn volume(summary: VolumeSummary) -> Volume {
    Volume {
        project: summary.labels.get(COMPOSE_PROJECT_LABEL).cloned(),
        anonymous: summary.labels.contains_key(ANONYMOUS_VOLUME_LABEL),
        name: summary.name,
        driver: summary.driver,
        users: 0,
        size: summary
            .usage_data
            .map(|usage| usage.size)
            .filter(|size| *size >= 0),
    }
}

/// IPv4 subnets first, as `docker network ls` users read them.
pub(super) fn subnets(ipam: Option<&Ipam>) -> Vec<String> {
    let mut subnets: Vec<String> = ipam
        .and_then(|ipam| ipam.config.as_ref())
        .into_iter()
        .flatten()
        .filter_map(|config| config.subnet.clone())
        .filter(|subnet| !subnet.is_empty())
        .collect();
    subnets.sort_by_key(|subnet| subnet.contains(':'));
    subnets
}

fn network(summary: NetworkSummary) -> Option<Network> {
    Some(Network {
        project: summary
            .labels
            .as_ref()
            .and_then(|labels| labels.get(COMPOSE_PROJECT_LABEL).cloned()),
        subnets: subnets(summary.ipam.as_ref()),
        id: summary.id?,
        name: summary.name.unwrap_or_default(),
        driver: summary.driver.unwrap_or_default(),
        scope: summary.scope.unwrap_or_default(),
    })
}
