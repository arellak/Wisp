use std::cmp::Ordering;

use super::{
    collection::Keyed,
    format,
    list::Resource,
    types::{ComposeProject, Container, ContainerState, ImageEntry, Network, Volume},
};
use crate::ui::{ComposeRow, ContainerRow, ImageRow, NetworkRow, StatusTone, VolumeRow};

fn by_name(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

pub fn state_tone(state: ContainerState) -> StatusTone {
    match state {
        ContainerState::Running => StatusTone::Success,
        ContainerState::Paused | ContainerState::Restarting => StatusTone::Warning,
        ContainerState::Dead => StatusTone::Danger,
        ContainerState::Removing => StatusTone::Info,
        ContainerState::Created | ContainerState::Exited | ContainerState::Unknown => {
            StatusTone::Neutral
        }
    }
}

impl Keyed for Container {
    fn key(&self) -> &str {
        &self.id
    }

    fn order(&self, other: &Self) -> Ordering {
        by_name(&self.name, &other.name).then_with(|| self.id.cmp(&other.id))
    }
}

impl Resource for Container {
    type Row = ContainerRow;

    fn row(&self, selected: bool) -> ContainerRow {
        ContainerRow {
            id: self.id.as_str().into(),
            name: self.name.as_str().into(),
            image: self.image.as_str().into(),
            state: self.state.label().into(),
            tone: state_tone(self.state),
            status: self.status.as_str().into(),
            ports: format::ports(&self.ports).into(),
            project: self
                .compose
                .as_ref()
                .map(|compose| compose.project.as_str())
                .unwrap_or_default()
                .into(),
            selected,
        }
    }
}

impl Keyed for ImageEntry {
    fn key(&self) -> &str {
        &self.key
    }

    fn order(&self, other: &Self) -> Ordering {
        by_name(&self.repository, &other.repository)
            .then_with(|| self.tag.cmp(&other.tag))
            .then_with(|| self.key.cmp(&other.key))
    }
}

impl Resource for ImageEntry {
    type Row = ImageRow;

    fn row(&self, selected: bool) -> ImageRow {
        ImageRow {
            id: self.id.as_str().into(),
            repository: self.repository.as_str().into(),
            tag: self.tag.as_str().into(),
            short_id: format::short_id(&self.id).into(),
            created: format::ago(self.created, format::unix_now()).into(),
            size: format::size(self.size).into(),
            selected,
        }
    }
}

impl Keyed for Volume {
    fn key(&self) -> &str {
        &self.name
    }

    fn order(&self, other: &Self) -> Ordering {
        by_name(&self.name, &other.name)
    }
}

impl Resource for Volume {
    type Row = VolumeRow;

    fn row(&self, selected: bool) -> VolumeRow {
        VolumeRow {
            name: self.name.as_str().into(),
            driver: self.driver.as_str().into(),
            project: self.project.as_deref().unwrap_or_default().into(),
            selected,
        }
    }
}

impl Keyed for Network {
    fn key(&self) -> &str {
        &self.id
    }

    fn order(&self, other: &Self) -> Ordering {
        by_name(&self.name, &other.name).then_with(|| self.id.cmp(&other.id))
    }
}

impl Resource for Network {
    type Row = NetworkRow;

    fn row(&self, selected: bool) -> NetworkRow {
        NetworkRow {
            id: self.id.as_str().into(),
            name: self.name.as_str().into(),
            driver: self.driver.as_str().into(),
            scope: self.scope.as_str().into(),
            project: self.project.as_deref().unwrap_or_default().into(),
            selected,
        }
    }
}

impl ComposeProject {
    pub fn status(&self) -> (String, StatusTone) {
        match self.running {
            0 => ("Stopped".to_owned(), StatusTone::Neutral),
            n if n == self.total => ("Running".to_owned(), StatusTone::Success),
            n => (format!("Running ({n}/{})", self.total), StatusTone::Warning),
        }
    }
}

impl Keyed for ComposeProject {
    fn key(&self) -> &str {
        &self.name
    }

    fn order(&self, other: &Self) -> Ordering {
        by_name(&self.name, &other.name)
    }
}

impl Resource for ComposeProject {
    type Row = ComposeRow;

    fn row(&self, selected: bool) -> ComposeRow {
        let (status, tone) = self.status();
        let plural = if self.total == 1 { "" } else { "s" };
        ComposeRow {
            name: self.name.as_str().into(),
            status: status.into(),
            tone,
            containers: format!("{} container{plural}", self.total).into(),
            config_files: self.config_files.as_str().into(),
            selected,
        }
    }
}
