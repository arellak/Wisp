use std::{
    collections::{BTreeMap, HashMap},
    rc::Rc,
};

use super::{
    list::ResourceList,
    types::{
        Change, ComposeProject, Container, Image, ImageEntry, Network, Scope, Transition, Volume,
    },
};

#[derive(Default, Clone)]
pub struct Resources {
    pub containers: Rc<ResourceList<Container>>,
    pub images: Rc<ResourceList<ImageEntry>>,
    pub volumes: Rc<ResourceList<Volume>>,
    pub networks: Rc<ResourceList<Network>>,
    pub projects: Rc<ResourceList<ComposeProject>>,
}

impl Resources {
    pub fn view(&self) -> ResourceView<'_> {
        ResourceView {
            containers: &self.containers,
            images: &self.images,
            volumes: &self.volumes,
            networks: &self.networks,
            projects: &self.projects,
        }
    }
}

/// The reducer: applies [`Change`]s from the Docker feed to the lists the UI shows.
pub struct ResourceView<'a> {
    pub containers: &'a ResourceList<Container>,
    pub images: &'a ResourceList<ImageEntry>,
    pub volumes: &'a ResourceList<Volume>,
    pub networks: &'a ResourceList<Network>,
    pub projects: &'a ResourceList<ComposeProject>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Touched {
    containers: bool,
    images: bool,
    volumes: bool,
}

impl Touched {
    const NONE: Self = Self {
        containers: false,
        images: false,
        volumes: false,
    };
    const CONTAINERS: Self = Self {
        containers: true,
        ..Self::NONE
    };
    const IMAGES: Self = Self {
        images: true,
        ..Self::NONE
    };
    const VOLUMES: Self = Self {
        volumes: true,
        ..Self::NONE
    };
    const ALL: Self = Self {
        containers: true,
        images: true,
        volumes: true,
    };

    fn merge(&mut self, other: Self) {
        self.containers |= other.containers;
        self.images |= other.images;
        self.volumes |= other.volumes;
    }
}

