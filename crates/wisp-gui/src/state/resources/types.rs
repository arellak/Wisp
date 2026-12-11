use std::collections::HashMap;

pub const COMPOSE_PROJECT_LABEL: &str = "com.docker.compose.project";
pub const COMPOSE_SERVICE_LABEL: &str = "com.docker.compose.service";
pub const COMPOSE_CONFIG_FILES_LABEL: &str = "com.docker.compose.project.config_files";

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
}

impl ComposeLabels {
    pub fn from_labels(labels: &HashMap<String, String>) -> Option<Self> {
        let project = labels.get(COMPOSE_PROJECT_LABEL)?;
        Some(Self {
            project: project.clone(),
            service: labels.get(COMPOSE_SERVICE_LABEL).cloned(),
            config_files: labels.get(COMPOSE_CONFIG_FILES_LABEL).cloned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: ContainerState,
    pub status: String,
    pub created: i64,
    pub ports: Vec<PortMapping>,
    pub compose: Option<ComposeLabels>,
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
        }
    }
}

fn split_reference(reference: &str) -> Option<(&str, &str)> {
    match reference.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => Some((repository, tag)),
        _ if reference.is_empty() => None,
        _ => Some((reference, "latest")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub name: String,
    pub driver: String,
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeProject {
    pub name: String,
    pub running: usize,
    pub total: usize,
    pub config_files: String,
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
    ContainerState { id: String, state: ContainerState },
    ContainerRemoved(String),
    Containers { scope: Scope, items: Vec<Container> },
    Images(Vec<Image>),
    Volumes(Vec<Volume>),
    VolumeRemoved(String),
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
