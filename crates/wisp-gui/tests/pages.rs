#![allow(clippy::unwrap_used)]

mod common;

use std::time::Instant;

use common::{Frame, Recorded, check, headless, render, snapshot_dir, start};
use slint::{
    ComponentHandle, LogicalPosition, Model, SharedString,
    platform::{Key, PointerEventButton, WindowEvent},
};
use wisp_core::EngineState;
use wisp_gui::{
    services::{
        Update,
        docker::{ActionUpdate, ContainerOp, PruneScope, Request, Target, control},
    },
    state::{
        pull::{PullLine, PullPhase, PullView},
        resources::{
            Change, ComposeLabels, Container, ContainerState, FeedStatus, Image, PortMapping,
            Protocol, Snapshot,
        },
        store,
    },
    ui::{self, AppWindow, ListFilter, Page, ResourceKind, RestartChoice, RunForm},
};

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 720;
const CONTAINERS: usize = 200;
const IMAGES: usize = 100;
const LARGE: usize = 500;
/// Inside the Image column, clear of the name links and the row buttons.
const FIRST_ROW: (f32, f32) = (560.0, 249.0);
const ROW_HEIGHT: f32 = 40.0;
const CHECK_X: f32 = 251.0;
const HEADER_Y: f32 = 213.0;
/// The left edge of the Actions column; its first button is Start or Stop.
const ACTIONS_X: f32 = 1010.0;
const FIRST_IMAGE_ROW: (f32, f32) = (560.0, 245.0);
const IMAGE_ROW_HEIGHT: f32 = 32.0;

fn image_id(i: usize) -> String {
    format!("sha256:{i:04x}{:060x}", 0)
}

fn state(i: usize) -> ContainerState {
    match i % 5 {
        0 => ContainerState::Exited,
        1 => ContainerState::Paused,
        2 => ContainerState::Created,
        _ => ContainerState::Running,
    }
}

fn snapshot(count: usize) -> Snapshot {
    let containers = (0..count)
        .map(|i| Container {
            id: format!("{i:064x}"),
            name: format!("svc-{i:03}"),
            image: format!("app-{}:latest", i % 10),
            image_id: image_id(i % 10),
            oom_killed: false,
            state: state(i),
            status: "Up 5 minutes".to_owned(),
            created: 1_700_000_000 + i64::try_from(i).unwrap(),
            ports: vec![PortMapping {
                public: Some(8000 + u16::try_from(i).unwrap()),
                private: 80,
                protocol: Protocol::Tcp,
            }],
            compose: (i % 4 == 0).then(|| ComposeLabels {
                project: format!("shop{}", i % 3),
                service: Some("web".to_owned()),
                config_files: Some(r"C:\shop\compose.yaml".to_owned()),
                working_dir: Some(r"C:\shop".to_owned()),
            }),
            volumes: Vec::new(),
            transition: None,
        })
        .collect();
    let images = (0..IMAGES)
        .map(|i| Image {
            id: image_id(i),
            tags: if i % 10 == 9 && i >= 10 {
                Vec::new()
            } else {
                vec![format!("app-{i}:latest")]
            },
            created: 1_700_000_000,
            size: 1_000_000 * i64::try_from(i + 1).unwrap(),
        })
        .collect();
    Snapshot {
        containers,
        images,
        ..Snapshot::default()
    }
}

fn press(app: &AppWindow, key: impl Into<SharedString>) {
    let text = key.into();
    let window = app.window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

fn with_modifier(app: &AppWindow, modifier: Key, key: impl Into<SharedString>) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: modifier.into(),
    });
    press(app, key);
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: modifier.into(),
    });
}

fn click_row(app: &AppWindow, row: usize) {
    click_at(app, FIRST_ROW, ROW_HEIGHT, row);
}

fn click_image_row(app: &AppWindow, row: usize) {
    click_at(app, FIRST_IMAGE_ROW, IMAGE_ROW_HEIGHT, row);
}

fn click_at(app: &AppWindow, first: (f32, f32), height: f32, row: usize) {
    #[allow(clippy::cast_precision_loss)]
    click(app, (first.0, first.1 + row as f32 * height));
}

fn click(app: &AppWindow, (x, y): (f32, f32)) {
    let position = LogicalPosition::new(x, y);
    let window = app.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}

