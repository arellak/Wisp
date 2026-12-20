use std::{cmp::Ordering, rc::Rc};

use slint::{ModelRc, VecModel};

use super::{
    collection::Keyed,
    format,
    list::Resource,
    query::{ContainerColumn, ImageColumn, NameColumn, NetworkColumn, VolumeColumn, contains},
    types::{ComposeProject, Container, ContainerState, ImageEntry, Network, Volume},
};
use crate::ui::{ComposeRow, ContainerRow, ImageRow, NetworkRow, PortLink, StatusTone, VolumeRow};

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

/// A container the kernel killed for memory shows that instead of a plain "Exited".
pub fn state_badge(container: &Container) -> (&'static str, StatusTone) {
    let stopped = matches!(
        container.state,
        ContainerState::Exited | ContainerState::Dead,
    );
    if let Some(transition) = container.transition {
        (transition.label(), StatusTone::Info)
    } else if container.oom_killed && stopped {
        ("Out of memory", StatusTone::Danger)
    } else {
        (container.state.label(), state_tone(container.state))
    }
}

fn port_links(container: &Container) -> ModelRc<PortLink> {
    let links: Vec<PortLink> = format::port_links(&container.ports)
        .into_iter()
        .map(|link| PortLink {
            label: link.label.into(),
            url: link.url.unwrap_or_default().into(),
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(links)))
}

impl Keyed for Container {
    fn key(&self) -> &str {
        &self.id
    }

    fn order(&self, other: &Self) -> Ordering {
        by_name(&self.name, &other.name).then_with(|| self.id.cmp(&other.id))
    }
}

impl Container {
    pub fn project(&self) -> Option<&str> {
        self.compose
            .as_ref()
            .map(|compose| compose.project.as_str())
    }

    fn first_public_port(&self) -> Option<u16> {
        self.ports.iter().filter_map(|port| port.public).min()
    }
}

impl Resource for Container {
    type Row = ContainerRow;
    type Column = ContainerColumn;

    fn row(&self, selected: bool) -> ContainerRow {
        let (state, tone) = state_badge(self);
        ContainerRow {
            id: self.id.as_str().into(),
            name: self.name.as_str().into(),
            image: self.image.as_str().into(),
            state: state.into(),
            tone,
            status: self.status.as_str().into(),
            created: format::ago(self.created, format::unix_now()).into(),
            ports: port_links(self),
            project: self.project().unwrap_or_default().into(),
            selected,
            group: false,
            expanded: false,
            nested: self.compose.is_some(),
            members: Default::default(),
            short_id: format::short_id(&self.id).into(),
            running: matches!(
                self.state,
                ContainerState::Running | ContainerState::Restarting,
            ),
            paused: self.state == ContainerState::Paused,
            busy: self.transition.is_some(),
        }
    }

    fn matches(&self, needle: &str) -> bool {
        contains(&self.name, needle)
            || contains(&self.image, needle)
            || self.id.starts_with(needle)
            || self
                .project()
                .is_some_and(|project| contains(project, needle))
    }

