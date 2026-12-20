#![allow(clippy::unwrap_used)]

mod common;

use common::{Frame, Recorded, check, headless, render, snapshot_dir, start};
use slint::{ComponentHandle, Model};
use wisp_core::EngineState;
use wisp_gui::{
    services::{
        Update,
        compose::{ComposeCommand, ComposeOp, ComposeUpdate},
        docker::{DetailCommand, Request},
    },
    state::{
        logs::{LineSplitter, LogSource},
        resources::{Change, ComposeLabels, Container, ContainerState, FeedStatus, Snapshot},
        store,
    },
    ui::{self, ComposeState, Page, ProcessPhase, ResourceKind},
};

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 720;

fn member(
    i: usize,
    project: &str,
    service: &str,
    files: &str,
    dir: &str,
    running: bool,
) -> Container {
    Container {
        id: format!("{i:064x}"),
        name: format!("{project}-{service}-1"),
        image: "busybox:1.37".to_owned(),
        image_id: "sha256:1".to_owned(),
        state: if running {
            ContainerState::Running
        } else {
            ContainerState::Exited
        },
        oom_killed: false,
        status: "Up".to_owned(),
        created: 1_700_000_000,
        ports: Vec::new(),
        compose: Some(ComposeLabels {
            project: project.to_owned(),
            service: Some(service.to_owned()),
            config_files: Some(files.to_owned()),
            working_dir: Some(dir.to_owned()),
        }),
        volumes: Vec::new(),
        transition: None,
    }
}

fn assert_run_dialog(page: &Frame, dialog: &Frame) {
    // The global dialog dims the sidebar. Its 760px card covers the table center.
    let sidebar = |frame: &Frame| frame.mean_luminance(25, 150, 110, 440);
    let backdrop = sidebar(dialog);
    assert!(sidebar(page) > backdrop + 100, "the sidebar should dim");
    let card = dialog.mean_luminance(260, 300, 600, 200);
    assert!(card > backdrop + 100, "the run dialog should be visible");
}

fn lines(text: &str) -> Vec<wisp_gui::state::logs::LogEntry> {
    let mut out = Vec::new();
    let mut splitter = LineSplitter::default();
    splitter.push(LogSource::Stdout, text.as_bytes(), &mut out);
    out
}

