#![allow(clippy::unwrap_used)]

mod common;

use std::time::Instant;

use common::{Recorded, check, headless, render, snapshot_dir, start};
use serde_json::json;
use slint::{ComponentHandle, Model};
use wisp_core::EngineState;
use wisp_gui::{
    services::{
        Update,
        docker::{
            ContainerOp, DetailCommand, DetailUpdate, LogSince, Request, Target,
            detail::{ContainerInspect, MountKind, MountPoint, PublishedPort, StatsSample},
            detail_service::InFlight,
        },
    },
    state::{
        logs::{LineSplitter, LogEntry, LogSource},
        resources::{Change, Container, ContainerState, FeedStatus, Protocol, Snapshot},
        store,
        timestamp::Timestamp,
    },
    ui::{self, AppWindow, DetailStatus, Page},
};

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 720;
const ID: &str = "c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00";

fn container(state: ContainerState) -> Container {
    Container {
        id: ID.to_owned(),
        name: "web".to_owned(),
        image: "nginx:1.27".to_owned(),
        image_id: "sha256:nginx".to_owned(),
        state,
        oom_killed: false,
        status: "Up 5 minutes".to_owned(),
        created: 1_700_000_000,
        ports: Vec::new(),
        compose: None,
        volumes: Vec::new(),
        transition: None,
    }
}

fn inspect() -> ContainerInspect {
    ContainerInspect {
        json: json!({
            "Id": ID,
            "Name": "/web",
            "State": {"Status": "running", "Pid": 42},
            "Config": {"Env": ["PATH=/usr/bin", "DB_PASSWORD=hunter2"]},
        }),
        env: vec!["PATH=/usr/bin".to_owned(), "DB_PASSWORD=hunter2".to_owned()],
        mounts: vec![MountPoint {
            kind: MountKind::Bind,
            name: None,
            source: "/mnt/c/Users/me/site".to_owned(),
            destination: "/usr/share/nginx/html".to_owned(),
            read_only: true,
        }],
        ports: vec![PublishedPort {
            container_port: 80,
            protocol: Protocol::Tcp,
            host_ip: Some("0.0.0.0".to_owned()),
            host_port: Some(8080),
        }],
    }
}

fn lines(count: usize, from: usize) -> Vec<LogEntry> {
    let mut splitter = LineSplitter::default();
    let mut out = Vec::new();
    for i in from..from + count {
        let level = if i % 7 == 0 {
            "\u{1b}[31mERROR\u{1b}[0m"
        } else {
            "\u{1b}[32mINFO\u{1b}[0m"
        };
        let text = format!(
            "2026-12-11T10:00:{:02}.{:03}Z {level} GET /api/items/{i} status=\u{1b}[42m200\u{1b}[0m\n",
            i / 1000 % 60,
            i % 1000,
        );
        splitter.push(LogSource::Stdout, text.as_bytes(), &mut out);
    }
    out
}

fn detail(app: &AppWindow, context: &wisp_gui::state::StoreContext, update: DetailUpdate) {
    store::apply(app, context, Update::Detail(update));
}

fn sample(second: i64) -> StatsSample {
    StatsSample {
        read: Some(Timestamp {
            secs: 1_796_983_200 + second,
            nanos: 0,
        }),
        cpu_total: 1_000 + u64::try_from(second).unwrap() * 30,
        system_cpu: 10_000 + u64::try_from(second).unwrap() * 1_000,
        previous_cpu_total: 1_000 + u64::try_from(second - 1).unwrap() * 30,
        previous_system_cpu: 10_000 + u64::try_from(second - 1).unwrap() * 1_000,
        online_cpus: 4,
        memory_used: (40 + u64::try_from(second).unwrap()) << 20,
        memory_limit: 2 << 30,
        net_rx: u64::try_from(second).unwrap() * 4_000,
        net_tx: u64::try_from(second).unwrap() * 1_000,
        block_read: 0,
        block_write: u64::try_from(second).unwrap() * 8_192,
        pids: 3,
    }
}