    fn compare_by(&self, other: &Self, column: ContainerColumn) -> Ordering {
        match column {
            ContainerColumn::Name => by_name(&self.name, &other.name),
            ContainerColumn::Image => by_name(&self.image, &other.image),
            ContainerColumn::State => self.state.rank().cmp(&other.state.rank()),
            ContainerColumn::Ports => match (self.first_public_port(), other.first_public_port()) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            },
            ContainerColumn::Created => self.created.cmp(&other.created),
        }
    }

    fn hidden_by_default(&self) -> bool {
        !self.state.is_active()
    }

    fn group(&self) -> Option<&str> {
        self.project()
    }

    fn group_row(name: &str, members: &[&Self], expanded: bool) -> Option<ContainerRow> {
        let project = ComposeProject {
            name: name.to_owned(),
            running: members.iter().filter(|c| c.state.is_running()).count(),
            total: members.len(),
            ..ComposeProject::default()
        };
        let (state, tone) = project.status();
        Some(ContainerRow {
            name: name.into(),
            state: state.into(),
            tone,
            project: name.into(),
            group: true,
            expanded,
            members: project.count_label().into(),
            running: project.running > 0,
            busy: members.iter().any(|c| c.transition.is_some()),
            ..ContainerRow::default()
        })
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

pub fn usage(containers: usize) -> (String, StatusTone) {
    match containers {
        0 => ("Unused".to_owned(), StatusTone::Neutral),
        1 => ("In use".to_owned(), StatusTone::Success),
        n => (format!("In use ({n})"), StatusTone::Success),
    }
}

impl Resource for ImageEntry {
    type Row = ImageRow;
    type Column = ImageColumn;
    const SHOW_ALL_BY_DEFAULT: bool = false;

    fn row(&self, selected: bool) -> ImageRow {
        let (in_use, in_use_tone) = usage(self.containers);
        ImageRow {
            id: self.id.as_str().into(),
            repository: self.repository.as_str().into(),
            tag: self.tag.as_str().into(),
            short_id: format::short_id(&self.id).into(),
            created: format::ago(self.created, format::unix_now()).into(),
            size: format::size(self.size).into(),
            in_use: in_use.into(),
            in_use_tone,
            selected,
        }
    }

    fn matches(&self, needle: &str) -> bool {
        contains(&self.repository, needle)
            || contains(&self.tag, needle)
            || format::short_id(&self.id).starts_with(needle)
    }

    fn compare_by(&self, other: &Self, column: ImageColumn) -> Ordering {
        match column {
            ImageColumn::Repository => {
                by_name(&self.repository, &other.repository).then_with(|| self.tag.cmp(&other.tag))
            }
            ImageColumn::Tag => self.tag.cmp(&other.tag),
            ImageColumn::Id => self.id.cmp(&other.id),
            ImageColumn::InUse => self.containers.cmp(&other.containers),
            ImageColumn::Created => self.created.cmp(&other.created),
            ImageColumn::Size => self.size.cmp(&other.size),
        }
    }

    fn hidden_by_default(&self) -> bool {
        self.is_dangling()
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

impl Volume {
    pub fn project_name(&self) -> &str {
        self.project.as_deref().unwrap_or_default()
    }

    pub fn size_label(&self) -> String {
        self.size.map(format::size).unwrap_or_default()
    }
}

/// Rows without a value sort last in either direction they are not part of.
fn by_known<T: Ord>(a: Option<T>, b: Option<T>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

impl Resource for Volume {
    type Row = VolumeRow;
    type Column = VolumeColumn;

    fn row(&self, selected: bool) -> VolumeRow {
        let (in_use, in_use_tone) = usage(self.users);
        VolumeRow {
            name: self.name.as_str().into(),
            driver: self.driver.as_str().into(),
            project: self.project_name().into(),
            in_use: in_use.into(),
            in_use_tone,
            size: self.size_label().into(),
            selected,
        }
    }

    fn matches(&self, needle: &str) -> bool {
        contains(&self.name, needle)
            || contains(&self.driver, needle)
            || contains(self.project_name(), needle)
    }

    fn compare_by(&self, other: &Self, column: VolumeColumn) -> Ordering {
        match column {
            VolumeColumn::Name => by_name(&self.name, &other.name),
            VolumeColumn::Driver => by_name(&self.driver, &other.driver),
            VolumeColumn::InUse => self.users.cmp(&other.users),
            VolumeColumn::Size => by_known(self.size, other.size),
            VolumeColumn::Project => by_name(self.project_name(), other.project_name()),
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

impl Network {
    pub fn project_name(&self) -> &str {
        self.project.as_deref().unwrap_or_default()
    }

    pub fn subnet_label(&self) -> String {
        self.subnets.join(", ")
    }
}

impl Resource for Network {
    type Row = NetworkRow;
    type Column = NetworkColumn;

    fn row(&self, selected: bool) -> NetworkRow {
        NetworkRow {
            id: self.id.as_str().into(),
            name: self.name.as_str().into(),
            driver: self.driver.as_str().into(),
            scope: self.scope.as_str().into(),
            subnet: self.subnet_label().into(),
            project: self.project_name().into(),
            predefined: self.is_predefined(),
            selected,
        }
    }

    fn matches(&self, needle: &str) -> bool {
        contains(&self.name, needle)
            || contains(&self.driver, needle)
            || self.subnets.iter().any(|subnet| subnet.starts_with(needle))
            || contains(self.project_name(), needle)
    }

    fn compare_by(&self, other: &Self, column: NetworkColumn) -> Ordering {
        match column {
            NetworkColumn::Name => by_name(&self.name, &other.name),
            NetworkColumn::Driver => by_name(&self.driver, &other.driver),
            NetworkColumn::Scope => by_name(&self.scope, &other.scope),
            NetworkColumn::Subnet => by_known(self.subnets.first(), other.subnets.first()),
            NetworkColumn::Project => by_name(self.project_name(), other.project_name()),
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

    pub fn count_label(&self) -> String {
        let plural = if self.total == 1 { "" } else { "s" };
        format!("{} container{plural}", self.total)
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
    type Column = NameColumn;

    fn row(&self, selected: bool) -> ComposeRow {
        let (status, tone) = self.status();
        ComposeRow {
            name: self.name.as_str().into(),
            status: status.into(),
            tone,
            containers: self.count_label().into(),
            working_dir: self.working_dir.as_str().into(),
            config_files: self.config_files.as_str().into(),
            selected,
        }
    }

    fn matches(&self, needle: &str) -> bool {
        contains(&self.name, needle)
            || contains(&self.working_dir, needle)
            || self
                .services
                .iter()
                .any(|service| contains(service, needle))
    }

    fn compare_by(&self, other: &Self, _column: NameColumn) -> Ordering {
        by_name(&self.name, &other.name)
    }
}
