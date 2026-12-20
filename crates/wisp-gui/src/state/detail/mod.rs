pub mod env;
pub mod export;
pub mod json_tree;
mod models;
pub mod mounts;
pub mod usage;

use std::{path::PathBuf, rc::Rc, time::Duration};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tracing::warn;

pub use models::{JsonTreeModel, UsageModel};

use crate::{
    services::{
        clipboard,
        docker::{
            ContainerOp, DetailCommand, DetailUpdate, LogSince, Request, Target,
            detail::ContainerInspect,
        },
    },
    state::{
        actions::op_applies,
        bindings::{self, Requests, view},
        compose,
        logs::{CONTAINER_CAPACITY, LogModel},
        resources::{ComposeProject, Container, ResourceView, rows::state_badge},
    },
    ui::{
        self, AppWindow, ContainerDetail, DetailStatus, EnginePhase, Page, StatusTone, ToastAction,
        ToastData,
    },
};

/// The tabs of `ContainerDetailPage`, in order.
pub const LOGS_TAB: i32 = 0;
pub const INSPECT_TAB: i32 = 1;
pub const STATS_TAB: i32 = 4;

pub fn tab(tab: ui::DetailTab) -> i32 {
    match tab {
        ui::DetailTab::First | ui::DetailTab::Logs => LOGS_TAB,
        ui::DetailTab::Details => INSPECT_TAB,
    }
}

/// The "since" choices of the log toolbar, in the order `LogToolbar` lists them.
pub const SINCE: [LogSince; 5] = [
    LogSince::All,
    LogSince::Last(Duration::from_secs(24 * 3_600)),
    LogSince::Last(Duration::from_secs(3_600)),
    LogSince::Last(Duration::from_secs(15 * 60)),
    LogSince::Last(Duration::from_secs(5 * 60)),
];

const STOPPED_NOTE: &str = "The container is not running. New output shows up when it starts.";
const ENGINE_NOTE: &str = "The engine is not running. Start it to see this container again.";

