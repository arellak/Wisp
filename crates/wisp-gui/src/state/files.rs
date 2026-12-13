mod volume_browser;

use std::{path::PathBuf, sync::Arc};

use slint::{
    ComponentHandle, ModelRc,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::services::terminal::TerminalLauncher;
use crate::{
    services::docker::{
        BollardApi,
        archive::VolumeArchive,
        files::{
            Action, Files, Response,
            explorer::{Shown, Snapshot},
            inspect::{Task, View},
        },
    },
    ui::{
        AppWindow, DetailStatus, FileRow, FileState, Page, StatusTone, ToastAction, ToastData,
        VolumeState,
    },
};

const FILES_TAB: i32 = 5;

pub(crate) enum Job {
    Volume {
        app: slint::Weak<AppWindow>,
        name: String,
    },
    BrowseVolume {
        app: slint::Weak<AppWindow>,
        name: String,
        session: i32,
        ticket: std::sync::Weak<()>,
    },
    Container {
        app: slint::Weak<AppWindow>,
        session: i32,
        id: String,
        path: String,
        action: Action,
    },
}

fn active(app: &AppWindow) -> bool {
    let detail = app.get_container_detail();
    app.get_page() == Page::Containers
        && detail.open
        && !detail.removed
        && detail.status == DetailStatus::Ready
        && app.get_container_tab() == FILES_TAB
}

fn start(app: &AppWindow, sender: &UnboundedSender<Job>, path: &str, action: Action) {
    let state = app.global::<FileState>();
    if !active(app) || state.get_busy() {
        return;
    }
    if !path.starts_with('/')
        || path.split('/').any(|p| p == ".." || p == ".")
        || path.contains('\0')
    {
        state.set_note("Enter an absolute Linux path without . or .. segments.".into());
        return;
    }
    let detail = app.get_container_detail();
    let job = Job::Container {
        app: app.as_weak(),
        session: detail.session,
        id: detail.id.to_string(),
        path: path.into(),
        action,
    };
    if sender.send(job).is_ok() {
        state.set_busy(true);
        state.set_note("Working…".into());
    } else {
        state.set_note("The Docker service is unavailable.".into());
    }
}

pub(super) fn clear_view(app: &AppWindow) {
    let state = app.global::<FileState>();
    state.set_editor_path("".into());
    state.set_revision("".into());
    state.set_draft("".into());
    state.set_original("".into());
    state.set_showing_changes(false);
    state.set_changes(ModelRc::default());
}

fn bind_inspection(app: &AppWindow, sender: &UnboundedSender<Job>, terminal: TerminalLauncher) {
    let state = app.global::<FileState>();
    let (weak, send) = (app.as_weak(), sender.clone());
    state.on_open_text(move |path| {
        if let Some(app) = weak.upgrade() {
            start(&app, &send, &path, Action::Inspect(Task::Read));
        }
    });
    let (weak, send) = (app.as_weak(), sender.clone());
    state.on_apply_text(move |delete| {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<FileState>();
            if !app.get_container_detail().can_exec || state.get_revision().is_empty() {
                return;
            }
            let task = Task::Apply {
                revision: state.get_revision().to_string(),
                replacement: (!delete).then(|| state.get_draft().to_string()),
            };
            start(&app, &send, &state.get_editor_path(), Action::Inspect(task));
        }
    });
    let (weak, send) = (app.as_weak(), sender.clone());
    state.on_show_changes(move || {
        if let Some(app) = weak.upgrade() {
            start(&app, &send, "/", Action::Inspect(Task::Changes));
        }
    });
    let (weak, send) = (app.as_weak(), sender.clone());
    state.on_toolbox(move |processes| {
        if let Some(app) = weak.upgrade()
            && app.get_container_detail().can_exec
        {
            start(
                &app,
                &send,
                "/",
                Action::Inspect(Task::Toolbox(terminal.clone(), processes)),
            );
        }
    });
    let weak = app.as_weak();
    state.on_close_view(move || {
        if let Some(app) = weak.upgrade()
            && !app.global::<FileState>().get_busy()
        {
            clear_view(&app);
            app.global::<FileState>().set_note("".into());
        }
    });
}

