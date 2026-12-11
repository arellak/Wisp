use std::path::PathBuf;

use slint::{
    ComponentHandle, ModelRc,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{
    services::docker::{
        BollardApi,
        files::{Action, Files, Response},
    },
    ui::{AppWindow, DetailStatus, FileRow, FileState, Page},
};

const FILES_TAB: i32 = 5;

pub(crate) struct Job {
    app: slint::Weak<AppWindow>,
    session: i32,
    id: String,
    path: String,
    action: Action,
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
    let job = Job {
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

pub(crate) fn bind(app: &AppWindow, directory: PathBuf) -> UnboundedReceiver<Job> {
    let (sender, receiver) = unbounded_channel();
    let state = app.global::<FileState>();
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
            if !state.get_busy() && !state.get_path().is_empty() && state.get_source().is_empty() {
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

pub(crate) async fn run(api: Option<BollardApi>, mut jobs: UnboundedReceiver<Job>) {
    let Some(api) = api else { return };
    let mut files = Files::default();
    while let Some(Job {
        app,
        session,
        id,
        path,
        action,
    }) = jobs.recv().await
    {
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
                Ok(Response::Saved(folder)) => format!("Saved in {}", folder.display()),
                Ok(Response::Uploaded) => "Uploaded. Refresh to see the changes.".into(),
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