pub fn since(index: i32) -> LogSince {
    usize::try_from(index)
        .ok()
        .and_then(|i| SINCE.get(i).copied())
        .unwrap_or_default()
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

fn with_logs<R>(app: &AppWindow, f: impl FnOnce(&LogModel) -> R) -> Option<R> {
    let logs = app.get_container_logs();
    logs.as_any().downcast_ref::<LogModel>().map(f)
}

fn with_inspect<R>(app: &AppWindow, f: impl FnOnce(&JsonTreeModel) -> R) -> Option<R> {
    let rows = app.get_container_inspect();
    rows.as_any().downcast_ref::<JsonTreeModel>().map(f)
}

fn with_usage<R>(app: &AppWindow, f: impl FnOnce(&UsageModel) -> R) -> Option<R> {
    let tiles = app.get_container_usage();
    tiles.as_any().downcast_ref::<UsageModel>().map(f)
}

fn toast(app: &AppWindow, tone: StatusTone, title: &str, message: &str) {
    app.invoke_show_toast(ToastData {
        tone,
        title: title.into(),
        message: message.into(),
        action: ToastAction::None,
    });
}

fn session(detail: &ContainerDetail) -> u64 {
    u64::try_from(detail.session).unwrap_or_default()
}

fn log_session(detail: &ContainerDetail) -> u64 {
    u64::try_from(detail.log_session).unwrap_or_default()
}

/// A number no earlier view or log query used, so their late updates are dropped.
fn next_number(detail: &ContainerDetail) -> i32 {
    detail.session.max(detail.log_session).saturating_add(1)
}

fn target(detail: &ContainerDetail) -> Target {
    Target {
        id: detail.id.to_string(),
        name: detail.name.to_string(),
    }
}

/// The header follows the containers list, which the events feed keeps current.
fn header(app: &AppWindow, detail: &mut ContainerDetail, container: Option<&Container>) {
    match container {
        Some(container) => {
            let (label, tone) = state_badge(container);
            detail.name = container.name.as_str().into();
            detail.image = container.image.as_str().into();
            detail.state = label.into();
            detail.tone = tone;
            detail.removed = false;
            detail.busy = container.transition.is_some()
                || compose::busy(&app.global::<ui::ComposeState>().get_run(), container);
            detail.can_start = op_applies(ContainerOp::Start, container);
            detail.can_stop = op_applies(ContainerOp::Stop, container);
            detail.can_restart = op_applies(ContainerOp::Restart, container);
            detail.can_exec = container.state.is_running();
        }
        None => {
            detail.state = "Removed".into();
            detail.tone = StatusTone::Neutral;
            detail.removed = true;
            detail.busy = false;
            detail.can_start = false;
            detail.can_stop = false;
            detail.can_restart = false;
            detail.can_exec = false;
        }
    }
}

/// Updates the header after the lists changed. The list is empty while the engine is stopped,
/// which does not mean the container is gone; `removed` holds the containers the engine
/// reported removed in this change.
pub fn sync(app: &AppWindow, view: &ResourceView<'_>, removed: &[String]) {
    let mut detail = app.get_container_detail();
    if !detail.open || detail.status == DetailStatus::EngineStopped {
        return;
    }
    let container = view.containers.get(&detail.id);
    if container.is_none()
        && view.containers.is_empty()
        && !removed.iter().any(|id| detail.id == *id)
    {
        return;
    }
    let before = detail.clone();
    header(app, &mut detail, container.as_ref());
    if detail != before {
        app.set_container_detail(detail);
    }
}

fn clear_models(app: &AppWindow) {
    app.global::<ui::TerminalState>().invoke_disconnect();
    crate::state::files::clear_view(app);
    let files = app.global::<ui::FileState>();
    files.set_busy(false);
    files.set_path("".into());
    files.set_rows(ModelRc::default());
    files.set_source("".into());
    files.set_note("".into());
    with_logs(app, LogModel::clear);
    with_inspect(app, JsonTreeModel::clear);
    with_usage(app, UsageModel::clear);
    app.set_container_log_search(ui::LogSearch::default());
}

pub fn open(app: &AppWindow, requests: &Requests, container: &Container, tab: i32) {
    let number = next_number(&app.get_container_detail());
    clear_models(app);
    let mut detail = ContainerDetail {
        open: true,
        session: number,
        log_session: number,
        id: container.id.as_str().into(),
        status: DetailStatus::Loading,
        ..ContainerDetail::default()
    };
    header(app, &mut detail, Some(container));
    app.set_container_detail(detail);
    app.set_container_tab(tab);
    let mut options = app.get_container_log_options();
    options.follow = true;
    app.set_container_log_options(options.clone());
    requests(Request::Detail(DetailCommand::Open {
        session: u64::try_from(number).unwrap_or_default(),
        id: container.id.clone(),
        since: since(options.since),
        stats: tab == STATS_TAB,
    }));
}

pub fn close(app: &AppWindow, requests: &Requests) {
    let mut detail = app.get_container_detail();
    if !detail.open {
        return;
    }
    detail.open = false;
    detail.env = ModelRc::default();
    detail.mounts = ModelRc::default();
    detail.ports = ModelRc::default();
    app.set_container_detail(detail);
    clear_models(app);
    requests(Request::Detail(DetailCommand::Close));
}

fn open_cursor(app: &AppWindow, requests: &Requests, tab: i32) {
    let container = view(app, |view| {
        view.containers
            .cursor_item()
            .or_else(|| view.containers.selected_items().into_iter().next())
    })
    .flatten();
    if let Some(container) = container {
        open(app, requests, &container, tab);
    }
}

enum Row {
    Container(Container),
    Project(ComposeProject),
}

/// Opens what a row of the containers list shows: a container's detail page, or the Compose
/// page of a project's group header.
pub fn open_row(app: &AppWindow, requests: &Requests, row: usize, kind: ui::DetailTab) {
    let target = view(app, |view| {
        if let Some(container) = view.containers.item_at(row) {
            view.containers.click(row, false, false);
            bindings::sync(app, &view);
            return Some(Row::Container(container));
        }
        let name = view.containers.group_at(row)?;
        view.projects.get(&name).map(Row::Project)
    })
    .flatten();
    match target {
        Some(Row::Container(container)) => open(app, requests, &container, tab(kind)),
        Some(Row::Project(project)) => {
            compose::open(app, requests, &project, compose::tab(kind));
            app.set_page(Page::Compose);
        }
        None => {}
    }
}

fn engine_running(app: &AppWindow) -> bool {
    app.get_engine().phase == EnginePhase::Running
}

/// Only the log is read again; the inspect result and the stats still belong to the view.
fn reload_logs(app: &AppWindow, requests: &Requests, since: LogSince) {
    let mut detail = app.get_container_detail();
    detail.log_session = next_number(&detail);
    detail.log_note = "".into();
    let number = log_session(&detail);
    app.set_container_detail(detail);
    with_logs(app, |logs| {
        logs.clear();
        app.set_container_log_search(logs.search());
    });
    requests(Request::Detail(DetailCommand::Logs {
        session: number,
        since,
    }));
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
    app.set_container_logs(LogModel::shared(CONTAINER_CAPACITY));
    app.set_container_inspect(ModelRc::from(Rc::new(JsonTreeModel::default())));
    app.set_container_usage(ModelRc::from(Rc::new(UsageModel::default())));

    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_open_container(move |kind| {
        if let Some(app) = weak.upgrade() {
            open_cursor(&app, &send, tab(kind));
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_open_container_row(move |row, kind| {
        if let (Some(app), Ok(row)) = (weak.upgrade(), usize::try_from(row)) {
            open_row(&app, &send, row, kind);
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_close_container(move || {
        if let Some(app) = weak.upgrade() {
            close(&app, &send);
        }
    });
    let send = requests.clone();
    app.on_container_tab_changed(move |tab| {
        send(Request::Detail(DetailCommand::Stats(tab == STATS_TAB)));
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_container_detail_action(move |op| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let detail = app.get_container_detail();
        let op = crate::state::bindings::container_op(op);
        crate::state::bindings::request_containers(&app, &send, op, vec![target(&detail)]);
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_remove_detail_container(move |volumes| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let detail = app.get_container_detail();
        if crate::state::bindings::request_containers(
            &app,
            &send,
            ContainerOp::Remove { volumes },
            vec![target(&detail)],
        ) {
            close(&app, &send);
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_open_terminal(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        if engine_running(&app) {
            send(Request::OpenTerminal(target(&app.get_container_detail())));
        } else {
            app.invoke_show_toast(ToastData {
                tone: StatusTone::Warning,
                title: "The engine is not running".into(),
                message: "Start the engine first, then try again.".into(),
                action: ToastAction::StartEngine,
            });
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    app.on_container_log_options_changed(move |options| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let before = app.get_container_log_options();
        app.set_container_log_options(options.clone());
        with_logs(&app, |logs| logs.set_timestamps(options.timestamps));
        if before.since != options.since {
            reload_logs(&app, &send, since(options.since));
        }
    });
    let weak = app.as_weak();
    app.on_container_log_search_changed(move |query| {
        if let Some(app) = weak.upgrade() {
            with_logs(&app, |logs| {
                logs.set_query(&query);
                app.set_container_log_search(logs.search());
            });
        }
    });
    let weak = app.as_weak();
    app.on_container_log_find(move |forward| {
        let Some(app) = weak.upgrade() else {
            return -1;
        };
        with_logs(&app, |logs| {
            let row = logs.find(forward);
            app.set_container_log_search(logs.search());
            row.and_then(|row| i32::try_from(row).ok()).unwrap_or(-1)
        })
        .unwrap_or(-1)
    });
    let weak = app.as_weak();
    app.on_copy_container_logs(move || {
        if let Some(app) = weak.upgrade()
            && let Some((text, lines)) = with_logs(&app, |logs| (logs.export(), logs.len()))
        {
            copy(&app, text, &format!("{lines} log lines"));
        }
    });
    let weak = app.as_weak();
    app.on_save_container_logs(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let Some(text) = with_logs(&app, LogModel::export) else {
            return;
        };
        let name = app.get_container_detail().name;
        match export::save(&downloads, &name, &text) {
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
    let weak = app.as_weak();
    app.on_copy_container_inspect(move || {
        if let Some(app) = weak.upgrade()
            && let Some(text) = with_inspect(&app, JsonTreeModel::pretty)
        {
            copy(&app, text, "the inspect JSON");
        }
    });
    let weak = app.as_weak();
    app.on_container_inspect_toggled(move |row| {
        if let (Some(app), Ok(row)) = (weak.upgrade(), usize::try_from(row)) {
            with_inspect(&app, |rows| rows.toggle(row));
        }
    });
    let weak = app.as_weak();
    app.on_theme_dark_changed(move |dark| {
        if let Some(app) = weak.upgrade() {
            with_logs(&app, |logs| logs.set_dark(dark));
            crate::state::compose::set_dark(&app, dark);
        }
    });
    with_logs(app, |logs| logs.set_dark(app.get_dark_theme()));
}

fn inspected(app: &AppWindow, detail: &mut ContainerDetail, inspect: &ContainerInspect) {
    detail.status = DetailStatus::Ready;
    detail.error = "".into();
    detail.env = model(
        env::parse(&inspect.env)
            .into_iter()
            .map(|var| ui::EnvRow {
                key: var.key.into(),
                value: var.value.into(),
                secret: var.secret,
            })
            .collect(),
    );
    detail.mounts = model(
        mounts::mounts(&inspect.mounts, &mounts::wsl_paths())
            .into_iter()
            .map(|mount| ui::MountRow {
                kind: mount.kind.into(),
                source: mount.source.into(),
                destination: mount.destination.into(),
                mode: mount.mode.into(),
            })
            .collect(),
    );
    detail.ports = model(
        mounts::ports(&inspect.ports)
            .into_iter()
            .map(|port| ui::PortLink {
                label: port.label.into(),
                url: port.url.unwrap_or_default().into(),
            })
            .collect(),
    );
    let mut json = inspect.json.clone();
    env::mask_inspect(&mut json);
    with_inspect(app, |rows| rows.set(json));
}

fn current(detail: &ContainerDetail, update: &DetailUpdate) -> bool {
    match update {
        DetailUpdate::Logs { session, .. } | DetailUpdate::LogsEnded { session, .. } => {
            *session == log_session(detail)
        }
        DetailUpdate::Inspected { session, .. }
        | DetailUpdate::Stats { session, .. }
        | DetailUpdate::EngineStopped { session } => *session == self::session(detail),
    }
}

/// Applies what the detail service reported, unless it belongs to a view or a log query
/// already left.
pub fn apply(app: &AppWindow, update: DetailUpdate) {
    let mut detail = app.get_container_detail();
    if !detail.open || !current(&detail, &update) {
        return;
    }
    match update {
        DetailUpdate::Inspected { result, .. } => {
            match result {
                Ok(inspect) => inspected(app, &mut detail, &inspect),
                Err(message) => {
                    detail.status = DetailStatus::Failed;
                    detail.error = message.into();
                }
            }
            app.set_container_detail(detail);
        }
        DetailUpdate::Logs { lines, .. } => {
            with_logs(app, |logs| {
                logs.push_entries(lines);
                if !logs.search().query.is_empty() {
                    app.set_container_log_search(logs.search());
                }
            });
            app.set_container_log_revision(app.get_container_log_revision().wrapping_add(1));
            if !detail.log_note.is_empty() || detail.status == DetailStatus::EngineStopped {
                detail.log_note = "".into();
                if detail.status == DetailStatus::EngineStopped {
                    detail.status = DetailStatus::Ready;
                }
                app.set_container_detail(detail);
            }
        }
        DetailUpdate::LogsEnded { error, .. } => {
            detail.log_note = error.as_deref().unwrap_or(STOPPED_NOTE).into();
            app.set_container_detail(detail);
        }
        DetailUpdate::Stats { sample, .. } => {
            with_usage(app, |usage| usage.push(sample));
        }
        DetailUpdate::EngineStopped { .. } => {
            detail.status = DetailStatus::EngineStopped;
            detail.log_note = ENGINE_NOTE.into();
            app.set_container_detail(detail);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_choices_map_to_windows() {
        assert_eq!(since(0), LogSince::All);
        assert_eq!(since(2), LogSince::Last(Duration::from_secs(3_600)));
        assert_eq!(since(-1), LogSince::All);
        assert_eq!(since(99), LogSince::All);
    }
}
