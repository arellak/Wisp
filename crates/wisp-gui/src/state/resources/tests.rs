use slint::Model;

use super::*;
use crate::{
    services::docker::events::{DockerEvent, EventType, Plan, plan},
    state::resources::{ComposeLabels, ContainerState, Filter, Snapshot, Volume},
    ui::StatusTone,
};

fn container(id: &str, name: &str, state: ContainerState) -> Container {
    Container {
        id: id.to_owned(),
        name: name.to_owned(),
        image: "alpine".to_owned(),
        image_id: "sha256:alpine".to_owned(),
        oom_killed: false,
        state,
        status: format!("{} (details)", state.label()),
        created: 0,
        ports: Vec::new(),
        compose: None,
        volumes: Vec::new(),
        transition: None,
    }
}

fn in_project(mut container: Container, project: &str) -> Container {
    container.compose = Some(ComposeLabels {
        project: project.to_owned(),
        service: Some(container.name.clone()),
        config_files: Some(format!("C:\\{project}\\compose.yaml")),
        working_dir: Some(format!("C:\\{project}")),
    });
    container
}

fn event(kind: EventType, action: &str, id: &str) -> Plan {
    plan(DockerEvent::parse(kind, action, id).expect("a tracked event"))
}

fn names(resources: &Resources) -> Vec<(String, ContainerState)> {
    resources
        .containers
        .items()
        .into_iter()
        .map(|c| (c.name, c.state))
        .collect()
}

#[test]
fn container_lifecycle_from_events() {
    let resources = Resources::default();
    let view = resources.view();
    view.apply_all([Change::Reset(Box::new(Snapshot {
        containers: vec![container("b", "web", ContainerState::Running)],
        ..Snapshot::default()
    }))]);

    let created = event(EventType::Container, "create", "a");
    assert_eq!(
        created.change, None,
        "a create event lacks the container data",
    );
    view.apply_all([Change::Containers {
        scope: Scope::Ids(vec!["a".to_owned()]),
        items: vec![container("a", "db", ContainerState::Created)],
    }]);
    assert_eq!(
        names(&resources),
        [
            ("db".to_owned(), ContainerState::Created),
            ("web".to_owned(), ContainerState::Running),
        ],
    );

    let started = event(EventType::Container, "start", "a");
    view.apply_all(started.change);
    assert_eq!(
        resources.containers.get("a").unwrap().state,
        ContainerState::Running,
    );

    let died = event(EventType::Container, "die", "b");
    view.apply_all(died.change);
    let web = resources.containers.get("b").unwrap();
    assert_eq!(web.state, ContainerState::Exited);
    assert_eq!(web.status, "Exited", "stale details are not kept");

    let destroyed = event(EventType::Container, "destroy", "b");
    view.apply_all(destroyed.change);
    assert_eq!(
        names(&resources),
        [("db".to_owned(), ContainerState::Running)],
    );
}

#[test]
fn a_filtered_refresh_removes_containers_that_are_gone() {
    let resources = Resources::default();
    let view = resources.view();
    view.apply_all([Change::Reset(Box::new(Snapshot {
        containers: vec![
            container("a", "a", ContainerState::Running),
            container("b", "b", ContainerState::Running),
        ],
        ..Snapshot::default()
    }))]);
    view.apply_all([Change::Containers {
        scope: Scope::Ids(vec!["a".to_owned(), "c".to_owned()]),
        items: vec![container("c", "c", ContainerState::Created)],
    }]);
    assert_eq!(
        names(&resources),
        [
            ("b".to_owned(), ContainerState::Running),
            ("c".to_owned(), ContainerState::Created),
        ],
    );
}