pub(crate) fn bind(
    app: &AppWindow,
    directory: PathBuf,
    terminal: TerminalLauncher,
) -> UnboundedReceiver<Job> {
    let (sender, receiver) = unbounded_channel();
    bind_inspection(app, &sender, terminal);
    let (weak, send) = (app.as_weak(), sender.clone());
    app.global::<VolumeState>().on_explore(move || {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<VolumeState>();
        let detail = state.get_detail();
        if state.get_exploring()
            || detail.loading
            || !detail.error.is_empty()
            || detail.key.is_empty()
        {
            return;
        }
        let job = Job::Volume {
            app: app.as_weak(),
            name: detail.key.to_string(),
        };
        if send.send(job).is_ok() {
            state.set_exploring(true);
        } else {
            show_volume_result(
                &app,
                Err(std::io::Error::other("The Docker service is unavailable.")),
            );
        }
    });
    volume_browser::bind(app, sender.clone());
    let state = app.global::<FileState>();
    let (weak, send) = (app.as_weak(), sender.clone());
    state.on_explore(move || {
        if let Some(app) = weak.upgrade() {
            let path = app.global::<FileState>().get_path();
            start(&app, &send, &path, Action::Explore);
        }
    });
    let (weak, send) = (app.as_weak(), sender.clone());
    state.on_browse(move |path| {
        if let Some(app) = weak.upgrade() {
            let path = path.trim_end_matches('/');
            start(
                &app,
                &send,
                if path.is_empty() { "/" } else { path },
                Action::Browse,
            );
        }
    });
    let (weak, send) = (app.as_weak(), sender.clone());
    state.on_download(move |path| {
        if let Some(app) = weak.upgrade() {
            start(
                &app,
                &send,
                &path,
                Action::Download {
                    directory: directory.clone(),
                },
            );
        }
    });
    let weak = app.as_weak();
    state.on_upload(move || {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<FileState>();
            let source = state.get_source();
            state.set_source("".into());
            if !source.is_empty() {
                start(
                    &app,
                    &sender,
                    &state.get_path(),
                    Action::Upload(PathBuf::from(source.as_str())),
                );
            }
        }
    });
    let weak = app.as_weak();
    app.window().on_winit_window_event(move |_, event| {
        if let WindowEvent::DroppedFile(source) = event
            && let Some(app) = weak.upgrade()
            && active(&app)
        {
            let state = app.global::<FileState>();
            if !state.get_busy()
                && !state.get_path().is_empty()
                && state.get_source().is_empty()
                && state.get_editor_path().is_empty()
                && !state.get_showing_changes()
            {
                if let Some(path) = source.to_str() {
                    state.set_source(path.into());
                } else {
                    state.set_note("Cannot upload a non-Unicode path.".into());
                }
            }
        }
        EventResult::Propagate
    });
    receiver
}

fn open_snapshot(snapshot: Snapshot, shown: &Shown) -> std::io::Result<String> {
    crate::services::folder::open_file(&snapshot.path())?;
    let mut message =
        "Read-only snapshot. Reopen to refresh. The next snapshot replaces this one.".to_owned();
    if snapshot.skipped > 0 {
        message.push_str(&format!(
            " Skipped {} links, special files or unsupported names.",
            snapshot.skipped,
        ));
    }
    shown.replace(snapshot);
    Ok(message)
}

