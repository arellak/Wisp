use std::{path::PathBuf, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tracing::warn;

use crate::{
    services::{
        clipboard,
        compose::{ComposeCommand, ComposeOp, ComposeUpdate, Draft, ProjectRef},
        docker::Request,
    },
    state::{
        bindings::{self, Requests, view},
        detail::{self, export},
        logs::{CONTAINER_CAPACITY, LogModel},
        resources::{ComposeProject, Container, Resource, ResourceList, ResourceView},
    },
    ui::{
        self, AppWindow, ComposeDetail, ComposeRun, ComposeState, Page, ProcessPhase, StatusTone,
        ToastAction, ToastData,
    },
};

/// The tabs of `ComposeDetailView`, in order.
pub const SERVICES_TAB: i32 = 0;
pub const LOGS_TAB: i32 = 1;

pub fn tab(tab: ui::DetailTab) -> i32 {
    match tab {
        ui::DetailTab::Logs => LOGS_TAB,
        ui::DetailTab::First | ui::DetailTab::Details => SERVICES_TAB,
    }
}

/// Lines of compose output kept for the run dialog.
pub const RUN_CAPACITY: usize = 5_000;
const LOG_STOPPED: &str =
    "The log stopped: no container of the project runs. It continues after Up or Restart.";

pub fn project_ref(name: &str, config_files: &str, working_dir: &str) -> ProjectRef {
    ProjectRef {
        name: name.to_owned(),
        files: config_files
            .split(',')
            .map(str::trim)
            .filter(|file| !file.is_empty())
            .map(PathBuf::from)
            .collect(),
        working_dir: (!working_dir.is_empty()).then(|| PathBuf::from(working_dir)),
    }
}

fn reference(project: &ComposeProject) -> ProjectRef {
    project_ref(&project.name, &project.config_files, &project.working_dir)
}

/// What can be done with one project, given whether its compose files still exist.
pub fn actions(project: &ProjectRef, running: usize, total: usize) -> ui::ComposeSelection {
    let files = project.files_exist();
    let note = if files {
        String::new()
    } else if project.files.is_empty() {
        "No compose files are on record for this project. Up and Pull need them; Stop, Restart \
         and Down still work."
            .to_owned()
    } else {
        format!(
            "{} is gone. Up and Pull need the compose files; Stop, Restart and Down still work.",
            project.files[0].display(),
        )
    };
    ui::ComposeSelection {
        count: 1,
        name: project.name.as_str().into(),
        can_up: files,
        can_pull: files,
        can_restart: total > 0,
        can_stop: running > 0,
        can_down: total > 0,
        note: note.into(),
    }
}

pub fn selection(selected: &[ComposeProject]) -> ui::ComposeSelection {
    match selected {
        [project] => actions(&reference(project), project.running, project.total),
        _ => ui::ComposeSelection {
            count: i32::try_from(selected.len()).unwrap_or(i32::MAX),
            ..ui::ComposeSelection::default()
        },
    }
}

/// The project's containers, by service and name.
pub fn services(containers: &ResourceList<Container>, project: &str) -> Vec<Container> {
    let mut members: Vec<Container> = containers
        .items()
        .into_iter()
        .filter(|c| {
            c.compose
                .as_ref()
                .is_some_and(|labels| labels.project == project)
        })
        .collect();
    members.sort_by(|a, b| a.name.cmp(&b.name));
    members
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

fn header(detail: &mut ComposeDetail, project: Option<&ComposeProject>) {
    let reference = project_ref(&detail.name, &detail.config_files, &detail.working_dir);
    match project {
        Some(project) => {
            let (status, tone) = project.status();
            detail.status = status.into();
            detail.tone = tone;
            detail.actions = actions(&reference, project.running, project.total);
        }
        None => {
            detail.status = "No containers".into();
            detail.tone = StatusTone::Neutral;
            detail.actions = actions(&reference, 0, 0);
        }
    }
}

pub fn sync(app: &AppWindow, view: &ResourceView<'_>) {
    let state = app.global::<ComposeState>();
    state.set_selection(selection(&view.projects.selected_items()));
    let mut detail = state.get_detail();
    if detail.open {
        let project = view.projects.get(&detail.name);
        header(&mut detail, project.as_ref());
        let rows: Vec<ui::ContainerRow> = services(view.containers, &detail.name)
            .iter()
            .map(|c| c.row(false))
            .collect();
        state.set_services(model(rows));
        state.set_detail(detail);
    }
}

fn with_model<R>(lines: &ModelRc<ui::LogLine>, f: impl FnOnce(&LogModel) -> R) -> Option<R> {
    lines.as_any().downcast_ref::<LogModel>().map(f)
}

fn toast(app: &AppWindow, tone: StatusTone, title: &str, message: &str) {
    app.invoke_show_toast(ToastData {
        tone,
        title: title.into(),
        message: message.into(),
        action: ToastAction::None,
    });
}

fn session(detail: &ComposeDetail) -> u64 {
    u64::try_from(detail.session).unwrap_or_default()
}

pub fn open(app: &AppWindow, requests: &Requests, project: &ComposeProject, tab: i32) {
    let state = app.global::<ComposeState>();
    let previous = state.get_detail();
    let mut detail = ComposeDetail {
        open: true,
        session: previous.session.saturating_add(1),
        name: project.name.as_str().into(),
        working_dir: project.working_dir.as_str().into(),
        config_files: project.config_files.as_str().into(),
        log_live: true,
        ..ComposeDetail::default()
    };
    header(&mut detail, Some(project));
    let number = session(&detail);
    state.set_detail(detail);
    state.set_detail_tab(tab);
    state.set_log_follow(true);
    with_model(&state.get_log_lines(), LogModel::clear);
    state.set_log_search(ui::LogSearch::default());
    view(app, |view| sync(app, &view));
    requests(Request::Compose(ComposeCommand::Logs {
        session: number,
        project: reference(project),
    }));
}

pub fn close(app: &AppWindow, requests: &Requests) {
    let state = app.global::<ComposeState>();
    let mut detail = state.get_detail();
    if !detail.open {
        return;
    }
    detail.open = false;
    state.set_detail(detail);
    if app.get_page() == Page::Compose {
        app.set_page(Page::Containers);
    }
    state.set_services(ModelRc::default());
    with_model(&state.get_log_lines(), LogModel::clear);
    requests(Request::Compose(ComposeCommand::CloseLogs));
}

fn op(op: ui::ComposeOp, volumes: bool) -> ComposeOp {
    match op {
        ui::ComposeOp::Up => ComposeOp::Up,
        ui::ComposeOp::Pull => ComposeOp::Pull,
        ui::ComposeOp::Restart => ComposeOp::Restart,
        ui::ComposeOp::Stop => ComposeOp::Stop,
        ui::ComposeOp::Down => ComposeOp::Down { volumes },
    }
}

/// The project an action applies to: the open one, else the one selected in the list.
fn target(app: &AppWindow) -> Option<ProjectRef> {
    let detail = app.global::<ComposeState>().get_detail();
    if detail.open {
        return Some(project_ref(
            &detail.name,
            &detail.config_files,
            &detail.working_dir,
        ));
    }
    view(app, |view| {
        match view.projects.selected_items().as_slice() {
            [project] => Some(reference(project)),
            _ => None,
        }
    })
    .flatten()
}

pub(super) fn busy(run: &ComposeRun, container: &Container) -> bool {
    run.phase == ProcessPhase::Running && container.project() == Some(run.project.as_str())
}

pub(super) fn report_busy(app: &AppWindow, run: &ComposeRun, all_skipped: bool) {
    let state = app.global::<ComposeState>();
    if all_skipped && !state.get_checking() {
        state.invoke_show_run();
    } else {
        toast(
            app,
            StatusTone::Warning,
            &format!("Skipped containers in {}", run.project),
            "A Compose command is still running for this project.",
        );
    }
}

// Project commands can start and end without a container event.
fn set_run_phase(app: &AppWindow, run: ComposeRun) {
    app.global::<ComposeState>().set_run(run);
    view(app, |view| {
        bindings::sync_container_selection(app, &view);
        detail::sync(app, &view, &[]);
    });
}

fn begin_run(app: &AppWindow, project: &str, title: String, visible: bool) -> u64 {
    let state = app.global::<ComposeState>();
    let previous = state.get_run();
    let id = previous.id.saturating_add(1);
    with_model(&state.get_run_lines(), LogModel::clear);
    set_run_phase(
        app,
        ComposeRun {
            visible,
            id,
            phase: ProcessPhase::Running,
            project: project.into(),
            title: title.into(),
            command: "".into(),
            message: "".into(),
            revision: 0,
        },
    );
    u64::try_from(id).unwrap_or_default()
}

pub fn start(app: &AppWindow, requests: &Requests, project: ProjectRef, op: ComposeOp) {
    let state = app.global::<ComposeState>();
    if state.get_run().phase == ProcessPhase::Running {
        if !state.get_checking() {
            state.invoke_show_run();
        }
        return;
    }
    let busy = view(app, |view| {
        view.containers
            .count_where(|c| c.project() == Some(project.name.as_str()) && c.transition.is_some())
    });
    if busy.is_some_and(|count| count > 0) {
        toast(
            app,
            StatusTone::Warning,
            "Container action in progress",
            "Wait for the project's container actions to finish, then try again.",
        );
        return;
    }
    let title = format!("{} {}", op.title(), project.name);
    let run = begin_run(app, &project.name, title, true);
    requests(Request::Compose(ComposeCommand::Run { run, project, op }));
}

fn current_run(app: &AppWindow, run: u64) -> Option<ComposeRun> {
    let current = app.global::<ComposeState>().get_run();
    (u64::try_from(current.id).ok() == Some(run)).then_some(current)
}

pub fn apply(app: &AppWindow, update: ComposeUpdate) {
    let state = app.global::<ComposeState>();
    match update {
        ComposeUpdate::RunStarted { run, command } => {
            if let Some(mut current) = current_run(app, run) {
                if state.get_checking() {
                    state.set_checking(false);
                    state.set_creating(false);
                    current.visible = true;
                }
                current.command = command.into();
                state.set_run(current);
            }
        }
        ComposeUpdate::RunOutput { run, lines } => {
            if let Some(mut current) = current_run(app, run) {
                with_model(&state.get_run_lines(), |model| {
                    model.push_entries(lines);
                });
                current.revision = current.revision.wrapping_add(1);
                state.set_run(current);
            }
        }
        ComposeUpdate::RunEnded { run, result } => {
            let Some(mut current) = current_run(app, run) else {
                return;
            };
            let (phase, message) = match &result {
                Ok(()) => (ProcessPhase::Done, String::new()),
                Err(message) if message == "Cancelled." => {
                    (ProcessPhase::Cancelled, message.clone())
                }
                Err(message) => (ProcessPhase::Failed, message.clone()),
            };
            current.phase = phase;
            if state.get_checking() {
                state.set_checking(false);
                if phase != ProcessPhase::Cancelled {
                    state.set_create_error(message.into());
                }
                set_run_phase(app, current);
                return;
            }
            current.message = message.as_str().into();
            if !current.visible {
                match &result {
                    Ok(()) => toast(
                        app,
                        StatusTone::Success,
                        &format!("{} finished", current.title),
                        "",
                    ),
                    Err(error) => toast(
                        app,
                        StatusTone::Danger,
                        &format!("{} failed", current.title),
                        error,
                    ),
                }
            }
            set_run_phase(app, current);
        }
        ComposeUpdate::Logs {
            session: number,
            lines,
        } => {
            let mut detail = state.get_detail();
            if !detail.open || session(&detail) != number {
                return;
            }
            with_model(&state.get_log_lines(), |model| {
                if !detail.log_live {
                    model.clear();
                }
                model.push_entries(lines);
                state.set_log_search(model.search());
            });
            detail.log_live = true;
            detail.log_note = "".into();
            detail.log_revision = detail.log_revision.wrapping_add(1);
            state.set_detail(detail);
        }
        ComposeUpdate::LogsEnded {
            session: number,
            error,
        } => {
            let mut detail = state.get_detail();
            if !detail.open || session(&detail) != number {
                return;
            }
            detail.log_live = false;
            detail.log_note = error.as_deref().unwrap_or(LOG_STOPPED).into();
            state.set_detail(detail);
        }
    }
}

fn copy(app: &AppWindow, text: String, what: &str) {
    match clipboard::copy(text) {
        Ok(()) => toast(app, StatusTone::Success, &format!("Copied {what}"), ""),
        Err(error) => toast(
            app,
            StatusTone::Danger,
            "Could not copy",
            &error.to_string(),
        ),
    }
}

pub fn bind(app: &AppWindow, requests: &Requests, downloads: PathBuf) {
    let state = app.global::<ComposeState>();
    state.set_run_lines(LogModel::shared(RUN_CAPACITY));
    state.set_log_lines(LogModel::shared(CONTAINER_CAPACITY));

    let base = downloads.join("Wisp projects");
    state.on_default_folder(move |name| base.join(name.trim()).to_string_lossy().as_ref().into());
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_create(move |name, folder, yaml, env| {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<ComposeState>();
        if !state.get_creating() || state.get_run().phase == ProcessPhase::Running {
            return;
        }
        let name = name.trim();
        match view(&app, |v| v.projects.get(name).is_some()) {
            Some(false) if app.get_resource_feed().phase == ui::FeedPhase::Live => {}
            Some(true) => {
                state.set_create_error(
                    "This project already exists. Choose a different name.".into(),
                );
                return;
            }
            _ => {
                state.set_create_error("Wait for the project list to refresh.".into());
                return;
            }
        }
        state.set_create_error("".into());
        state.set_checking(true);
        let run = begin_run(&app, name, format!("Up {name}"), false);
        send(Request::Compose(ComposeCommand::Create {
            run,
            draft: Draft {
                name: name.to_owned(),
                directory: PathBuf::from(folder.trim()),
                yaml: yaml.to_string(),
                env: env.to_string(),
            },
        }));
    });

    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_open_project(move |kind| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let project = view(&app, |view| {
            view.projects
                .cursor_item()
                .or_else(|| view.projects.selected_items().into_iter().next())
        })
        .flatten();
        if let Some(project) = project {
            open(&app, &send, &project, tab(kind));
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_close_project(move || {
        if let Some(app) = weak.upgrade() {
            close(&app, &send);
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_action(move |kind, volumes| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        if let Some(project) = target(&app) {
            start(&app, &send, project, op(kind, volumes));
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_project_action(move |name, kind, volumes| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let project = view(&app, |view| view.projects.get(name.as_str()))
            .flatten()
            .map(|project| reference(&project));
        if let Some(project) = project {
            start(&app, &send, project, op(kind, volumes));
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_cancel_run(move || {
        if let Some(app) = weak.upgrade() {
            let run = app.global::<ComposeState>().get_run();
            send(Request::Compose(ComposeCommand::Cancel(
                u64::try_from(run.id).unwrap_or_default(),
            )));
        }
    });
    let weak = app.as_weak();
    state.on_close_run(move || {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<ComposeState>();
            let mut run = state.get_run();
            run.visible = false;
            state.set_run(run);
        }
    });
    let weak = app.as_weak();
    state.on_show_run(move || {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<ComposeState>();
            let mut run = state.get_run();
            run.visible = true;
            state.set_run(run);
        }
    });
    let weak = app.as_weak();
    state.on_copy_output(move || {
        if let Some(app) = weak.upgrade()
            && let Some(text) = with_model(
                &app.global::<ComposeState>().get_run_lines(),
                LogModel::export,
            )
        {
            copy(&app, text, "the output");
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_open_service(move |index| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<ComposeState>();
        let Some(id) = usize::try_from(index)
            .ok()
            .and_then(|i| state.get_services().row_data(i))
            .map(|row| row.id.to_string())
        else {
            return;
        };
        let Some(container) = view(&app, |view| view.containers.get(&id)).flatten() else {
            return;
        };
        close(&app, &send);
        app.set_page(Page::Containers);
        detail::open(&app, &send, &container, detail::LOGS_TAB);
    });
    let weak = app.as_weak();
    state.on_open_link(move |url| {
        if let Some(app) = weak.upgrade() {
            app.invoke_open_link(url);
        }
    });
    let weak = app.as_weak();
    state.on_log_search_changed(move |query| {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<ComposeState>();
            with_model(&state.get_log_lines(), |logs| {
                logs.set_query(&query);
                state.set_log_search(logs.search());
            });
        }
    });
    let weak = app.as_weak();
    state.on_log_find(move |forward| {
        let Some(app) = weak.upgrade() else {
            return -1;
        };
        let state = app.global::<ComposeState>();
        with_model(&state.get_log_lines(), |logs| {
            let row = logs.find(forward);
            state.set_log_search(logs.search());
            row.and_then(|row| i32::try_from(row).ok()).unwrap_or(-1)
        })
        .unwrap_or(-1)
    });
    let weak = app.as_weak();
    state.on_copy_logs(move || {
        if let Some(app) = weak.upgrade()
            && let Some((text, lines)) =
                with_model(&app.global::<ComposeState>().get_log_lines(), |logs| {
                    (logs.export(), logs.len())
                })
        {
            copy(&app, text, &format!("{lines} log lines"));
        }
    });
    set_dark(app, app.get_dark_theme());
    let weak = app.as_weak();
    state.on_save_logs(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let state = app.global::<ComposeState>();
        let Some(text) = with_model(&state.get_log_lines(), LogModel::export) else {
            return;
        };
        match export::save(&downloads, &state.get_detail().name, &text) {
            Ok(path) => toast(
                &app,
                StatusTone::Success,
                "Saved the log",
                &path.display().to_string(),
            ),
            Err(error) => {
                warn!(%error, "cannot save the log");
                toast(
                    &app,
                    StatusTone::Danger,
                    "Could not save the log",
                    &error.to_string(),
                );
            }
        }
    });
}

/// Logs and output follow the theme, like the container log.
pub fn set_dark(app: &AppWindow, dark: bool) {
    let state = app.global::<ComposeState>();
    with_model(&state.get_log_lines(), |logs| logs.set_dark(dark));
    with_model(&state.get_run_lines(), |logs| logs.set_dark(dark));
}