#[test]
fn compose_projects_follow_container_labels() {
    let resources = Resources::default();
    let view = resources.view();
    view.apply_all([Change::Reset(Box::new(Snapshot {
        containers: vec![
            in_project(
                container("1", "shop-web-1", ContainerState::Running),
                "shop",
            ),
            in_project(container("2", "shop-db-1", ContainerState::Running), "shop"),
            in_project(container("3", "blog-web-1", ContainerState::Exited), "blog"),
            container("4", "loose", ContainerState::Running),
        ],
        ..Snapshot::default()
    }))]);
    let row = |i| resources.projects.row_data(i).unwrap();
    assert_eq!(resources.projects.row_count(), 2);
    assert_eq!(row(0).name, "blog");
    assert_eq!(row(0).status, "Stopped");
    assert_eq!(row(1).name, "shop");
    assert_eq!(row(1).status, "Running");
    assert_eq!(row(1).tone, StatusTone::Success);
    assert_eq!(row(1).containers, "2 containers");
    assert_eq!(row(1).config_files, "C:\\shop\\compose.yaml");

    view.apply_all(event(EventType::Container, "die", "2").change);
    assert_eq!(row(1).status, "Running (1/2)");
    assert_eq!(row(1).tone, StatusTone::Warning);

    view.apply_all(event(EventType::Container, "destroy", "3").change);
    assert_eq!(resources.projects.row_count(), 1);
}

#[test]
fn image_events_relist_and_split_tags_into_rows() {
    let resources = Resources::default();
    let view = resources.view();
    assert_eq!(
        event(EventType::Image, "pull", "alpine:3").refresh,
        Some(crate::services::docker::events::Refresh::Images),
    );
    view.apply_all([Change::Images(vec![
        Image {
            id: "sha256:1".to_owned(),
            tags: vec!["alpine:3".to_owned(), "alpine:latest".to_owned()],
            created: 0,
            size: 7_800_000,
        },
        Image {
            id: "sha256:2".to_owned(),
            tags: Vec::new(),
            created: 0,
            size: 0,
        },
    ])]);
    let rows = || -> Vec<_> {
        (0..resources.images.row_count())
            .map(|i| resources.images.row_data(i).unwrap())
            .map(|row| format!("{}:{} {}", row.repository, row.tag, row.size))
            .collect()
    };
    assert_eq!(
        rows(),
        ["alpine:3 7.80MB", "alpine:latest 7.80MB"],
        "dangling images are hidden by default",
    );
    resources.images.set_filter(&Filter {
        search: String::new(),
        show_all: true,
        grouped: false,
    });
    assert_eq!(
        rows(),
        [
            "<none>:<none> 0B",
            "alpine:3 7.80MB",
            "alpine:latest 7.80MB",
        ],
    );
}

#[test]
fn volume_and_network_removals_apply_at_once() {
    let resources = Resources::default();
    let view = resources.view();
    view.apply_all([
        Change::Volumes(vec![Volume {
            name: "data".to_owned(),
            driver: "local".to_owned(),
            ..Volume::default()
        }]),
        Change::Networks(vec![Network {
            id: "n1".to_owned(),
            name: "bridge".to_owned(),
            driver: "bridge".to_owned(),
            scope: "local".to_owned(),
            ..Network::default()
        }]),
    ]);
    view.apply_all(event(EventType::Volume, "destroy", "data").change);
    view.apply_all(event(EventType::Network, "destroy", "n1").change);
    assert!(resources.volumes.is_empty());
    assert!(resources.networks.is_empty());
}

#[test]
fn a_resync_keeps_the_selection_of_surviving_rows() {
    let resources = Resources::default();
    let view = resources.view();
    let snapshot = |ids: &[&str]| {
        Change::Reset(Box::new(Snapshot {
            containers: ids
                .iter()
                .map(|id| container(id, id, ContainerState::Running))
                .collect(),
            ..Snapshot::default()
        }))
    };
    view.apply_all([snapshot(&["a", "b", "c"])]);
    resources.containers.click(1, false, false);
    resources.containers.click(2, true, false);
    view.apply_all([snapshot(&["b", "d"])]);
    assert_eq!(resources.containers.selected(), ["b"]);

    view.apply_all([Change::Clear]);
    assert!(resources.containers.is_empty());
    assert!(resources.projects.is_empty());
    assert!(resources.containers.selected().is_empty());
}

#[test]
fn oom_killed_containers_say_so_until_they_run_again() {
    let resources = Resources::default();
    let view = resources.view();
    let killed = Container {
        oom_killed: true,
        ..container("1", "web", ContainerState::Exited)
    };
    view.apply_all([Change::Containers {
        scope: Scope::All,
        items: vec![killed.clone()],
    }]);
    let row = resources.containers.row_data(0).unwrap();
    assert_eq!(
        (row.state.as_str(), row.tone),
        ("Out of memory", StatusTone::Danger),
    );

    view.apply_all([Change::Containers {
        scope: Scope::Ids(vec!["1".to_owned()]),
        items: vec![Container {
            state: ContainerState::Running,
            ..killed
        }],
    }]);
    assert_eq!(resources.containers.row_data(0).unwrap().state, "Running");
}

