use std::{collections::BTreeMap, rc::Rc};

use super::{
    list::ResourceList,
    types::{Change, ComposeProject, Container, Image, ImageEntry, Network, Scope, Volume},
};

#[derive(Default)]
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

impl ResourceView<'_> {
    pub fn apply_all(&self, changes: impl IntoIterator<Item = Change>) {
        let mut containers_changed = false;
        for change in changes {
            containers_changed |= self.apply(change);
        }
        if containers_changed {
            let projects = compose_projects(&self.containers.items());
            self.projects.update(|c, ops| c.replace(projects, ops));
        }
    }

    fn apply(&self, change: Change) -> bool {
        match change {
            Change::Reset(snapshot) => {
                let snapshot = *snapshot;
                self.containers
                    .update(|c, ops| c.replace(snapshot.containers, ops));
                self.set_images(&snapshot.images);
                self.volumes
                    .update(|c, ops| c.replace(snapshot.volumes, ops));
                self.networks
                    .update(|c, ops| c.replace(snapshot.networks, ops));
                true
            }
            Change::Clear => {
                self.containers.update(|c, ops| c.clear(ops));
                self.images.update(|c, ops| c.clear(ops));
                self.volumes.update(|c, ops| c.clear(ops));
                self.networks.update(|c, ops| c.clear(ops));
                true
            }
            Change::ContainerState { id, state } => match self.containers.get(&id) {
                Some(mut container) if container.state != state => {
                    container.state = state;
                    container.status = state.label().to_owned();
                    self.containers.update(|c, ops| c.upsert(container, ops));
                    true
                }
                _ => false,
            },
            Change::ContainerRemoved(id) => {
                self.containers.update(|c, ops| {
                    c.remove(&id, ops);
                });
                true
            }
            Change::Containers {
                scope: Scope::All,
                items,
            } => {
                self.containers.update(|c, ops| c.replace(items, ops));
                true
            }
            Change::Containers {
                scope: Scope::Ids(ids),
                items,
            } => {
                self.containers.update(|c, ops| {
                    for id in ids.iter().filter(|id| !items.iter().any(|i| &i.id == *id)) {
                        c.remove(id, ops);
                    }
                    for item in items {
                        c.upsert(item, ops);
                    }
                });
                true
            }
            Change::Images(images) => {
                self.set_images(&images);
                false
            }
            Change::Volumes(volumes) => {
                self.volumes.update(|c, ops| c.replace(volumes, ops));
                false
            }
            Change::VolumeRemoved(name) => {
                self.volumes.update(|c, ops| {
                    c.remove(&name, ops);
                });
                false
            }
            Change::Networks(networks) => {
                self.networks.update(|c, ops| c.replace(networks, ops));
                false
            }
            Change::NetworkRemoved(id) => {
                self.networks.update(|c, ops| {
                    c.remove(&id, ops);
                });
                false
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
                running: 0,
                total: 0,
                config_files: String::new(),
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
    }
    projects.into_values().collect()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