#[test]
fn compose_projects_actions_and_detail() {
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

    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Mein Shop äöü");
    std::fs::create_dir(&folder).unwrap();
    let file = folder.join("compose.yaml");
    std::fs::write(&file, "services: {}\n").unwrap();
    let (files, workdir) = (file.display().to_string(), folder.display().to_string());

    start(&app, &context, EngineState::Running);
    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(Snapshot {
            containers: vec![
                member(0, "shop", "web", &files, &workdir, true),
                member(1, "shop", "db", &files, &workdir, false),
                member(
                    2,
                    "gone",
                    "app",
                    r"Z:\nowhere\compose.yaml",
                    r"Z:\nowhere",
                    true,
                ),
            ],
            ..Snapshot::default()
        }))]),
    );
    app.set_page(Page::Compose);
    let rows = app.get_compose_projects();
    assert_eq!(rows.row_count(), 2);
    let shop = rows.row_data(1).unwrap();
    assert_eq!(
        (
            shop.name.as_str(),
            shop.status.as_str(),
            shop.containers.as_str()
        ),
        ("shop", "Running (1/2)", "2 containers"),
    );
    assert_eq!(shop.working_dir, workdir.as_str());
    let state = app.global::<ComposeState>();
    let list = shot("compose");
    state.set_creating(true);
    shot("compose-new");
    store::apply(&app, &context, Update::Feed(FeedStatus::Loading));
    state.invoke_create(
        "new-stack".into(),
        workdir.as_str().into(),
        "services: {}".into(),
        "".into(),
    );
    assert!(state.get_create_error().contains("refresh"));
    assert!(recorded.take().is_empty());
    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    state.invoke_create(
        "shop".into(),
        workdir.as_str().into(),
        "services: {}".into(),
        "".into(),
    );
    assert!(state.get_create_error().contains("already exists"));
    assert!(recorded.take().is_empty());
    state.set_creating(false);

    app.invoke_resource_clicked(ResourceKind::Compose, 0, false, false);
    let gone = state.get_selection();
    assert!(
        !gone.can_up && !gone.can_pull,
        "the files of gone are missing",
    );
    assert!(gone.can_stop && gone.can_down && gone.can_restart);
    assert!(
        gone.note.contains(r"Z:\nowhere\compose.yaml"),
        "{}",
        gone.note,
    );
    shot("compose-missing-files");
    state.invoke_action(ui::ComposeOp::Stop, false);
    let sent = recorded.take();
    assert!(
        matches!(
            sent.as_slice(),
            [Request::Compose(ComposeCommand::Run { run: 1, project, op: ComposeOp::Stop })]
                if project.name == "gone",
        ),
        "{sent:?}",
    );
    let run = state.get_run();
    assert!(run.visible && run.phase == ProcessPhase::Running);
    assert_eq!(run.title, "Stop gone");
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::RunStarted {
            run: 1,
            command: "docker compose --project-name gone stop".to_owned(),
        }),
    );
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::RunOutput {
            run: 1,
            lines: lines(" Container gone-app-1  Stopping\n Container gone-app-1  Stopped\n"),
        }),
    );
    assert_eq!(state.get_run_lines().row_count(), 2);
    let dialog = shot("compose-run");
    assert_run_dialog(&list, &dialog);
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::RunEnded {
            run: 1,
            result: Ok(()),
        }),
    );
    assert_eq!(state.get_run().phase, ProcessPhase::Done);
    shot("compose-run-done");
    state.invoke_close_run();
    assert!(!state.get_run().visible);

    app.invoke_resource_clicked(ResourceKind::Compose, 1, false, false);
    let selection = state.get_selection();
    assert!(selection.can_up && selection.note.is_empty());
    state.invoke_open_project(ui::DetailTab::First);
    let detail = state.get_detail();
    assert!(detail.open);
    assert_eq!(detail.status, "Running (1/2)");
    let sent = recorded.take();
    let [Request::Compose(ComposeCommand::Logs { session, project })] = sent.as_slice() else {
        panic!("{sent:?}");
    };
    assert_eq!(project.files, std::slice::from_ref(&file));
    assert_eq!(project.working_dir.as_deref(), Some(folder.as_path()));
    let session = *session;
    let services = state.get_services();
    let names: Vec<String> = services.iter().map(|row| row.name.to_string()).collect();
    assert_eq!(names, ["shop-db-1", "shop-web-1"]);
    shot("compose-detail-services");

    state.set_detail_tab(1);
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::Logs {
            session,
            lines: lines(
                "\u{1b}[36mweb-1  | \u{1b}[0mlistening on :80\n\u{1b}[33mdb-1   | \u{1b}[0mready\n",
            ),
        }),
    );
    let logs = state.get_log_lines();
    assert_eq!(logs.row_count(), 2);
    assert_eq!(logs.row_data(0).unwrap().text, "web-1  | listening on :80");
    state.invoke_log_search_changed("ready".into());
    assert_eq!(state.get_log_search().count, 1);
    shot("compose-detail-logs");

    state.invoke_action(ui::ComposeOp::Down, true);
    assert!(matches!(
        recorded.take().as_slice(),
        [Request::Compose(ComposeCommand::Run {
            op: ComposeOp::Down { volumes: true },
            ..
        })],
    ));
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::LogsEnded {
            session,
            error: None,
        }),
    );
    assert!(!state.get_detail().log_note.is_empty());
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::ContainerRemoved(format!("{:064x}", 0))]),
    );
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::ContainerRemoved(format!("{:064x}", 1))]),
    );
    let detail = state.get_detail();
    assert_eq!(detail.status, "No containers");
    assert!(detail.actions.can_up && !detail.actions.can_stop);
    assert_eq!(state.get_services().row_count(), 0);
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::RunEnded {
            run: 2,
            result: Ok(()),
        }),
    );
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::Logs {
            session,
            lines: lines("web-1  | listening on :80\n"),
        }),
    );
    assert_eq!(
        state.get_log_lines().row_count(),
        1,
        "a log that starts again sends its tail again",
    );
    assert!(state.get_detail().log_note.is_empty());
    shot("compose-detail-empty");
    state.invoke_close_run();

    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Containers {
            scope: wisp_gui::state::resources::Scope::All,
            items: vec![member(3, "shop", "web", &files, &workdir, true)],
        }]),
    );
    state.set_detail_tab(0);
    state.invoke_open_service(0);
    assert_eq!(app.get_page(), Page::Containers);
    assert!(app.get_container_detail().open);
    let sent = recorded.take();
    assert!(
        matches!(sent[0], Request::Compose(ComposeCommand::CloseLogs)),
        "{sent:?}",
    );
    assert!(
        matches!(sent[1], Request::Detail(DetailCommand::Open { .. })),
        "{sent:?}",
    );
    assert!(!state.get_detail().open);
    app.invoke_close_container();
    recorded.take();
    assert!(app.get_containers().row_data(0).unwrap().group);
    app.invoke_resource_clicked(ResourceKind::Containers, 1, false, false);
    assert!(app.get_container_selection().can_stop);
    let containers = render(&window);
    state.invoke_project_action("shop".into(), ui::ComposeOp::Stop, false);
    let run = state.get_run();
    assert!(matches!(
        recorded.take().as_slice(),
        [Request::Compose(ComposeCommand::Run {
            op: ComposeOp::Stop,
            ..
        })],
    ));
    assert_eq!(app.get_page(), Page::Containers);
    assert_run_dialog(&containers, &render(&window));
    state.invoke_close_run();
    let blocked = app.get_container_selection();
    assert_eq!(blocked.count, 1);
    assert!(!blocked.can_stop && !blocked.can_remove && !blocked.can_restart);
    app.invoke_container_action(ui::ContainerOp::Stop);
    assert!(state.get_run().visible, "a stale click restores progress");
    assert!(recorded.take().is_empty());
    state.invoke_close_run();
    app.invoke_open_container_row(1, ui::DetailTab::First);
    assert!(app.get_container_detail().busy);
    recorded.take();
    app.invoke_remove_detail_container(false);
    assert!(recorded.take().is_empty());
    assert!(app.get_container_detail().open && state.get_run().visible);
    state.invoke_close_run();
    app.invoke_close_container();
    recorded.take();
    let other = member(4, "other", "app", &files, &workdir, true);
    let other_id = other.id.clone();
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Containers {
            scope: wisp_gui::state::resources::Scope::Ids(vec![other_id.clone()]),
            items: vec![other],
        }]),
    );
    app.invoke_resource_key(ResourceKind::Containers, ui::ListKey::SelectAll, false);
    assert_eq!(app.get_container_selection().count, 2);
    assert!(app.get_container_selection().can_stop);
    app.invoke_container_action(ui::ContainerOp::Stop);
    assert!(matches!(
        recorded.take().as_slice(),
        [Request::Containers { targets, .. }] if targets.len() == 1 && targets[0].id == other_id,
    ));
    assert!(!app.get_container_selection().can_stop);
    state.invoke_project_action("shop".into(), ui::ComposeOp::Stop, false);
    app.global::<ui::DashboardData>()
        .invoke_stop_project("shop".into());
    assert!(
        recorded.take().is_empty(),
        "a second click cannot replace the stop",
    );
    assert_eq!(state.get_run().id, run.id);
    state.invoke_show_run();
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::RunEnded {
            run: u64::try_from(run.id).unwrap(),
            result: Err("project stop failed".to_owned()),
        }),
    );
    assert_eq!(state.get_run().message, "project stop failed");
    assert!(
        app.get_container_selection().can_stop,
        "failed Stop releases the project",
    );
    assert_run_dialog(&containers, &render(&window));
    state.invoke_close_run();
    app.set_page(Page::Compose);
    recorded.take();
    state.set_creating(true);
    let dest = state.invoke_default_folder("new-stack".into());
    let yaml = "services:\n  web:\n    image: nginx\n";
    state.invoke_create("new-stack".into(), dest.clone(), yaml.into(), "".into());
    let run = u64::try_from(state.get_run().id).unwrap();
    assert!(state.get_checking() && !state.get_run().visible);
    let sent = recorded.take();
    assert!(
        matches!(sent.as_slice(), [Request::Compose(ComposeCommand::Create {draft, ..})]
        if draft.name == "new-stack" && draft.yaml == yaml && draft.directory == std::path::Path::new(dest.as_str())),
    );
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::RunEnded {
            run,
            result: Err("Invalid configuration".to_owned()),
        }),
    );
    assert!(state.get_creating() && !state.get_checking());
    assert_eq!(state.get_create_error(), "Invalid configuration");
    state.invoke_create("new-stack".into(), dest, yaml.into(), "".into());
    let run = u64::try_from(state.get_run().id).unwrap();
    store::apply(
        &app,
        &context,
        Update::Compose(ComposeUpdate::RunStarted {
            run,
            command: "docker compose up --detach".to_owned(),
        }),
    );
    assert!(!state.get_creating() && !state.get_checking());
    assert!(state.get_run().visible);
    render(&window);
    app.hide().unwrap();
}