#[test]
fn intermediate_states_do_not_unlock_a_restart_or_paused_stop() {
    use crate::{services::docker::ContainerOp, state::actions};

    for (op, initial, intermediate, finished) in [
        (
            ContainerOp::Restart,
            ContainerState::Running,
            ContainerState::Exited,
            ContainerState::Running,
        ),
        (
            ContainerOp::Stop,
            ContainerState::Paused,
            ContainerState::Running,
            ContainerState::Exited,
        ),
    ] {
        for event in [true, false] {
            let resources = Resources::default();
            let view = resources.view();
            view.apply_all([
                Change::Reset(Box::new(Snapshot {
                    containers: vec![container("1", "web", initial)],
                    ..Snapshot::default()
                })),
                Change::Transition {
                    ids: vec!["1".to_owned()],
                    generation: 1,
                    op: Some(op),
                },
            ]);
            let change = |state| {
                if event {
                    Change::ContainerState {
                        id: "1".to_owned(),
                        state,
                    }
                } else {
                    Change::Containers {
                        scope: Scope::All,
                        items: vec![container("1", "web", state)],
                    }
                }
            };
            view.apply_all([change(intermediate)]);
            assert!(actions::targets(op, &resources.containers.items()).is_empty());
            assert!(resources.containers.row_data(0).unwrap().busy);
            view.apply_all([change(finished)]);
            assert!(!resources.containers.row_data(0).unwrap().busy);
        }
    }
}

#[test]
fn a_requested_stop_shows_until_the_container_has_stopped() {
    use crate::{services::docker::ContainerOp, state::actions};

    let resources = Resources::default();
    let view = resources.view();
    let running = container("1", "web", ContainerState::Running);
    view.apply_all([Change::Reset(Box::new(Snapshot {
        containers: vec![running.clone()],
        ..Snapshot::default()
    }))]);
    let stopping = |resources: &Resources| {
        view.apply_all([Change::Transition {
            ids: vec!["1".to_owned()],
            generation: 1,
            op: Some(ContainerOp::Stop),
        }]);
        resources.containers.row_data(0).unwrap()
    };
    let row = stopping(&resources);
    assert_eq!(
        (row.state.as_str(), row.tone),
        ("Stopping…", StatusTone::Info),
    );
    let marked = resources.containers.items();
    assert!(actions::targets(ContainerOp::Stop, &marked).is_empty());
    assert!(!actions::container_selection(&marked).can_stop);

    view.apply_all([Change::Containers {
        scope: Scope::Ids(vec!["1".to_owned()]),
        items: vec![running.clone()],
    }]);
    assert_eq!(
        resources.containers.row_data(0).unwrap().state,
        "Stopping…",
        "a refresh with the same state keeps the transition",
    );

    view.apply_all([Change::ContainerState {
        id: "1".to_owned(),
        state: ContainerState::Exited,
    }]);
    assert_eq!(resources.containers.row_data(0).unwrap().state, "Exited");
    view.apply_all([
        Change::Transition {
            ids: vec!["1".to_owned()],
            generation: 2,
            op: Some(ContainerOp::Start),
        },
        Change::Transition {
            ids: vec!["1".to_owned()],
            generation: 1,
            op: None,
        },
    ]);
    assert_eq!(
        resources.containers.row_data(0).unwrap().state,
        "Starting…",
        "a late stop response cannot clear a later start",
    );

    view.apply_all([Change::Containers {
        scope: Scope::All,
        items: vec![running],
    }]);
    stopping(&resources);
    view.apply_all([Change::Transition {
        ids: vec!["1".to_owned()],
        generation: 1,
        op: None,
    }]);
    let row = resources.containers.row_data(0).unwrap();
    assert_eq!(row.state, "Running", "a failed stop clears the transition");
    assert!(actions::container_selection(&resources.containers.items()).can_stop);
}
