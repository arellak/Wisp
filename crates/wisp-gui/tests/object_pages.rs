#![allow(clippy::unwrap_used)]

mod common;

use common::{Frame, Recorded, check, headless, render, snapshot_dir, start};
use slint::{
    ComponentHandle, LogicalPosition, Model, SharedString,
    platform::{Key, PointerEventButton, WindowEvent, software_renderer::MinimalSoftwareWindow},
};
use wisp_core::EngineState;
use wisp_gui::{
    services::{
        Update,
        docker::{
            ActionUpdate, NetworkRequest, NetworkSpec, Request, Target, VolumePrune, VolumeRequest,
            VolumeSpec,
            objects::{IpamPool, NetworkDetail, NetworkEndpoint, VolumeDetail},
        },
    },
    state::{
        resources::{
            Change, ComposeLabels, Container, ContainerState, FeedStatus, Network, Snapshot, Volume,
        },
        store,
    },
    ui::{self, AppWindow, NetworkForm, NetworkState, Page, ResourceKind, VolumeForm, VolumeState},
};

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 720;
const FIRST_ROW: (f32, f32) = (332.0, 245.0);
const ROW_HEIGHT: f32 = 32.0;
const SEARCH_FIELD: (f32, f32) = (1036.0, 102.0);
const CLEAR_SEARCH: (f32, f32) = (1140.0, 102.0);

fn container(i: usize, volumes: &[&str]) -> Container {
    Container {
        id: format!("{i:064x}"),
        name: format!("svc-{i}"),
        image: "app:1".to_owned(),
        image_id: "sha256:1".to_owned(),
        state: ContainerState::Running,
        oom_killed: false,
        status: "Up".to_owned(),
        created: 1_700_000_000,
        ports: Vec::new(),
        compose: (i == 0).then(|| ComposeLabels {
            project: "shop".to_owned(),
            service: Some("db".to_owned()),
            ..ComposeLabels::default()
        }),
        volumes: volumes.iter().map(|v| (*v).to_owned()).collect(),
        transition: None,
    }
}

fn volume(name: &str, anonymous: bool) -> Volume {
    Volume {
        name: name.to_owned(),
        driver: "local".to_owned(),
        anonymous,
        project: name.starts_with("shop_").then(|| "shop".to_owned()),
        ..Volume::default()
    }
}

fn network(name: &str, subnet: &str) -> Network {
    Network {
        id: format!("id-{name}"),
        name: name.to_owned(),
        driver: if name == "host" { "host" } else { "bridge" }.to_owned(),
        scope: "local".to_owned(),
        subnets: vec![subnet.to_owned()],
        ..Network::default()
    }
}

fn snapshot() -> Snapshot {
    Snapshot {
        containers: vec![
            container(0, &["shop_data"]),
            container(1, &["shop_data", "cache"]),
        ],
        images: Vec::new(),
        volumes: vec![
            volume("shop_data", false),
            volume("cache", false),
            volume("old", false),
            volume(&"f".repeat(64), true),
        ],
        networks: vec![
            network("bridge", "172.17.0.0/16"),
            network("host", ""),
            network("shop_default", "172.20.0.0/16"),
        ],
    }
}

fn press(app: &AppWindow, key: impl Into<SharedString>) {
    let text = key.into();
    let window = app.window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

fn click_row(app: &AppWindow, row: usize) {
    #[allow(clippy::cast_precision_loss)]
    click(app, (FIRST_ROW.0, FIRST_ROW.1 + row as f32 * ROW_HEIGHT));
}

fn click(app: &AppWindow, (x, y): (f32, f32)) {
    let position = LogicalPosition::new(x, y);
    let window = app.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    for pressed in [true, false] {
        window.dispatch_event(if pressed {
            WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            }
        } else {
            WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            }
        });
    }
}

