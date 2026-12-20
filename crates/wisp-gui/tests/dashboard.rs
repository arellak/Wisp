#![allow(clippy::unwrap_used)]

mod common;

use std::{cell::Cell, rc::Rc};

use common::{Recorded, check, headless, render, snapshot_dir, start};
use slint::{
    ComponentHandle, LogicalPosition, Model,
    platform::{PointerEventButton, WindowEvent},
};
use wisp_core::{
    EngineState,
    metrics::{EngineUsage, HostUsage, MemoryUsage, MetricsSample, ProcessUsage, VmUsage},
    resources::EngineStats,
    state::{ApiClient, LazyStart},
};
use wisp_gui::{
    services::{MetricsUpdate, TroubleshootUpdate, Update, docker::Request},
    state::{
        Connection, Offline, OfflineReason,
        resources::{
            Change, ComposeLabels, Container, ContainerState, PortMapping, Protocol, Snapshot,
        },
        store,
    },
    ui::{DashboardData, Page},
};
use wisp_ipc::EngineVersions;

fn stats(lazy: bool) -> EngineStats {
    EngineStats {
        memory_current: 512 * MIB,
        memory_max: None,
        memory_file: 0,
        vm_memory: None,
        oom_kills: 0,
        cpu_usage_usec: 0,
        cpu_throttled_usec: 0,
        last_reclaim: None,
        lazy_start: lazy.then(|| LazyStart {
            at: 1_797_071_216,
            client: ApiClient {
                pid: Some(28_220),
                exe: Some("docker.exe".to_owned()),
                parent: Some("pwsh.exe".to_owned()),
            },
            request: "GET /containers/json".to_owned(),
        }),
    }
}

/// Clicks down the engine card's left column until its Start button answers.
fn click_engine_start(app: &wisp_gui::ui::AppWindow, started: &Cell<u32>) {
    let window = app.window();
    let mut y = ENGINE_CARD_TOP;
    while started.get() == 0 && y < ENGINE_CARD_TOP + 360.0 {
        let position = LogicalPosition::new(ENGINE_BUTTON_X, y);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        window.dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        y += 4.0;
    }
}

const WIDTH: u32 = 1180;
/// Below the count tiles, which open other pages.
const ENGINE_CARD_TOP: f32 = 270.0;
const ENGINE_BUTTON_X: f32 = 300.0;
const HEIGHT: u32 = 720;
const MIB: u64 = 1 << 20;

fn sample(at: u64, used_mib: u64) -> MetricsSample {
    MetricsSample {
        at,
        host: HostUsage {
            wispd: Some(ProcessUsage {
                working_set: 18 * MIB,
                cpu_percent: Some(0.1),
            }),
            vmmem: Some(ProcessUsage {
                working_set: 900 * MIB,
                cpu_percent: Some(2.0),
            }),
        },
        vm: Some(VmUsage {
            mem_total: 16 << 30,
            mem_available: 12 << 30,
            cpus: 8,
            load: [0.1, 0.1, 0.1],
        }),
        engine: Some(EngineUsage {
            memory: MemoryUsage {
                used: (used_mib - 50) * MIB,
                current: used_mib * MIB,
                max: Some(4 << 30),
                anon: (used_mib - 50) * MIB,
                file: 50 * MIB,
            },
            cpu_percent: Some(1.5 + (at % 7) as f64),
            ..EngineUsage::default()
        }),
        ..MetricsSample::default()
    }
}

fn container(i: u16, state: ContainerState, project: Option<&str>) -> Container {
    Container {
        id: format!("{i:064x}"),
        name: format!("svc-{i}"),
        image: "nginx:1.27".to_owned(),
        image_id: format!("sha256:{:064x}", 1),
        state,
        oom_killed: false,
        status: "Up 5 minutes".to_owned(),
        created: 0,
        volumes: Vec::new(),
        ports: vec![PortMapping {
            public: Some(8000 + i),
            private: 80,
            protocol: Protocol::Tcp,
        }],
        compose: project.map(|project| ComposeLabels {
            project: project.to_owned(),
            service: Some(format!("web{i}")),
            config_files: None,
            working_dir: None,
        }),
        transition: None,
    }
}

