use std::collections::HashMap;

use crate::services::docker::ContainerOp;

pub const COMPOSE_PROJECT_LABEL: &str = "com.docker.compose.project";
pub const COMPOSE_SERVICE_LABEL: &str = "com.docker.compose.service";
pub const COMPOSE_CONFIG_FILES_LABEL: &str = "com.docker.compose.project.config_files";
pub const COMPOSE_WORKING_DIR_LABEL: &str = "com.docker.compose.project.working_dir";
/// Docker 23+ marks anonymous volumes; `docker volume prune` without `--all` removes only those.
pub const ANONYMOUS_VOLUME_LABEL: &str = "com.docker.volume.anonymous";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerState {
    Created,
    Running,
    Paused,
    Restarting,
    Removing,
    Exited,
    Dead,
    Unknown,
}

impl ContainerState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Running => "Running",
            Self::Paused => "Paused",
            Self::Restarting => "Restarting",
            Self::Removing => "Removing",
            Self::Exited => "Exited",
            Self::Dead => "Dead",
            Self::Unknown => "Unknown",
        }
    }

    pub fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Restarting)
    }

    /// Running, paused and restarting containers count as active: they hold resources.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Restarting | Self::Paused)
    }

    pub fn rank(self) -> u8 {
        match self {
            Self::Running => 0,
            Self::Restarting => 1,
            Self::Paused => 2,
            Self::Created => 3,
            Self::Exited => 4,
            Self::Dead => 5,
            Self::Removing => 6,
            Self::Unknown => 7,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Protocol {
    Tcp,
    Udp,
    Sctp,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Sctp => "sctp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PortMapping {
    pub public: Option<u16>,
    pub private: u16,
    pub protocol: Protocol,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposeLabels {
    pub project: String,
    pub service: Option<String>,
    pub config_files: Option<String>,
    pub working_dir: Option<String>,
}

impl ComposeLabels {
    pub fn from_labels(labels: &HashMap<String, String>) -> Option<Self> {
        let project = labels.get(COMPOSE_PROJECT_LABEL)?;
        Some(Self {
            project: project.clone(),
            service: labels.get(COMPOSE_SERVICE_LABEL).cloned(),
            config_files: labels.get(COMPOSE_CONFIG_FILES_LABEL).cloned(),
            working_dir: labels.get(COMPOSE_WORKING_DIR_LABEL).cloned(),
        })
    }
}

/// An action Wisp asked dockerd for and that has not shown in the container's state yet (GH-286).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub generation: i32,
    pub op: ContainerOp,
}

impl Transition {
    /// Docker may first unpause a container for Stop, or report Exited during
    /// Restart. Keep the controls locked until the target state or the API reply.
    pub fn reached(self, state: ContainerState) -> bool {
        match self.op {
            ContainerOp::Start | ContainerOp::Restart | ContainerOp::Unpause => {
                state == ContainerState::Running
            }
            ContainerOp::Stop => matches!(state, ContainerState::Exited | ContainerState::Dead),
            ContainerOp::Pause => state == ContainerState::Paused,
            ContainerOp::Remove { .. } => false,
        }
    }

    pub fn label(self) -> &'static str {
        match self.op {
            ContainerOp::Start => "Starting…",
            ContainerOp::Stop => "Stopping…",
            ContainerOp::Restart => "Restarting…",
            ContainerOp::Pause => "Pausing…",
            ContainerOp::Unpause => "Resuming…",
            ContainerOp::Remove { .. } => "Removing…",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub state: ContainerState,
    /// `State.OOMKilled`: the kernel killed it for going over a memory limit.
    pub oom_killed: bool,
    pub status: String,
    pub created: i64,
    pub ports: Vec<PortMapping>,
    pub compose: Option<ComposeLabels>,
    /// The named volumes it mounts.
    pub volumes: Vec<String>,
    pub transition: Option<Transition>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub id: String,
    pub tags: Vec<String>,
    pub created: i64,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageEntry {
    pub key: String,
    pub id: String,
    pub repository: String,
    pub tag: String,
    pub created: i64,
    pub size: i64,
    pub containers: usize,
}

impl ImageEntry {
    pub fn is_dangling(&self) -> bool {
        self.repository == NONE_TAG
    }

    /// The reference `docker rmi` and `docker run` accept for this row: the tag, or the ID of
    /// a dangling image.
    pub fn reference(&self) -> &str {
        if self.is_dangling() {
            &self.id
        } else {
            &self.key
        }
    }
}

pub const NONE_TAG: &str = "<none>";

impl Image {
    pub fn entries(&self) -> Vec<ImageEntry> {
        let tagged: Vec<(&str, &str)> = self
            .tags
            .iter()
            .filter_map(|reference| split_reference(reference))
            .filter(|(repository, tag)| *repository != NONE_TAG || *tag != NONE_TAG)
            .collect();
        if tagged.is_empty() {
            return vec![self.entry(NONE_TAG, NONE_TAG, self.id.clone())];
        }
        tagged
            .into_iter()
            .map(|(repository, tag)| self.entry(repository, tag, format!("{repository}:{tag}")))
            .collect()
    }

    fn entry(&self, repository: &str, tag: &str, key: String) -> ImageEntry {
        ImageEntry {
            key,
            id: self.id.clone(),
            repository: repository.to_owned(),
            tag: tag.to_owned(),
            created: self.created,
            size: self.size,
            containers: 0,
        }
    }
}

pub fn split_reference(reference: &str) -> Option<(&str, &str)> {
    match reference.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => Some((repository, tag)),
        _ if reference.is_empty() => None,
        _ => Some((reference, "latest")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Volume {
    pub name: String,
    pub driver: String,
    pub project: Option<String>,
    pub anonymous: bool,
    /// Containers that mount it, counted from the containers list.
    pub users: usize,
    /// Bytes on disk, known only after `docker system df -v` ran; `None` also for drivers
    /// that do not report a size.
    pub size: Option<i64>,
}

/// The networks every engine creates; Docker refuses to remove them.
pub const PREDEFINED_NETWORKS: [&str; 3] = ["bridge", "host", "none"];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub project: Option<String>,
    /// The IPAM subnets, IPv4 first.
    pub subnets: Vec<String>,
}

impl Network {
    pub fn is_predefined(&self) -> bool {
        PREDEFINED_NETWORKS.contains(&self.name.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposeProject {
    pub name: String,
    pub running: usize,
    pub total: usize,
    /// The `config_files` label: comma-separated paths as compose recorded them.
    pub config_files: String,
    pub working_dir: String,
    pub services: Vec<String>,
}

impl ComposeProject {
    pub fn config_file_list(&self) -> Vec<&str> {
        self.config_files
            .split(',')
            .map(str::trim)
            .filter(|file| !file.is_empty())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub containers: Vec<Container>,
    pub images: Vec<Image>,
    pub volumes: Vec<Volume>,
    pub networks: Vec<Network>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    All,
    Ids(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Reset(Box<Snapshot>),
    Clear,
    ContainerState {
        id: String,
        state: ContainerState,
    },
    ContainerRemoved(String),
    /// Marks or clears the containers of an action Wisp asked for (GH-286).
    Transition {
        ids: Vec<String>,
        generation: i32,
        op: Option<ContainerOp>,
    },
    Containers {
        scope: Scope,
        items: Vec<Container>,
    },
    Images(Vec<Image>),
    Volumes(Vec<Volume>),
    VolumeRemoved(String),
    /// Sizes from `docker system df -v`, by volume name.
    VolumeSizes(Vec<(String, i64)>),
    Networks(Vec<Network>),
    NetworkRemoved(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedStatus {
    Idle,
    Loading,
    Live,
    Reconnecting(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(tags: &[&str]) -> Image {
        Image {
            id: "sha256:abc".to_owned(),
            tags: tags.iter().map(|t| (*t).to_owned()).collect(),
            created: 0,
            size: 0,
        }
    }

    #[test]
    fn splits_tags_after_a_registry_port() {
        let entries = image(&["localhost:5000/app:1.0", "nginx"]).entries();
        let names: Vec<_> = entries
            .iter()
            .map(|e| (e.repository.as_str(), e.tag.as_str()))
            .collect();
        assert_eq!(names, [("localhost:5000/app", "1.0"), ("nginx", "latest")],);
    }

    #[test]
    fn dangling_images_get_one_entry_keyed_by_id() {
        for tags in [&[][..], &["<none>:<none>"][..]] {
            let entries = image(tags).entries();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].key, "sha256:abc");
            assert_eq!(entries[0].repository, NONE_TAG);
        }
    }
}