/// Types into a page's search field, navigates away and back, and clears the field again.
fn search_survives_navigation(
    app: &AppWindow,
    window: &MinimalSoftwareWindow,
    page: Page,
    rows: impl Fn(&AppWindow) -> usize,
    search: impl Fn(&AppWindow) -> SharedString,
) {
    app.set_page(page);
    render(window);
    let all = rows(app);
    assert!(all > 0, "{page:?}");
    click(app, SEARCH_FIELD);
    for key in ["z", "z", "z"] {
        press(app, key);
    }
    assert_eq!(search(app), "zzz", "{page:?}");
    assert_eq!(rows(app), 0, "{page:?}");

    app.set_page(Page::Dashboard);
    render(window);
    app.set_page(page);
    render(window);
    assert_eq!(
        search(app),
        "zzz",
        "GH-175: {page:?} keeps the visible query",
    );
    assert_eq!(rows(app), 0, "{page:?}");

    click(app, CLEAR_SEARCH);
    assert_eq!(
        search(app),
        "",
        "{page:?}: the retained query shows a Clear button",
    );
    assert_eq!(rows(app), all, "{page:?}: a blank field shows every row");
}

fn table_luminance(frame: &Frame) -> u32 {
    frame.mean_luminance(260, 300, 600, 200)
}