#[test]
fn dashboard_shows_live_data() {
    let window = headless(WIDTH, HEIGHT);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    let snapshots = snapshot_dir();
    let data = app.global::<DashboardData>();

    #[cfg(windows)]
    {
        use wisp_core::ErrorCode;
        use wisp_gui::ui::WslSetup;

        let failure = |code| EngineState::Failed {
            code,
            message: "WSL is not installed".to_owned(),
        };
        start(&app, &context, EngineState::NotInstalled);
        assert!(!data.get_wsl_missing());
        start(&app, &context, failure(ErrorCode::WslMissing));
        assert!(data.get_wsl_missing());
        assert_eq!(data.get_wsl_setup(), WslSetup::Idle);
        check(
            &render(&window),
            "dashboard-wsl-offer",
            snapshots.as_deref(),
        );
        data.set_wsl_setup(WslSetup::Confirming);
        check(
            &render(&window),
            "dashboard-wsl-confirm",
            snapshots.as_deref(),
        );
        start(&app, &context, failure(ErrorCode::WslTooOld));
        assert!(!data.get_wsl_missing());
        assert_eq!(data.get_wsl_setup(), WslSetup::Idle);
    }

    app.set_page(Page::Dashboard);
    start(&app, &context, EngineState::NotInstalled);
    let engine = app.get_engine();
    assert!(engine.can_start, "GH-173: Start installs a missing engine");
    assert!(
        engine.detail.contains("installs it first"),
        "{}",
        engine.detail,
    );
    let started = Rc::new(Cell::new(0));
    let clicks = started.clone();
    app.on_start_engine(move || clicks.set(clicks.get() + 1));
    render(&window);
    click_engine_start(&app, &started);
    assert_eq!(started.get(), 1, "the engine card's Start sends a start");

    start(&app, &context, EngineState::Stopped);
    check(&render(&window), "dashboard-stopped", snapshots.as_deref());
    assert!(data.get_stopped_note().contains("starts automatically"));

    start(&app, &context, EngineState::Running);
    let history = (1..=150).map(|i| sample(i * 2_000, 200 + i)).collect();
    store::apply(
        &app,
        &context,
        Update::Metrics(MetricsUpdate::History(history)),
    );
    assert!(!data.get_footer().known, "history is not a live reading");
    store::apply(
        &app,
        &context,
        Update::Metrics(MetricsUpdate::Sample(Box::new(sample(302_000, 512)))),
    );
    let tiles = data.get_tiles();
    assert_eq!(tiles.row_count(), 3);
    assert_eq!(tiles.row_data(0).unwrap().value, "512MiB");
    assert_eq!(
        tiles.row_data(0).unwrap().detail,
        "462MiB anon · 50MiB file\n462MiB excl. inactive cache",
    );
    assert_eq!(tiles.row_data(2).unwrap().value, "900MiB");
    assert!(tiles.row_data(1).unwrap().line.starts_with("M0 "));

    store::apply(
        &app,
        &context,
        Update::EngineVersions(Some(EngineVersions {
            transport: None,
            agent: "0.1.0".to_owned(),
            dockerd: Some("29.1.3".to_owned()),
            containerd: Some("v2.2.1".to_owned()),
        })),
    );
    let details = app.get_engine_details();
    assert!(
        details
            .iter()
            .any(|row| row.key == "Docker" && row.value == "29.1.3, containerd v2.2.1"),
    );
    assert!(!details.iter().any(|row| row.key == "Started by"));
    store::apply(&app, &context, Update::Stats(Box::new(stats(true))));
    let details = app.get_engine_details();
    assert_eq!(details.row_data(1).unwrap().key, "Started by");
    assert_eq!(
        details.row_data(1).unwrap().value,
        "docker.exe (pwsh.exe), GET /containers/json",
        "GH-171: the engine card names the client that started the engine",
    );

    let containers = vec![
        container(1, ContainerState::Running, Some("shop")),
        container(2, ContainerState::Running, Some("shop")),
        container(3, ContainerState::Running, None),
        container(4, ContainerState::Exited, None),
    ];
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(Snapshot {
            containers,
            ..Snapshot::default()
        }))]),
    );
    let running = data.get_running();
    assert_eq!(running.row_count(), 2);
    let counts = data.get_counts();
    assert_eq!(counts.row_data(0).unwrap().value, "4");
    assert_eq!(counts.row_data(0).unwrap().detail, "3 running");

    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::ContainerState {
            id: format!("{:064x}", 3),
            state: ContainerState::Exited,
        }]),
    );
    let activity = data.get_activity();
    assert_eq!(activity.row_data(0).unwrap().text, "svc-3 stopped");
    assert!(activity.iter().any(|item| item.text == "Engine running"));

    data.invoke_stop_project("shop".into());
    data.invoke_stop_project("shop".into());
    data.invoke_stop_container(format!("{:064x}", 1).as_str().into());
    match recorded.take().as_slice() {
        [Request::Containers { targets, .. }] => assert_eq!(targets.len(), 2),
        other => panic!("expected one stop request, got {other:?}"),
    }
    assert!(data.get_running().row_data(0).unwrap().busy);
    data.invoke_open_page(Page::Images);
    assert_eq!(app.get_page(), Page::Images);
    app.set_page(Page::Dashboard);
    check(&render(&window), "dashboard-running", snapshots.as_deref());

    store::apply(
        &app,
        &context,
        Update::Troubleshoot(TroubleshootUpdate::DockerDesktop(vec![
            "Docker Desktop.exe".to_owned(),
        ])),
    );
    assert!(
        data.get_coexistence()
            .starts_with("Docker Desktop is running"),
    );
    check(
        &render(&window),
        "dashboard-coexistence",
        snapshots.as_deref(),
    );

    assert!(data.get_footer().known);
    start(&app, &context, EngineState::Stopping);
    assert!(!data.get_footer().known);
    store::apply(
        &app,
        &context,
        Update::Metrics(MetricsUpdate::Sample(Box::new(sample(304_000, 700)))),
    );
    start(&app, &context, EngineState::Running);
    assert!(
        !data.get_footer().known,
        "a late sample came from the old engine",
    );
    assert_eq!(tiles.row_data(0).unwrap().value, "--");
    store::apply(
        &app,
        &context,
        Update::Metrics(MetricsUpdate::Sample(Box::new(sample(306_000, 250)))),
    );
    assert_eq!(tiles.row_data(0).unwrap().value, "250MiB");
    assert!(data.get_footer().known);
    store::apply(&app, &context, Update::Metrics(MetricsUpdate::Unavailable));
    assert!(!data.get_footer().known, "metrics subscription ended");
    assert_eq!(tiles.row_data(0).unwrap().value, "--");
    store::apply(
        &app,
        &context,
        Update::Metrics(MetricsUpdate::Sample(Box::new(sample(308_000, 260)))),
    );
    assert!(data.get_footer().known);
    store::apply(
        &app,
        &context,
        Update::Connection(Connection::Offline(Offline {
            reason: OfflineReason::Failed,
            message: "lost connection".to_owned(),
        })),
    );
    assert!(!data.get_footer().known);
    assert_eq!(tiles.row_data(1).unwrap().value, "--");
}