impl ResourceView<'_> {
    pub fn apply_all(&self, changes: impl IntoIterator<Item = Change>) {
        let mut touched = Touched::default();
        for change in changes {
            touched.merge(self.apply(change));
        }
        let containers = (touched.containers || touched.images || touched.volumes)
            .then(|| self.containers.items());
        let Some(containers) = containers else {
            return;
        };
        if touched.containers {
            let projects = compose_projects(&containers);
            self.projects.update(|c, ops| c.replace(projects, ops));
        }
        if touched.containers || touched.images {
            self.count_image_users(&containers);
        }
        if touched.containers || touched.volumes {
            self.count_volume_users(&containers);
        }
    }

    /// A refresh may also catch an action in an intermediate state.
    fn carry_transitions(&self, items: &mut [Container]) {
        for item in items {
            if let Some(old) = self.containers.get(&item.id) {
                item.transition = old
                    .transition
                    .filter(|t| old.state == item.state || !t.reached(item.state));
            }
        }
    }

    fn count_volume_users(&self, containers: &[Container]) {
        let mut users: HashMap<&str, usize> = HashMap::new();
        for name in containers.iter().flat_map(|c| &c.volumes) {
            *users.entry(name.as_str()).or_default() += 1;
        }
        let volumes: Vec<Volume> = self
            .volumes
            .items()
            .into_iter()
            .map(|mut volume| {
                volume.users = users.get(volume.name.as_str()).copied().unwrap_or_default();
                volume
            })
            .collect();
        self.volumes.update(|c, ops| c.replace(volumes, ops));
    }

    /// A re-read list carries no sizes; the last known ones stay until `df` runs again.
    fn set_volumes(&self, mut volumes: Vec<Volume>) {
        let known: HashMap<String, (Option<i64>, usize)> = self
            .volumes
            .items()
            .into_iter()
            .map(|volume| (volume.name, (volume.size, volume.users)))
            .collect();
        for volume in &mut volumes {
            if let Some((size, users)) = known.get(&volume.name) {
                volume.size = volume.size.or(*size);
                volume.users = *users;
            }
        }
        self.volumes.update(|c, ops| c.replace(volumes, ops));
    }

    fn count_image_users(&self, containers: &[Container]) {
        let mut users: HashMap<&str, usize> = HashMap::new();
        for container in containers {
            *users.entry(container.image_id.as_str()).or_default() += 1;
        }
        let entries: Vec<ImageEntry> = self
            .images
            .items()
            .into_iter()
            .map(|mut entry| {
                entry.containers = users.get(entry.id.as_str()).copied().unwrap_or_default();
                entry
            })
            .collect();
        self.images.update(|c, ops| c.replace(entries, ops));
    }

    fn apply(&self, change: Change) -> Touched {
        match change {
            Change::Reset(snapshot) => {
                let mut snapshot = *snapshot;
                self.carry_transitions(&mut snapshot.containers);
                self.containers
                    .update(|c, ops| c.replace(snapshot.containers, ops));
                self.set_images(&snapshot.images);
                self.set_volumes(snapshot.volumes);
                self.networks
                    .update(|c, ops| c.replace(snapshot.networks, ops));
                Touched::ALL
            }
            Change::Clear => {
                self.containers.update(|c, ops| c.clear(ops));
                self.images.update(|c, ops| c.clear(ops));
                self.volumes.update(|c, ops| c.clear(ops));
                self.networks.update(|c, ops| c.clear(ops));
                Touched::CONTAINERS
            }
            Change::ContainerState { id, state } => match self.containers.get(&id) {
                Some(mut container) if container.state != state => {
                    container.state = state;
                    container.transition = container.transition.filter(|t| !t.reached(state));
                    container.status = state.label().to_owned();
                    self.containers.update(|c, ops| c.upsert(container, ops));
                    Touched::CONTAINERS
                }
                _ => Touched::NONE,
            },
            Change::ContainerRemoved(id) => {
                self.containers.update(|c, ops| {
                    c.remove(&id, ops);
                });
                Touched::CONTAINERS
            }
            Change::Transition {
                ids,
                generation,
                op,
            } => {
                let transition = op.map(|op| Transition { generation, op });
                let mut marked = false;
                self.containers.update(|c, ops| {
                    for id in &ids {
                        let Some(container) = c.get(id) else {
                            continue;
                        };
                        // A Docker event can allow a second action before the first
                        // request returns. Its late response must not clear the new one.
                        if container.transition == transition
                            || (transition.is_none()
                                && container.transition.map(|t| t.generation) != Some(generation))
                        {
                            continue;
                        }
                        let mut container = container.clone();
                        container.transition = transition;
                        c.upsert(container, ops);
                        marked = true;
                    }
                });
                if marked {
                    Touched::CONTAINERS
                } else {
                    Touched::NONE
                }
            }
            Change::Containers {
                scope: Scope::All,
                mut items,
            } => {
                self.carry_transitions(&mut items);
                self.containers.update(|c, ops| c.replace(items, ops));
                Touched::CONTAINERS
            }
            Change::Containers {
                scope: Scope::Ids(ids),
                mut items,
            } => {
                self.carry_transitions(&mut items);
                self.containers.update(|c, ops| {
                    for id in ids.iter().filter(|id| !items.iter().any(|i| &i.id == *id)) {
                        c.remove(id, ops);
                    }
                    for item in items {
                        c.upsert(item, ops);
                    }
                });
                Touched::CONTAINERS
            }
            Change::Images(images) => {
                self.set_images(&images);
                Touched::IMAGES
            }
            Change::Volumes(volumes) => {
                self.set_volumes(volumes);
                Touched::VOLUMES
            }
            Change::VolumeSizes(sizes) => {
                let sizes: HashMap<String, i64> = sizes.into_iter().collect();
                let volumes: Vec<Volume> = self
                    .volumes
                    .items()
                    .into_iter()
                    .map(|mut volume| {
                        volume.size = sizes.get(&volume.name).copied().filter(|size| *size >= 0);
                        volume
                    })
                    .collect();
                self.volumes.update(|c, ops| c.replace(volumes, ops));
                Touched::NONE
            }
            Change::VolumeRemoved(name) => {
                self.volumes.update(|c, ops| {
                    c.remove(&name, ops);
                });
                Touched::NONE
            }
            Change::Networks(networks) => {
                self.networks.update(|c, ops| c.replace(networks, ops));
                Touched::NONE
            }
            Change::NetworkRemoved(id) => {
                self.networks.update(|c, ops| {
                    c.remove(&id, ops);
                });
                Touched::NONE
            }
        }
    }

    fn set_images(&self, images: &[Image]) {
        let entries = images.iter().flat_map(Image::entries).collect();
        self.images.update(|c, ops| c.replace(entries, ops));
    }
}

pub fn compose_projects(containers: &[Container]) -> Vec<ComposeProject> {
    let mut projects: BTreeMap<&str, ComposeProject> = BTreeMap::new();
    for container in containers {
        let Some(compose) = &container.compose else {
            continue;
        };
        let project = projects
            .entry(&compose.project)
            .or_insert_with(|| ComposeProject {
                name: compose.project.clone(),
                ..ComposeProject::default()
            });
        project.total += 1;
        if container.state.is_running() {
            project.running += 1;
        }
        if project.config_files.is_empty()
            && let Some(files) = &compose.config_files
        {
            project.config_files.clone_from(files);
        }
        if project.working_dir.is_empty()
            && let Some(dir) = &compose.working_dir
        {
            project.working_dir.clone_from(dir);
        }
        if let Some(service) = &compose.service
            && !project.services.contains(service)
        {
            project.services.push(service.clone());
        }
    }
    let mut projects: Vec<ComposeProject> = projects.into_values().collect();
    for project in &mut projects {
        project.services.sort();
    }
    projects
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