#[test]
fn volumes_and_networks_pages() {
    let window = headless(WIDTH, HEIGHT);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    app.invoke_apply_theme(ui::ThemePreference::Light);
    let snapshots = snapshot_dir();
    let shot = |what: &str| {
        let frame = render(&window);
        check(&frame, what, snapshots.as_deref());
        frame
    };

    start(&app, &context, EngineState::Running);
    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(snapshot()))]),
    );

    app.set_page(Page::Volumes);
    let volumes = app.global::<VolumeState>();
    assert_eq!(volumes.get_stats().summary, "4 volumes, 2 in use");
    let rows = app.get_volumes();
    let in_use: Vec<(String, String)> = (0..rows.row_count())
        .map(|i| rows.row_data(i).unwrap())
        .map(|row| (row.name.to_string(), row.in_use.to_string()))
        .collect();
    assert_eq!(in_use[0], ("cache".to_owned(), "In use".to_owned()));
    assert_eq!(in_use[3], ("shop_data".to_owned(), "In use (2)".to_owned()));
    let choices = volumes.get_prune_choices();
    assert_eq!(
        choices.row_data(0).unwrap().detail,
        "1 volume. Measure sizes to see the space.",
    );
    assert_eq!(
        choices.row_data(1).unwrap().detail,
        "2 volumes. Measure sizes to see the space.",
    );

    volumes.invoke_compute_sizes();
    assert!(volumes.get_sizing());
    assert_eq!(recorded.take(), [Request::Volume(VolumeRequest::Sizes)]);
    store::apply(
        &app,
        &context,
        Update::Action(ActionUpdate::VolumeSizes(Ok(vec![
            ("shop_data".to_owned(), 52_000_000),
            ("old".to_owned(), 1_500),
            ("f".repeat(64), -1),
        ]))),
    );
    assert!(!volumes.get_sizing());
    assert_eq!(
        app.get_volumes().row_data(3).unwrap().size,
        "52.0MB",
        "sizes come from the engine's disk usage",
    );
    assert_eq!(
        volumes.get_prune_choices().row_data(1).unwrap().detail,
        "2 volumes, at least 1.50kB to reclaim.",
    );
    volumes.invoke_sort_requested(3);
    volumes.invoke_sort_requested(3);
    assert_eq!(volumes.get_sort().column, 3);
    assert_eq!(
        app.get_volumes().row_data(0).unwrap().name,
        "shop_data",
        "largest first",
    );
    let page = shot("volumes");

    click_row(&app, 0);
    assert_eq!(volumes.get_selection().name, "shop_data");
    press(&app, Key::Delete);
    assert!(
        table_luminance(&shot("volumes-confirm-delete")) < table_luminance(&page),
        "Delete asks first",
    );
    press(&app, Key::Escape);
    click_row(&app, 0);
    press(&app, Key::Return);
    assert_eq!(
        recorded.take(),
        [Request::Volume(VolumeRequest::Inspect(
            "shop_data".to_owned()
        ))],
        "Enter opens the details",
    );
    assert!(volumes.get_detail().loading);
    store::apply(
        &app,
        &context,
        Update::Action(ActionUpdate::VolumeDetail(
            "shop_data".to_owned(),
            Ok(VolumeDetail {
                name: "shop_data".to_owned(),
                driver: "local".to_owned(),
                mountpoint: "/var/lib/docker/volumes/shop_data/_data".to_owned(),
                scope: "local".to_owned(),
                created: "2026-12-11T10:00:00Z".to_owned(),
                labels: vec![("com.docker.compose.project".to_owned(), "shop".to_owned())],
                options: Vec::new(),
            }),
        )),
    );
    let detail = volumes.get_detail();
    assert!(!detail.loading && detail.error.is_empty());
    let tabs: Vec<SharedString> = detail.tabs.iter().collect();
    assert_eq!(tabs, ["Overview", "Containers (2)", "Labels (1)", "Files"]);
    let users = detail.sections.row_data(1).unwrap().items;
    assert_eq!(users.row_data(0).unwrap().key, "svc-0");
    shot("volumes-details");
    press(&app, Key::Escape);

    std::fs::create_dir_all(&context.downloads_dir).unwrap();
    let suggested = volumes.invoke_suggest_export("shop_data".into());
    assert!(suggested.ends_with("shop_data.tar"), "{suggested}");
    let _ = std::fs::remove_file(suggested.as_str());
    assert!(
        volumes
            .invoke_check_export(suggested.clone(), false)
            .is_empty(),
    );
    assert!(
        !volumes
            .invoke_check_export("relative.tar".into(), false)
            .is_empty(),
    );
    std::fs::write(suggested.as_str(), b"backup").unwrap();
    assert!(
        volumes
            .invoke_check_export(suggested.clone(), false)
            .contains("Replace"),
        "GH-179: an existing backup needs consent",
    );
    volumes.invoke_export(suggested.clone(), false);
    assert!(recorded.take().is_empty(), "no export without consent");
    assert!(
        volumes
            .invoke_check_export(suggested.clone(), true)
            .is_empty(),
    );
    std::fs::remove_file(suggested.as_str()).unwrap();
    assert!(
        !volumes
            .invoke_check_import(suggested.clone(), "".into())
            .is_empty(),
    );
    assert!(
        !volumes
            .invoke_check(VolumeForm {
                name: "bad name".into(),
                driver: "".into(),
                labels: "".into(),
            })
            .is_empty(),
    );
    volumes.invoke_create(VolumeForm {
        name: "data".into(),
        driver: "".into(),
        labels: "team=web".into(),
    });
    volumes.invoke_export(suggested.clone(), true);
    volumes.invoke_prune(1);
    volumes.invoke_remove();
    assert_eq!(
        recorded.take(),
        [
            Request::Volume(VolumeRequest::Create(VolumeSpec {
                name: "data".to_owned(),
                driver: "local".to_owned(),
                labels: vec![("team".to_owned(), "web".to_owned())],
            })),
            Request::Volume(VolumeRequest::Export {
                name: "shop_data".to_owned(),
                path: suggested.as_str().into(),
                replace: true,
            }),
            Request::Volume(VolumeRequest::Prune(VolumePrune::All)),
            Request::Volume(VolumeRequest::Remove(vec!["shop_data".to_owned()])),
        ],
    );

    store::apply(&app, &context, Update::Action(ActionUpdate::EngineRequired));
    volumes.invoke_compute_sizes();
    store::apply(&app, &context, Update::Action(ActionUpdate::EngineRequired));
    assert!(
        !volumes.get_sizing(),
        "a refused request does not spin forever",
    );
    recorded.take();

    app.set_page(Page::Networks);
    let networks = app.global::<NetworkState>();
    assert_eq!(networks.get_stats().summary, "3 networks, 1 custom");
    let row = app.get_networks().row_data(2).unwrap();
    assert_eq!(
        (row.name.as_str(), row.subnet.as_str()),
        ("shop_default", "172.20.0.0/16"),
    );
    assert!(app.get_networks().row_data(0).unwrap().predefined);
    shot("networks");

    app.invoke_resource_clicked(ResourceKind::Networks, 0, false, false);
    app.invoke_resource_clicked(ResourceKind::Networks, 2, true, false);
    assert_eq!(networks.get_selection().removable, 1);
    networks.invoke_remove();
    assert_eq!(
        recorded.take(),
        [Request::Network(NetworkRequest::Remove(vec![Target {
            id: "id-shop_default".to_owned(),
            name: "shop_default".to_owned(),
        }]))],
        "bridge is never sent",
    );
    app.invoke_resource_clicked(ResourceKind::Networks, 2, false, false);
    networks.invoke_inspect();
    assert_eq!(
        recorded.take(),
        [Request::Network(NetworkRequest::Inspect(
            "id-shop_default".to_owned()
        ))],
    );
    store::apply(
        &app,
        &context,
        Update::Action(ActionUpdate::NetworkDetail(
            "id-shop_default".to_owned(),
            Ok(NetworkDetail {
                id: "id-shop_default".to_owned(),
                name: "shop_default".to_owned(),
                driver: "bridge".to_owned(),
                scope: "local".to_owned(),
                pools: vec![IpamPool {
                    subnet: "172.20.0.0/16".to_owned(),
                    gateway: "172.20.0.1".to_owned(),
                }],
                endpoints: vec![NetworkEndpoint {
                    container: "svc-0".to_owned(),
                    ipv4: "172.20.0.2/16".to_owned(),
                    ipv6: String::new(),
                }],
                ..NetworkDetail::default()
            }),
        )),
    );
    let detail = networks.get_detail();
    let endpoint = detail
        .sections
        .row_data(1)
        .unwrap()
        .items
        .row_data(0)
        .unwrap();
    assert_eq!(
        (endpoint.key.as_str(), endpoint.value.as_str()),
        ("svc-0", "172.20.0.2/16"),
    );

    let form = |subnet: &str, gateway: &str| NetworkForm {
        name: "backend".into(),
        subnet: subnet.into(),
        gateway: gateway.into(),
        internal: false,
        labels: "".into(),
    };
    assert!(
        networks
            .invoke_check(form("172.30.0.0/16", "172.30.0.1"))
            .is_empty(),
    );
    assert!(
        !networks
            .invoke_check(form("172.30.0.0/16", "10.0.0.1"))
            .is_empty(),
    );
    networks.invoke_create(form("172.30.0.0/16", ""));
    networks.invoke_prune();
    assert_eq!(
        recorded.take(),
        [
            Request::Network(NetworkRequest::Create(NetworkSpec {
                name: "backend".to_owned(),
                subnet: Some("172.30.0.0/16".to_owned()),
                ..NetworkSpec::default()
            })),
            Request::Network(NetworkRequest::Prune),
        ],
    );

    app.invoke_apply_theme(ui::ThemePreference::Dark);
    shot("networks-dark");

    search_survives_navigation(
        &app,
        &window,
        Page::Volumes,
        |app| app.get_volumes().row_count(),
        AppWindow::get_volume_search,
    );
    search_survives_navigation(
        &app,
        &window,
        Page::Networks,
        |app| app.get_networks().row_count(),
        AppWindow::get_network_search,
    );
    search_survives_navigation(
        &app,
        &window,
        Page::Compose,
        |app| app.get_compose_projects().row_count(),
        AppWindow::get_compose_search,
    );
    app.hide().unwrap();
}
