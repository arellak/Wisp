use std::{cell::RefCell, rc::Rc};

use slint::{ComponentHandle, ModelRc, VecModel};

use super::{
    bindings::{Requests, view},
    compose, detail,
    resources::{ResourceView, format::short_id},
};
use crate::ui::{AppWindow, GlobalSearch, ListFilter, Page, ResourceKind, SearchHit};

const MAX_HITS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Container(String),
    Project(String),
    Image(String),
    Volume(String),
    Network(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub kind: &'static str,
    pub name: String,
    pub detail: String,
    pub target: Target,
}

fn matches(query: &str, fields: &[&str]) -> bool {
    fields
        .iter()
        .any(|field| field.to_lowercase().contains(query))
}

/// Containers first, then Compose projects, images, volumes and networks, at most
/// [`MAX_HITS`] in all.
pub fn hits(view: &ResourceView<'_>, query: &str) -> Vec<Hit> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for container in view.containers.items() {
        if matches(&query, &[&container.name, &container.id, &container.image]) {
            out.push(Hit {
                kind: "Container",
                detail: format!("{} · {}", container.image, container.state.label()),
                name: container.name,
                target: Target::Container(container.id),
            });
        }
    }
    for project in view.projects.items() {
        if matches(&query, &[&project.name]) {
            out.push(Hit {
                kind: "Compose project",
                detail: format!("{} of {} running", project.running, project.total),
                name: project.name.clone(),
                target: Target::Project(project.name),
            });
        }
    }
    for image in view.images.items() {
        let name = format!("{}:{}", image.repository, image.tag);
        if matches(&query, &[&name, &image.id]) {
            out.push(Hit {
                kind: "Image",
                detail: short_id(&image.id).to_owned(),
                target: Target::Image(image.repository.clone()),
                name,
            });
        }
    }
    for volume in view.volumes.items() {
        if matches(&query, &[&volume.name]) {
            out.push(Hit {
                kind: "Volume",
                detail: volume.driver,
                name: volume.name.clone(),
                target: Target::Volume(volume.name),
            });
        }
    }
    for network in view.networks.items() {
        if matches(&query, &[&network.name, &network.id]) {
            out.push(Hit {
                kind: "Network",
                detail: network.driver,
                name: network.name.clone(),
                target: Target::Network(network.name),
            });
        }
    }
    out.truncate(MAX_HITS);
    out
}

fn ui_hit(hit: &Hit) -> SearchHit {
    SearchHit {
        kind: hit.kind.into(),
        name: hit.name.as_str().into(),
        detail: hit.detail.as_str().into(),
    }
}

fn filter_page(app: &AppWindow, page: Page, kind: ResourceKind, text: &str) {
    let filter = ListFilter {
        search: text.into(),
        ..ListFilter::default()
    };
    match kind {
        ResourceKind::Images => {
            let mut current = app.get_image_filter();
            current.search = text.into();
            app.set_image_filter(current.clone());
            app.invoke_resource_filter_changed(kind, current);
        }
        ResourceKind::Volumes => {
            app.set_volume_search(text.into());
            app.invoke_resource_filter_changed(kind, filter);
        }
        ResourceKind::Networks => {
            app.set_network_search(text.into());
            app.invoke_resource_filter_changed(kind, filter);
        }
        _ => {}
    }
    app.set_page(page);
}

fn go(app: &AppWindow, requests: &Requests, target: Target) {
    match target {
        Target::Container(id) => {
            let container = view(app, |view| view.containers.get(&id)).flatten();
            if let Some(container) = container {
                app.set_page(Page::Containers);
                detail::open(app, requests, &container, 0);
            }
        }
        Target::Project(name) => {
            let project = view(app, |view| view.projects.get(&name)).flatten();
            if let Some(project) = project {
                compose::open(app, requests, &project, 0);
                app.set_page(Page::Compose);
            }
        }
        Target::Image(name) => filter_page(app, Page::Images, ResourceKind::Images, &name),
        Target::Volume(name) => filter_page(app, Page::Volumes, ResourceKind::Volumes, &name),
        Target::Network(name) => filter_page(app, Page::Networks, ResourceKind::Networks, &name),
    }
}

pub fn bind(app: &AppWindow, requests: &Requests) {
    let found: Rc<VecModel<SearchHit>> = Rc::new(VecModel::default());
    let targets = Rc::new(RefCell::new(Vec::<Target>::new()));
    let search = app.global::<GlobalSearch>();
    search.set_hits(ModelRc::from(found.clone()));

    let (weak, model, kept) = (app.as_weak(), found.clone(), targets.clone());
    search.on_query_changed(move |text| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let list = view(&app, |view| hits(&view, &text)).unwrap_or_default();
        model.set_vec(list.iter().map(ui_hit).collect::<Vec<_>>());
        *kept.borrow_mut() = list.into_iter().map(|hit| hit.target).collect();
    });

    let (weak, send) = (app.as_weak(), requests.clone());
    search.on_choose(move |index| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let target = usize::try_from(index)
            .ok()
            .and_then(|index| targets.borrow().get(index).cloned());
        found.set_vec(Vec::new());
        targets.borrow_mut().clear();
        if let Some(target) = target {
            go(&app, &send, target);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::resources::{
        Change, Container, ContainerState, Image, Resources, Snapshot, Volume,
    };

    fn container(id: &str, name: &str, image: &str) -> Container {
        Container {
            id: id.into(),
            name: name.into(),
            image: image.into(),
            image_id: String::new(),
            state: ContainerState::Running,
            oom_killed: false,
            status: String::new(),
            created: 0,
            ports: Vec::new(),
            compose: None,
            volumes: Vec::new(),
            transition: None,
        }
    }

    #[test]
    fn a_query_finds_every_kind_containers_first() {
        let resources = Resources::default();
        let view = resources.view();
        view.apply_all([Change::Reset(Box::new(Snapshot {
            containers: vec![
                container("a1", "web", "nginx:1.27"),
                container("b2", "db", "postgres:17"),
            ],
            images: vec![Image {
                id: "sha256:ab12".into(),
                tags: vec!["nginx:1.27".into()],
                created: 0,
                size: 0,
            }],
            volumes: vec![Volume {
                name: "nginx-cache".into(),
                driver: "local".into(),
                ..Volume::default()
            }],
            ..Snapshot::default()
        }))]);

        let found = hits(&view, " NGINX ");
        let kinds: Vec<_> = found.iter().map(|hit| hit.kind).collect();
        assert_eq!(kinds, ["Container", "Image", "Volume"]);
        assert_eq!(found[0].target, Target::Container("a1".into()));
        assert_eq!(found[1].name, "nginx:1.27");
        assert!(hits(&view, "  ").is_empty());
        assert!(hits(&view, "redis").is_empty());
    }
}
