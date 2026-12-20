use std::{collections::BTreeMap, rc::Rc};

use slint::{ModelRc, VecModel};

use crate::{
    services::docker::Target,
    state::resources::{Container, format},
    ui::{PortLink, RunningRow},
};

/// More rows than this go to the Containers page.
pub const MAX_ROWS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub rows: Vec<RunningItem>,
    pub more: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningItem {
    /// The container id, or the compose project name.
    pub id: String,
    pub name: String,
    pub detail: String,
    pub project: bool,
    pub busy: bool,
    pub ports: Vec<format::PortLinkText>,
}

fn by_name(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// Running containers, a compose project as one row.
pub fn running(containers: &[Container]) -> Running {
    let mut projects: BTreeMap<&str, (Vec<&Container>, usize)> = BTreeMap::new();
    let mut single = Vec::new();
    for container in containers {
        match &container.compose {
            Some(labels) => {
                let entry = projects.entry(labels.project.as_str()).or_default();
                entry.1 += 1;
                if container.state.is_running() {
                    entry.0.push(container);
                }
            }
            None if container.state.is_running() => single.push(container),
            None => {}
        }
    }
    let mut rows: Vec<RunningItem> = projects
        .into_iter()
        .filter(|(_, (running, _))| !running.is_empty())
        .map(|(project, (mut running, total))| {
            running.sort_by(|a, b| by_name(&a.name, &b.name));
            let names: Vec<&str> = running
                .iter()
                .map(|c| {
                    c.compose
                        .as_ref()
                        .and_then(|labels| labels.service.as_deref())
                        .unwrap_or(&c.name)
                })
                .collect();
            let ports = running
                .iter()
                .flat_map(|c| c.ports.iter().copied())
                .collect::<Vec<_>>();
            RunningItem {
                id: project.to_owned(),
                name: project.to_owned(),
                detail: format!("{} of {total} running: {}", running.len(), names.join(", ")),
                project: true,
                busy: running.iter().any(|c| c.transition.is_some()),
                ports: format::port_links(&ports),
            }
        })
        .chain(single.into_iter().map(|container| RunningItem {
            id: container.id.clone(),
            name: container.name.clone(),
            detail: format!("{} \u{b7} {}", container.image, container.status),
            project: false,
            busy: container.transition.is_some(),
            ports: format::port_links(&container.ports),
        }))
        .collect();
    rows.sort_by(|a, b| by_name(&a.name, &b.name));
    let more = rows.len().saturating_sub(MAX_ROWS);
    rows.truncate(MAX_ROWS);
    Running { rows, more }
}

pub fn more_text(more: usize) -> String {
    match more {
        0 => String::new(),
        1 => "1 more on the Containers page".to_owned(),
        n => format!("{n} more on the Containers page"),
    }
}

pub fn ui_rows(running: &Running) -> ModelRc<RunningRow> {
    let rows: Vec<RunningRow> = running
        .rows
        .iter()
        .map(|item| RunningRow {
            id: item.id.as_str().into(),
            name: item.name.as_str().into(),
            detail: item.detail.as_str().into(),
            project: item.project,
            busy: item.busy,
            ports: ModelRc::from(Rc::new(VecModel::from(
                item.ports
                    .iter()
                    .map(|link| PortLink {
                        label: link.label.as_str().into(),
                        url: link.url.as_deref().unwrap_or_default().into(),
                    })
                    .collect::<Vec<_>>(),
            ))),
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

/// What "Stop" on a project row stops: its running containers.
pub fn project_targets(containers: &[Container], project: &str) -> Vec<Target> {
    containers
        .iter()
        .filter(|c| c.state.is_running())
        .filter(|c| c.compose.as_ref().is_some_and(|l| l.project == project))
        .map(|c| Target {
            id: c.id.clone(),
            name: c.name.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::resources::{ComposeLabels, ContainerState, PortMapping, Protocol};

    fn container(name: &str, state: ContainerState, project: Option<&str>) -> Container {
        Container {
            id: format!("id-{name}"),
            name: name.to_owned(),
            image: "nginx:1.27".to_owned(),
            image_id: "sha256:1".to_owned(),
            state,
            oom_killed: false,
            status: "Up 5 minutes".to_owned(),
            created: 0,
            volumes: Vec::new(),
            ports: vec![PortMapping {
                public: Some(8080),
                private: 80,
                protocol: Protocol::Tcp,
            }],
            compose: project.map(|project| ComposeLabels {
                project: project.to_owned(),
                service: Some(format!("{name}-svc")),
                config_files: None,
                working_dir: None,
            }),
            transition: None,
        }
    }

    #[test]
    fn projects_are_one_row_and_stopped_containers_are_left_out() {
        let containers = vec![
            container("web", ContainerState::Running, Some("shop")),
            container("db", ContainerState::Running, Some("shop")),
            container("worker", ContainerState::Exited, Some("shop")),
            container("old", ContainerState::Exited, Some("legacy")),
            container("Alpha", ContainerState::Running, None),
            container("idle", ContainerState::Exited, None),
        ];
        let running = running(&containers);
        let names: Vec<&str> = running.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "shop"]);
        assert_eq!(running.rows[0].detail, "nginx:1.27 \u{b7} Up 5 minutes");
        assert!(!running.rows[0].project);
        assert_eq!(running.rows[0].id, "id-Alpha");
        let shop = &running.rows[1];
        assert!(shop.project);
        assert_eq!(shop.detail, "2 of 3 running: db-svc, web-svc");
        assert_eq!(shop.ports.len(), 1, "the same port once");
        assert_eq!(shop.ports[0].url.as_deref(), Some("http://localhost:8080"));
        assert_eq!(running.more, 0);
        let targets = project_targets(&containers, "shop");
        let ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["id-web", "id-db"]);
    }

    #[test]
    fn long_lists_point_to_the_containers_page() {
        let containers: Vec<Container> = (0..11)
            .map(|i| container(&format!("c{i:02}"), ContainerState::Running, None))
            .collect();
        let running = running(&containers);
        assert_eq!(running.rows.len(), MAX_ROWS);
        assert_eq!(running.more, 3);
        assert_eq!(more_text(running.more), "3 more on the Containers page");
        assert_eq!(more_text(0), "");
    }
}