/// What the search field and the toolbar checkboxes do.
fn filter(app: &AppWindow, kind: ResourceKind, search: &str, show_all: bool, grouped: bool) {
    let filter = ListFilter {
        search: search.into(),
        show_all,
        grouped,
    };
    match kind {
        ResourceKind::Images => app.set_image_filter(filter.clone()),
        _ => app.set_container_filter(filter.clone()),
    }
    app.invoke_resource_filter_changed(kind, filter);
}

fn names(app: &AppWindow) -> Vec<String> {
    let rows = app.get_containers();
    (0..rows.row_count())
        .map(|i| rows.row_data(i).unwrap())
        .map(|row| {
            if row.group {
                format!("[{}]", row.name)
            } else {
                row.name.to_string()
            }
        })
        .collect()
}

/// The overlay of a dialog darkens the table area.
fn table_luminance(frame: &Frame) -> u32 {
    frame.mean_luminance(260, 300, 600, 200)
}

#[test]
fn containers_and_images_pages_with_data() {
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
    let loaded = Instant::now();
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(snapshot(CONTAINERS)))]),
    );
    eprintln!("reset with {CONTAINERS} containers: {:?}", loaded.elapsed());

    app.set_page(Page::Containers);
    assert!(
        app.get_container_filter().grouped,
        "GH-297: Compose projects show as groups by default",
    );
    filter(&app, ResourceKind::Containers, "", true, false);
    assert_eq!(
        app.get_containers().row_count(),
        CONTAINERS,
        "stopped containers show by default",
    );
    assert_eq!(
        app.get_container_stats().summary,
        "200 containers, 80 running",
    );
    let plain = shot("containers-200");

    click_row(&app, 0);
    assert_eq!(
        app.get_container_selection().count,
        1,
        "a click on the first row selects it",
    );
    assert_eq!(app.get_container_selection().names, "svc-000");
    with_modifier(&app, Key::Shift, Key::DownArrow);
    with_modifier(&app, Key::Shift, Key::DownArrow);
    let selection = app.get_container_selection();
    assert_eq!(selection.count, 3);
    assert!(selection.can_start && selection.can_stop && selection.can_unpause);
    assert!(
        !selection.can_pause,
        "svc-000..002 are exited, paused and created",
    );

    app.invoke_container_action(ui::ContainerOp::Start);
    app.invoke_container_action(ui::ContainerOp::Unpause);
    assert_eq!(
        recorded.take(),
        [
            Request::Containers {
                generation: 1,
                op: ContainerOp::Start,
                targets: vec![
                    Target {
                        id: format!("{:064x}", 0),
                        name: "svc-000".to_owned(),
                    },
                    Target {
                        id: format!("{:064x}", 2),
                        name: "svc-002".to_owned(),
                    },
                ],
            },
            Request::Containers {
                generation: 2,
                op: ContainerOp::Unpause,
                targets: vec![Target {
                    id: format!("{:064x}", 1),
                    name: "svc-001".to_owned(),
                }],
            },
        ],
    );

    let selection = app.get_container_selection();
    assert!(
        !selection.can_start && !selection.can_unpause,
        "GH-286: nothing applies while the requests are under way",
    );
    let settle = |generation, ids| {
        store::apply(
            &app,
            &context,
            Update::Action(ActionUpdate::ContainersSettled { generation, ids }),
        );
    };
    settle(1, vec![format!("{:064x}", 0), format!("{:064x}", 2)]);
    settle(2, vec![format!("{:064x}", 1)]);
    assert!(app.get_container_selection().can_start);

    press(&app, Key::Delete);
    let confirm = shot("containers-confirm-delete");
    assert!(
        table_luminance(&confirm) < table_luminance(&plain),
        "Delete opens the confirmation",
    );
    press(&app, Key::Escape);
    app.invoke_remove_containers(true);
    assert!(matches!(
        recorded.take().as_slice(),
        [Request::Containers { op: ContainerOp::Remove { volumes: true }, targets, .. }] if targets.len() == 3,
    ));
    settle(3, (0..3).map(|i| format!("{i:064x}")).collect());

    let removed = |recorded: &Recorded| match recorded.take().as_slice() {
        [
            Request::Containers {
                op: ContainerOp::Remove { volumes },
                targets,
                ..
            },
        ] if targets.len() == 1 => *volumes,
        other => panic!("expected one removal, got {other:?}"),
    };
    click_row(&app, 1);
    press(&app, Key::Delete);
    press(&app, Key::Tab);
    press(&app, " ");
    press(&app, Key::Escape);
    assert!(recorded.take().is_empty(), "Cancel removes nothing");
    click_row(&app, 2);
    press(&app, Key::Delete);
    for _ in 0..3 {
        press(&app, Key::Tab);
    }
    press(&app, Key::Return);
    assert!(
        !removed(&recorded),
        "GH-192: the option ticked before Cancel is not carried over",
    );
    click_row(&app, 3);
    press(&app, Key::Delete);
    press(&app, Key::Tab);
    press(&app, " ");
    press(&app, Key::Tab);
    press(&app, Key::Tab);
    press(&app, Key::Return);
    assert!(removed(&recorded), "an explicit opt-in removes the volumes");
    click_row(&app, 4);
    press(&app, Key::Delete);
    for _ in 0..3 {
        press(&app, Key::Tab);
    }
    press(&app, Key::Return);
    assert!(!removed(&recorded), "the next deletion starts unchecked");
    for (generation, i) in [(4, 2), (5, 3), (6, 4)] {
        settle(generation, vec![format!("{i:064x}")]);
    }

    click_row(&app, 0);
    with_modifier(&app, Key::Control, "a");
    assert_eq!(
        app.get_container_selection().count,
        i32::try_from(CONTAINERS).unwrap(),
    );
    press(&app, Key::Escape);
    assert_eq!(app.get_container_selection().count, 0);

    click(&app, (CHECK_X, FIRST_ROW.1));
    click(&app, (CHECK_X, FIRST_ROW.1 + 2.0 * ROW_HEIGHT));
    assert_eq!(
        app.get_container_selection().count,
        2,
        "GH-296: a row's checkbox adds it to the selection",
    );
    click(&app, (CHECK_X, HEADER_Y));
    assert_eq!(
        app.get_container_selection().count,
        0,
        "GH-296: the header checkbox clears a partial selection",
    );
    click(&app, (CHECK_X, HEADER_Y));
    assert_eq!(
        app.get_container_selection().count,
        i32::try_from(CONTAINERS).unwrap(),
        "GH-296: and then selects every row",
    );
    press(&app, Key::Escape);
    recorded.take();
    let mut x = ACTIONS_X;
    while recorded.take().is_empty() && x < ACTIONS_X + 100.0 {
        click(&app, (x, FIRST_ROW.1));
        x += 4.0;
    }
    assert!(
        x < ACTIONS_X + 100.0,
        "GH-296: the row's first action button sends a request",
    );
    assert_eq!(
        app.get_container_selection().names,
        "svc-000",
        "GH-296: a row button acts on its own row only",
    );
    press(&app, Key::Escape);

    app.invoke_resource_sort_requested(ResourceKind::Containers, 2);
    assert_eq!(app.get_container_sort().column, 2);
    assert_eq!(app.get_containers().row_data(0).unwrap().state, "Running");
    app.invoke_resource_sort_requested(ResourceKind::Containers, 4);
    app.invoke_resource_sort_requested(ResourceKind::Containers, 4);
    assert_eq!(
        app.get_containers().row_data(0).unwrap().name,
        "svc-199",
        "newest first",
    );
    app.invoke_resource_sort_requested(ResourceKind::Containers, 0);

    filter(&app, ResourceKind::Containers, "svc-01", false, false);
    assert_eq!(
        names(&app),
        [
            "svc-011", "svc-013", "svc-014", "svc-016", "svc-018", "svc-019"
        ],
        "only active containers match without \"Show stopped\"",
    );
    filter(&app, ResourceKind::Containers, "", true, true);
    let grouped = names(&app);
    assert_eq!(&grouped[..1], ["[shop0]"]);
    assert_eq!(grouped.iter().filter(|n| n.starts_with('[')).count(), 3);
    assert_eq!(grouped.len(), CONTAINERS + 3);
    let header = app.get_containers().row_data(0).unwrap();
    assert!(header.group && header.expanded);
    assert_eq!(header.members, "17 containers");
    shot("containers-grouped");
    click_row(&app, 0);
    assert_eq!(
        names(&app).len(),
        CONTAINERS + 3 - 17,
        "a header click collapses its group",
    );
    filter(&app, ResourceKind::Containers, "", true, false);

    let bumped = Instant::now();
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::ContainerState {
            id: format!("{:064x}", 0),
            state: ContainerState::Running,
        }]),
    );
    eprintln!(
        "one event with {CONTAINERS} containers: {:?}",
        bumped.elapsed(),
    );

    app.set_page(Page::Images);
    let shown = app.get_images().row_count();
    assert_eq!(shown, IMAGES - 9, "dangling images are hidden by default");
    assert_eq!(app.get_image_stats().summary, "100 images, 10 in use");
    let first = app.get_images().row_data(0).unwrap();
    assert_eq!(
        (first.repository.as_str(), first.in_use.as_str()),
        ("app-0", "In use (20)"),
    );
    filter(&app, ResourceKind::Images, "", true, false);
    assert_eq!(app.get_images().row_count(), IMAGES);
    let estimate = app.get_prune_estimate();
    assert_eq!((estimate.dangling_count, estimate.unused_count), (9, 90));
    app.invoke_resource_sort_requested(ResourceKind::Images, 5);
    app.invoke_resource_sort_requested(ResourceKind::Images, 5);
    assert_eq!(
        app.get_images().row_data(0).unwrap().size,
        "100MB",
        "largest first",
    );
    let images = shot("images-100");

    // The title can move to another image while inspection is in flight.
    click_image_row(&app, 1);
    app.invoke_inspect_image();
    assert_eq!(app.get_image_detail().reference, "app-98:latest");
    let first_inspect = app.get_image_detail().generation;
    assert_eq!(
        recorded.take(),
        [Request::InspectImage(image_id(98), first_inspect)],
    );
    let reply = |request, returned| {
        store::apply(
            &app,
            &context,
            Update::Action(ActionUpdate::ImageDetail(
                image_id(request),
                app.get_image_detail().generation,
                Ok(control::ImageDetail {
                    id: image_id(returned),
                    layers: Vec::new(),
                    labels: vec![("from".into(), "reply".into())],
                }),
            )),
        );
    };
    reply(97, 97);
    assert!(app.get_image_detail().loading);
    reply(98, 97);
    assert!(!app.get_image_detail().error.is_empty());
    assert_eq!(app.get_image_detail().labels.row_count(), 0);
    app.invoke_inspect_image();
    let second_inspect = app.get_image_detail().generation;
    assert_ne!(first_inspect, second_inspect);
    assert_eq!(
        recorded.take(),
        [Request::InspectImage(image_id(98), second_inspect)],
    );
    let late_failure = || {
        store::apply(
            &app,
            &context,
            Update::Action(ActionUpdate::ImageDetail(
                image_id(98),
                first_inspect,
                Err("old inspection".into()),
            )),
        );
    };
    late_failure();
    assert!(app.get_image_detail().loading);
    assert!(app.get_image_detail().error.is_empty());
    reply(98, 98);
    late_failure();
    assert!(app.get_image_detail().error.is_empty());
    assert_eq!(app.get_image_detail().labels.row_count(), 1);

    click_image_row(&app, 0);
    assert_eq!(app.get_image_selection().reference, image_id(99));
    press(&app, Key::Return);
    assert_eq!(
        recorded.take(),
        [Request::InspectImage(
            image_id(99),
            app.get_image_detail().generation
        )],
        "Enter opens the details",
    );
    assert!(app.get_image_detail().loading);
    store::apply(
        &app,
        &context,
        Update::Action(ActionUpdate::ImageDetail(
            image_id(99),
            app.get_image_detail().generation,
            Ok(control::ImageDetail {
                id: image_id(99),
                layers: vec![control::ImageLayer {
                    created: 1_700_000_000,
                    created_by: "/bin/sh -c #(nop)  CMD [\"sh\"]".to_owned(),
                    size: 0,
                }],
                labels: vec![(
                    "org.opencontainers.image.title".to_owned(),
                    "app".to_owned(),
                )],
            }),
        )),
    );
    let detail = app.get_image_detail();
    assert!(!detail.loading);
    assert_eq!(detail.layers.row_data(0).unwrap().command, "CMD [\"sh\"]");
    let details = shot("images-details");
    assert_ne!(
        table_luminance(&details),
        table_luminance(&images),
        "GH-299: the image details replace the list",
    );
    press(&app, Key::Escape);

    let flow = app.global::<ui::PullFlow>();
    assert!(!flow.invoke_preview("Nginx".into()).error.is_empty());
    assert!(flow.invoke_preview("nginx".into()).valid);
    assert!(app.invoke_check_tag("me/app:1".into()).is_empty());
    let preview = app.invoke_preview_run(RunForm {
        gpu: "".into(),
        image: "nginx:1.27".into(),
        name: "web".into(),
        ports: "8080:80".into(),
        env: "".into(),
        volumes: "".into(),
        restart: RestartChoice::UnlessStopped,
    });
    assert_eq!(
        preview.command,
        "docker --host npipe:////./pipe/wisp-test-gui-smoke run -d --name web -p 8080:80 --restart unless-stopped nginx:1.27",
    );
    app.global::<ui::PullFlow>().invoke_start("alpine".into());
    app.invoke_prune_images(ui::PruneScope::Unused);
    app.invoke_tag_image("me/app:1".into());
    let sent = recorded.take();
    assert_eq!(sent[0], Request::Pull("alpine:latest".to_owned()));
    assert_eq!(sent[1], Request::PruneImages(PruneScope::Unused));
    assert!(matches!(
        &sent[2],
        Request::TagImage { repository, tag, .. } if repository == "me/app" && tag == "1",
    ));

    store::apply(
        &app,
        &context,
        Update::Action(ActionUpdate::Pull(PullView {
            reference: "alpine:latest".to_owned(),
            phase: PullPhase::Running,
            message: String::new(),
            failure: None,
            overall: None,
            lines: vec![
                PullLine {
                    id: Some("latest".to_owned()),
                    status: "Pulling from library/alpine".to_owned(),
                    progress: String::new(),
                    fraction: None,
                },
                PullLine {
                    id: Some("a258b2a6b59a".to_owned()),
                    status: "Downloading".to_owned(),
                    progress: "1.049MB/3.624MB".to_owned(),
                    fraction: Some(0.29),
                },
            ],
        })),
    );
    app.set_page(Page::Dashboard);
    render(&window);
    app.set_page(Page::Images);
    render(&window);
    let pulling = shot("images-pull-running");
    assert!(
        pulling.mean_luminance(260, 600, 600, 80) < images.mean_luminance(260, 600, 600, 80),
        "a running pull reopens its dialog",
    );
    press(&app, Key::Escape);
    assert_eq!(
        recorded.take(),
        [Request::CancelPull],
        "Escape cancels a running pull",
    );

    app.set_page(Page::Containers);
    let large = Instant::now();
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(snapshot(LARGE)))]),
    );
    render(&window);
    let loaded = large.elapsed();
    let mut slowest = std::time::Duration::ZERO;
    for i in 0..20 {
        let started = Instant::now();
        store::apply(
            &app,
            &context,
            Update::Resources(vec![Change::ContainerState {
                id: format!("{i:064x}"),
                state: ContainerState::Paused,
            }]),
        );
        press(&app, Key::DownArrow);
        render(&window);
        slowest = slowest.max(started.elapsed());
    }
    eprintln!(
        "{LARGE} containers: reset and first frame {loaded:?}, slowest event + frame {slowest:?}",
    );
    assert_eq!(
        app.get_container_stats().summary,
        format!("{LARGE} containers, 192 running"),
    );
    app.set_page(Page::Images);
    render(&window);

    store::apply(&app, &context, Update::Action(ActionUpdate::EngineRequired));
    shot("images-engine-required");

    start(&app, &context, EngineState::Stopped);
    store::apply(&app, &context, Update::Feed(FeedStatus::Idle));
    store::apply(&app, &context, Update::Resources(vec![Change::Clear]));
    for page in [Page::Containers, Page::Images] {
        app.set_page(page);
        shot(&format!("{page:?}-stopped").to_lowercase());
    }
    app.hide().unwrap();
}
