#![allow(clippy::unwrap_used)]

mod common;

use common::{Recorded, check, headless, render, snapshot_dir, start};
use slint::{ComponentHandle, Model};
use wisp_core::EngineState;
use wisp_gui::{
    services::{
        Update,
        compose::ComposeCommand,
        docker::{DetailCommand, LogSince, Request},
    },
    state::{
        resources::{Change, ComposeLabels, Container, ContainerState, FeedStatus, Snapshot},
        store,
    },
    ui::{self, ComposeState, DetailTab, ListFilter, Page, ResourceKind},
};

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 720;

fn container(i: usize, name: &str, state: ContainerState, project: Option<&str>) -> Container {
    Container {
        id: format!("{i:064x}"),
        name: name.to_owned(),
        image: "alpine:3.20".to_owned(),
        image_id: "sha256:1".to_owned(),
        state,
        oom_killed: false,
        status: "Exited (0) 5 minutes ago".to_owned(),
        created: 1_700_000_000 + i64::try_from(i).unwrap(),
        ports: Vec::new(),
        compose: project.map(|project| ComposeLabels {
            project: project.to_owned(),
            service: Some(name.to_owned()),
            config_files: Some(r"C:\shop\compose.yaml".to_owned()),
            working_dir: Some(r"C:\shop".to_owned()),
        }),
        volumes: Vec::new(),
        transition: None,
    }
}

fn names(app: &ui::AppWindow) -> Vec<String> {
    let rows = app.get_containers();
    rows.iter()
        .map(|row| {
            if row.group {
                format!("[{}]", row.name)
            } else {
                row.name.to_string()
            }
        })
        .collect()
}

fn opened(sent: &[Request]) -> Option<(String, bool)> {
    sent.iter().find_map(|request| match request {
        Request::Detail(DetailCommand::Open {
            id, since, stats, ..
        }) => {
            assert_eq!(*since, LogSince::All);
            Some((id.clone(), *stats))
        }
        _ => None,
    })
}

#[test]
fn logs_are_one_step_from_the_containers_and_compose_lists() {
    let window = headless(WIDTH, HEIGHT);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    app.invoke_apply_theme(ui::ThemePreference::Light);
    let snapshots = snapshot_dir();
    let shot = |what: &str| {
        let frame = render(&window);
        check(&frame, what, snapshots.as_deref());
    };

    start(&app, &context, EngineState::Running);
    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(Snapshot {
            containers: vec![
                container(1, "job", ContainerState::Exited, None),
                container(2, "shop-web-1", ContainerState::Running, Some("shop")),
                container(3, "shop-db-1", ContainerState::Running, Some("shop")),
            ],
            ..Snapshot::default()
        }))]),
    );
    app.set_page(Page::Containers);
    let filter = ListFilter {
        search: "".into(),
        show_all: true,
        grouped: true,
    };
    app.set_container_filter(filter.clone());
    app.invoke_resource_filter_changed(ResourceKind::Containers, filter);
    assert_eq!(names(&app), ["[shop]", "shop-db-1", "shop-web-1", "job"]);
    shot("logs-containers-list");

    app.invoke_open_container_row(3, DetailTab::Logs);
    let detail = app.get_container_detail();
    assert!(detail.open, "the row's log button opens the detail page");
    assert_eq!(detail.name, "job");
    assert_eq!(app.get_container_tab(), 0, "on the Logs tab");
    assert_eq!(app.get_container_selection().names, "job");
    assert_eq!(
        opened(&recorded.take()),
        Some((format!("{:064x}", 1), false)),
        "a stopped container's log is read too",
    );
    shot("logs-stopped-container");
    app.invoke_close_container();
    recorded.take();

    app.invoke_resource_clicked(ResourceKind::Containers, 2, false, false);
    assert_eq!(app.get_container_selection().count, 1);
    app.invoke_open_container(DetailTab::Details);
    assert_eq!(app.get_container_detail().name, "shop-web-1");
    assert_eq!(app.get_container_tab(), 1, "Details opens the Inspect tab");
    app.invoke_close_container();
    app.invoke_open_container(DetailTab::Logs);
    assert_eq!(app.get_container_tab(), 0, "Logs opens the Logs tab");
    app.invoke_close_container();
    recorded.take();

    app.invoke_open_container_row(0, DetailTab::First);
    let compose = app.global::<ComposeState>();
    assert_eq!(
        app.get_page(),
        Page::Compose,
        "a group row opens its project",
    );
    assert!(compose.get_detail().open);
    assert_eq!(compose.get_detail().name, "shop");
    assert_eq!(compose.get_detail_tab(), 0);
    let sent = recorded.take();
    assert!(
        matches!(sent.as_slice(), [Request::Compose(ComposeCommand::Logs { project, .. })] if project.name == "shop"),
        "{sent:?}",
    );
    assert!(!app.get_container_detail().open);
    compose.invoke_close_project();
    recorded.take();

    app.set_page(Page::Containers);
    app.invoke_open_container_row(0, DetailTab::Logs);
    assert_eq!(app.get_page(), Page::Compose);
    assert_eq!(
        compose.get_detail_tab(),
        1,
        "the group's log button lands on the Logs tab",
    );
    shot("logs-compose-project");
    compose.invoke_close_project();

    app.invoke_resource_clicked(ResourceKind::Compose, 0, false, false);
    compose.invoke_open_project(DetailTab::Logs);
    assert!(compose.get_detail().open);
    assert_eq!(compose.get_detail_tab(), 1, "Logs on the Compose toolbar");
    compose.invoke_close_project();
    compose.invoke_open_project(DetailTab::First);
    assert_eq!(compose.get_detail_tab(), 0);
    compose.invoke_close_project();

    app.hide().unwrap();
}
