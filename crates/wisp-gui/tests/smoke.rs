#![allow(clippy::unwrap_used)]

mod common;

use common::{Frame, Recorded, check, headless, render, snapshot_dir, start};
use slint::{ComponentHandle, Model, PhysicalSize};
use wisp_core::EngineState;
use wisp_gui::{
    services::Update,
    state::{
        resources::{
            Change, ComposeLabels, Container, ContainerState, FeedStatus, Image, Network,
            PortMapping, Protocol, Snapshot, Volume,
        },
        store,
    },
    ui::{EnginePhase, Page, ResourceKind, Theme, ThemePreference},
};

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 720;
const GALLERY_HEIGHT: u32 = 2400;

const RESOURCE_PAGES: [Page; 5] = [
    Page::Containers,
    Page::Compose,
    Page::Images,
    Page::Volumes,
    Page::Networks,
];

const PAGES: [Page; 9] = [
    Page::Dashboard,
    Page::Containers,
    Page::Compose,
    Page::Images,
    Page::Volumes,
    Page::Networks,
    Page::Settings,
    Page::Troubleshoot,
    Page::Gallery,
];

fn sample_snapshot() -> Snapshot {
    let containers = (0..40)
        .map(|i| Container {
            id: format!("{i:064x}"),
            name: format!("shop-web-{i}"),
            image: "nginx:1.27".to_owned(),
            image_id: format!("sha256:{:064x}", 7),
            oom_killed: false,
            state: if i % 3 == 0 {
                ContainerState::Exited
            } else {
                ContainerState::Running
            },
            status: "Up 5 minutes".to_owned(),
            created: 0,
            ports: vec![PortMapping {
                public: Some(8000 + i),
                private: 80,
                protocol: Protocol::Tcp,
            }],
            compose: Some(ComposeLabels {
                project: format!("shop{}", i % 4),
                service: Some("web".to_owned()),
                config_files: Some(r"C:\shop\compose.yaml".to_owned()),
                working_dir: Some(r"C:\shop".to_owned()),
            }),
            volumes: Vec::new(),
            transition: None,
        })
        .collect();
    Snapshot {
        containers,
        images: vec![Image {
            id: format!("sha256:{:064x}", 7),
            tags: vec!["nginx:1.27".to_owned(), "nginx:latest".to_owned()],
            created: 0,
            size: 192_000_000,
        }],
        volumes: vec![Volume {
            name: "shop_data".to_owned(),
            driver: "local".to_owned(),
            project: Some("shop".to_owned()),
            ..Volume::default()
        }],
        networks: vec![Network {
            id: "n1".to_owned(),
            name: "bridge".to_owned(),
            driver: "bridge".to_owned(),
            scope: "local".to_owned(),
            ..Network::default()
        }],
    }
}

#[test]
fn renders_every_page_in_light_and_dark() {
    let window = headless(WIDTH, HEIGHT);
    let (app, context) = common::window(&Recorded::default());
    app.show().unwrap();
    assert!(app.get_show_gallery(), "tests run as debug builds");
    assert_eq!(app.get_engine().phase, EnginePhase::Connecting);

    start(&app, &context, EngineState::Stopped);
    assert_eq!(app.get_engine().phase, EnginePhase::Stopped);
    assert!(app.get_engine().can_start);

    let snapshots = snapshot_dir();
    let mut backgrounds = Vec::new();
    for (preference, name) in [
        (ThemePreference::Light, "light"),
        (ThemePreference::Dark, "dark"),
    ] {
        app.invoke_apply_theme(preference);
        assert_eq!(
            app.global::<Theme>().get_dark(),
            preference == ThemePreference::Dark,
        );
        for page in PAGES {
            app.set_page(page);
            let what = format!("{page:?}-{name}").to_lowercase();
            check(&render(&window), &what, snapshots.as_deref());
        }

        app.set_page(Page::Settings);
        app.set_settings_tab(4);
        check(
            &render(&window),
            &format!("about-{name}"),
            snapshots.as_deref(),
        );
        app.set_settings_tab(0);

        app.set_page(Page::Gallery);
        window.set_size(PhysicalSize::new(WIDTH, GALLERY_HEIGHT));
        check(
            &render(&window),
            &format!("gallery-full-{name}"),
            snapshots.as_deref(),
        );
        window.set_size(PhysicalSize::new(WIDTH, HEIGHT));

        app.set_page(Page::Dashboard);
        backgrounds.push(Frame::luminance(
            render(&window).at(WIDTH - 20, HEIGHT - 20),
        ));
    }
    assert!(
        backgrounds[0] > backgrounds[1],
        "the light theme must be brighter than the dark theme: {backgrounds:?}",
    );

    start(&app, &context, EngineState::Running);
    assert!(app.get_engine().can_stop);
    for page in RESOURCE_PAGES {
        app.set_page(page);
        check(
            &render(&window),
            &format!("{page:?}-loading").to_lowercase(),
            snapshots.as_deref(),
        );
    }

    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(sample_snapshot()))]),
    );
    assert_eq!(
        app.get_containers().row_count(),
        44,
        "GH-297: 40 containers under 4 Compose group rows",
    );
    assert_eq!(app.get_images().row_count(), 2);
    assert_eq!(app.get_images().row_data(0).unwrap().in_use, "In use (40)");
    assert_eq!(app.get_compose_projects().row_count(), 4);
    for page in RESOURCE_PAGES {
        app.set_page(page);
        check(
            &render(&window),
            &format!("{page:?}-rows").to_lowercase(),
            snapshots.as_deref(),
        );
    }

    app.set_page(Page::Containers);
    app.invoke_resource_clicked(ResourceKind::Containers, 1, false, false);
    assert!(app.get_containers().row_data(1).unwrap().selected);
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::ContainerRemoved(format!("{:064x}", 0))]),
    );
    assert_eq!(app.get_containers().row_count(), 43);
    render(&window);

    app.hide().unwrap();
}