fn show_volume_result(app: &AppWindow, result: std::io::Result<String>) {
    let (tone, title, message) = match result {
        Ok(note) => (StatusTone::Info, "Opened in Explorer", note),
        Err(error) => (
            StatusTone::Danger,
            "Could not open volume",
            error.to_string(),
        ),
    };
    app.global::<VolumeState>().set_exploring(false);
    app.invoke_show_toast(ToastData {
        tone,
        title: title.into(),
        message: message.into(),
        action: ToastAction::None,
    });
}

pub(crate) async fn run(
    api: Option<BollardApi>,
    mut jobs: UnboundedReceiver<Job>,
    shown: Arc<Shown>,
) {
    let Some(api) = api else { return };
    let mut files = Files::default();
    while let Some(job) = jobs.recv().await {
        let snapshot = shown.clone();
        let (app, session, id, path, action) = match job {
            Job::Volume { app, name } => {
                let result = VolumeArchive::new(api.long_requests())
                    .snapshot(&name)
                    .await
                    .and_then(|view| open_snapshot(view, &snapshot));
                let _ = app.upgrade_in_event_loop(move |app| show_volume_result(&app, result));
                continue;
            }
            Job::BrowseVolume {
                app,
                name,
                session,
                ticket,
            } => {
                volume_browser::run(&api, app, name, session, ticket).await;
                continue;
            }
            Job::Container {
                app,
                session,
                id,
                path,
                action,
            } => (app, session, id, path, action),
        };
        let response = files
            .run(api.long_requests(), id, path.clone(), action)
            .await;
        let _ = app.upgrade_in_event_loop(move |app| {
            let detail = app.get_container_detail();
            if !detail.open || detail.session != session {
                return;
            }
            let state = app.global::<FileState>();
            state.set_busy(false);
            let note = match response {
                Err(error) => error.to_string(),
                Ok(Response::Snapshot(view)) => {
                    open_snapshot(view, &snapshot).unwrap_or_else(|e| e.to_string())
                }
                Ok(Response::Saved(folder)) => format!("Saved in {}", folder.display()),
                Ok(Response::Uploaded) => "Uploaded. Refresh to see the changes.".into(),
                Ok(Response::Inspected(View::Editor { revision, content })) => {
                    state.set_revision(revision.into());
                    state.set_original(content.as_str().into());
                    state.set_draft(content.into());
                    state.set_editor_path(path.into());
                    "UTF-8 text up to 64 KiB. Saving replaces the file in the writable layer.".into()
                }
                Ok(Response::Inspected(View::Applied { deleted })) => {
                    clear_view(&app);
                    if deleted { "Deleted. Refresh to update this directory.".into() }
                    else { "Saved.".into() }
                }
                Ok(Response::Inspected(View::Changes { rows, total })) => {
                    let rows = rows.into_iter().map(slint::SharedString::from).collect::<Vec<_>>();
                    state.set_changes(ModelRc::from(rows.as_slice()));
                    state.set_showing_changes(true);
                    format!("Showing {} of {total} changes in the writable layer. Mount contents are excluded.", rows.len())
                }
                Ok(Response::Inspected(View::Toolbox)) => {
                    "Opening the toolbox in a terminal. Exit the shell to remove the toolbox.".into()
                }
                Ok(Response::List(items)) => {
                    let prefix = path.trim_end_matches('/');
                    let up = prefix.rsplit_once('/').map_or("", |(parent, _)| parent);
                    state.set_parent_path(if up.is_empty() { "/" } else { up }.into());
                    state.set_path(path.as_str().into());
                    let rows = items
                        .into_iter()
                        .map(|item| FileRow {
                            path: format!("{prefix}/{}", item.name).into(),
                            name: item.name.into(),
                            directory: item.directory,
                            downloadable: item.directory || item.regular,
                            mode: format!("{:03o}", item.mode).into(),
                        })
                        .collect::<Vec<_>>();
                    let count = rows.len();
                    state.set_rows(ModelRc::from(rows.as_slice()));
                    format!("{count} entries. Drop a file or folder to upload here.")
                }
            };
            state.set_note(note.into());
        });
    }
}