#[test]
fn container_detail_view() {
    let window = headless(WIDTH, HEIGHT);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    app.invoke_apply_theme(ui::ThemePreference::Dark);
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
        Update::Resources(vec![Change::Reset(Box::new(Snapshot {
            containers: vec![container(ContainerState::Running)],
            ..Snapshot::default()
        }))]),
    );
    app.set_page(Page::Containers);
    render(&window);
    app.invoke_resource_clicked(ui::ResourceKind::Containers, 0, false, false);
    app.invoke_open_container(ui::DetailTab::First);
    assert_eq!(
        recorded.take(),
        [Request::Detail(DetailCommand::Open {
            session: 1,
            id: ID.to_owned(),
            since: LogSince::All,
            stats: false,
        })],
    );
    let opened = app.get_container_detail();
    assert!(opened.open);
    assert_eq!(opened.name, "web");
    assert_eq!(opened.state, "Running");
    assert!(opened.can_stop && opened.can_exec && !opened.can_start);

    let pushed = Instant::now();
    detail(
        &app,
        &context,
        DetailUpdate::Logs {
            session: 1,
            lines: lines(500, 0),
            dropped: 0,
            in_flight: InFlight::default(),
        },
    );
    eprintln!("applied 500 log lines in {:?}", pushed.elapsed());
    assert_eq!(
        app.get_container_detail().status,
        DetailStatus::Loading,
        "the inspect result is still on its way",
    );
    assert_eq!(app.get_container_logs().row_count(), 500);
    assert_eq!(app.get_container_log_revision(), 1);
    let logs = shot("detail-logs");

    app.invoke_container_log_search_changed("error".into());
    let search = app.get_container_log_search();
    assert_eq!(search.count, 72, "every seventh of 500 lines");
    let row = app.invoke_container_log_find(true);
    assert_eq!(row, 0);
    assert_eq!(app.get_container_log_search().current, 1);
    assert_eq!(
        app.invoke_container_log_find(false),
        497,
        "wraps to the newest match",
    );
    let hits = app.get_container_logs().row_data(497).unwrap().hits;
    assert_eq!(hits.row_count(), 1);
    shot("detail-logs-search");

    app.invoke_container_log_options_changed(ui::LogOptions {
        follow: false,
        timestamps: true,
        since: 0,
    });
    assert!(
        app.get_container_logs()
            .row_data(0)
            .unwrap()
            .text
            .starts_with("2026-12-11T10:00:00.000Z ERROR"),
    );
    assert!(recorded.take().is_empty(), "timestamps need no new request");
    app.invoke_container_log_options_changed(ui::LogOptions {
        follow: true,
        timestamps: true,
        since: 3,
    });
    assert_eq!(
        recorded.take(),
        [Request::Detail(DetailCommand::Logs {
            session: 2,
            since: LogSince::Last(std::time::Duration::from_secs(15 * 60)),
        })],
    );
    assert_eq!(app.get_container_logs().row_count(), 0);
    detail(
        &app,
        &context,
        DetailUpdate::Logs {
            session: 1,
            lines: lines(10, 0),
            dropped: 0,
            in_flight: InFlight::default(),
        },
    );
    assert_eq!(
        app.get_container_logs().row_count(),
        0,
        "a batch for the previous query is dropped",
    );
    detail(
        &app,
        &context,
        DetailUpdate::Inspected {
            session: 1,
            result: Ok(Box::new(inspect())),
        },
    );
    assert_eq!(
        app.get_container_detail().status,
        DetailStatus::Ready,
        "GH-182: a new log range does not orphan the pending inspect result",
    );

    let started = Instant::now();
    for batch in 0..100 {
        detail(
            &app,
            &context,
            DetailUpdate::Logs {
                session: 2,
                lines: lines(1_000, batch * 1_000),
                dropped: 0,
                in_flight: InFlight::default(),
            },
        );
        if batch % 10 == 0 {
            render(&window);
        }
    }
    eprintln!(
        "100k lines in 1k batches with frames: {:?}",
        started.elapsed(),
    );
    assert_eq!(
        app.get_container_logs().row_count(),
        10_000,
        "the ring buffer keeps the newest lines",
    );
    assert!(
        app.get_container_logs()
            .row_data(9_999)
            .unwrap()
            .text
            .ends_with("/api/items/99999 status=200"),
    );
    let following = shot("detail-logs-following");
    assert_ne!(logs.pixels, following.pixels);

    detail(
        &app,
        &context,
        DetailUpdate::LogsEnded {
            session: 2,
            error: None,
        },
    );
    assert!(!app.get_container_detail().log_note.is_empty());

    app.set_container_tab(1);
    app.invoke_container_tab_changed(1);
    assert_eq!(
        recorded.take(),
        [Request::Detail(DetailCommand::Stats(false))],
    );
    let rows = app.get_container_inspect();
    let keys: Vec<String> = rows.iter().map(|r| r.key.to_string()).collect();
    assert!(keys.contains(&"State".to_owned()), "{keys:?}");
    let state = keys.iter().position(|k| k == "State").unwrap();
    app.invoke_container_inspect_toggled(i32::try_from(state).unwrap());
    assert!(app.get_container_inspect().row_count() > keys.len());
    shot("detail-inspect");

    app.set_container_tab(2);
    let env = app.get_container_detail().env;
    assert_eq!(env.row_count(), 2);
    assert!(env.row_data(1).unwrap().secret);
    assert!(!env.row_data(0).unwrap().secret);
    shot("detail-env");

    app.set_container_tab(3);
    let opened = app.get_container_detail();
    assert_eq!(
        opened.mounts.row_data(0).unwrap().source,
        r"C:\Users\me\site",
    );
    assert_eq!(
        opened.ports.row_data(0).unwrap().url,
        "http://localhost:8080",
    );
    shot("detail-mounts");

    app.set_container_tab(4);
    app.invoke_container_tab_changed(4);
    assert_eq!(
        recorded.take(),
        [Request::Detail(DetailCommand::Stats(true))],
    );
    for second in 1..=30 {
        detail(
            &app,
            &context,
            DetailUpdate::Stats {
                session: 1,
                sample: sample(second),
            },
        );
    }
    let tiles = app.get_container_usage();
    assert_eq!(tiles.row_count(), 4);
    assert_eq!(tiles.row_data(0).unwrap().value, "12.0%");
    shot("detail-stats");

    app.invoke_container_detail_action(ui::ContainerOp::Stop);
    app.invoke_container_detail_action(ui::ContainerOp::Stop);
    app.invoke_open_terminal();
    let target = Target {
        id: ID.to_owned(),
        name: "web".to_owned(),
    };
    assert_eq!(
        recorded.take(),
        [
            Request::Containers {
                generation: 1,
                op: ContainerOp::Stop,
                targets: vec![target.clone()],
            },
            Request::OpenTerminal(target),
        ],
    );

    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::ContainerState {
            id: ID.to_owned(),
            state: ContainerState::Exited,
        }]),
    );
    let stopped = app.get_container_detail();
    assert_eq!(stopped.state, "Exited");
    assert!(stopped.can_start && !stopped.can_exec);

    start(&app, &context, EngineState::Stopped);
    app.invoke_open_terminal();
    assert!(
        recorded.take().is_empty(),
        "no exec while the engine is stopped",
    );
    detail(&app, &context, DetailUpdate::EngineStopped { session: 1 });
    store::apply(&app, &context, Update::Resources(vec![Change::Clear]));
    assert_eq!(
        app.get_container_detail().status,
        DetailStatus::EngineStopped,
    );
    assert!(
        !app.get_container_detail().removed,
        "a cleared list is not a removal",
    );
    shot("detail-engine-stopped");

    start(&app, &context, EngineState::Running);
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(Snapshot {
            containers: vec![container(ContainerState::Exited)],
            ..Snapshot::default()
        }))]),
    );
    app.invoke_close_container();
    render(&window);
    app.invoke_resource_clicked(ui::ResourceKind::Containers, 0, false, false);
    app.invoke_open_container(ui::DetailTab::First);
    assert!(matches!(
        recorded.take().as_slice(),
        [
            Request::Detail(DetailCommand::Close),
            Request::Detail(DetailCommand::Open { .. }),
        ],
    ));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::ContainerRemoved(ID.to_owned())]),
    );
    let gone = app.get_container_detail();
    assert!(
        gone.removed,
        "GH-183: removing the last container is a removal",
    );
    assert_eq!(gone.state, "Removed");
    assert!(!gone.can_start && !gone.can_stop && !gone.can_restart && !gone.can_exec);

    app.set_page(Page::Images);
    render(&window);
    assert_eq!(recorded.take(), [Request::Detail(DetailCommand::Close)]);
    assert!(!app.get_container_detail().open);
    assert_eq!(
        app.get_container_logs().row_count(),
        0,
        "closing frees the lines",
    );
    app.hide().unwrap();
}
