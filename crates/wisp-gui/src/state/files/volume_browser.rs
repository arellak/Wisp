use std::{cell::Cell, io, rc::Rc, sync::Arc, time::Duration};

use slint::{ComponentHandle, ModelRc, Weak};
use tokio::sync::mpsc::UnboundedSender;

use super::{AppWindow, BollardApi, Job, Page, VolumeArchive, VolumeState};
use crate::{
    services::docker::archive::contents::{Contents, Kind},
    state::resources::format,
    ui::{VolumeBrowserState, VolumeEntry, VolumeListing},
};

#[derive(Default)]
struct Pending(Cell<Option<Arc<()>>>);

impl Pending {
    fn issue(&self) -> std::sync::Weak<()> {
        let current = Arc::new(());
        let ticket = Arc::downgrade(&current);
        self.0.set(Some(current));
        ticket
    }

    fn cancel(&self) {
        self.0.set(None);
    }
}

async fn scan_if_current<T>(
    ticket: std::sync::Weak<()>,
    scan: impl Future<Output = T>,
) -> Option<T> {
    // Cancel only queued reads. Once started, finish releasing the helper even on dismissal.
    let _active = ticket.upgrade()?;
    Some(scan.await)
}

fn reset(app: &AppWindow) {
    let state = app.global::<VolumeBrowserState>();
    state.set_session(state.get_session().wrapping_add(1));
    state.set_volume("".into());
    state.set_listing(VolumeListing::default());
    state.set_error("".into());
    state.set_busy(false);
    // Replacing the callback releases the tree and its text previews.
    state.on_visit(|_| {});
}

pub(super) fn bind(app: &AppWindow, sender: UnboundedSender<Job>) {
    let pending = Rc::new(Pending::default());
    let cancel = pending.clone();
    let state = app.global::<VolumeBrowserState>();
    let weak = app.as_weak();
    state.on_reset(move || {
        cancel.cancel();
        if let Some(app) = weak.upgrade() {
            reset(&app);
        }
    });
    let weak = app.as_weak();
    state.on_browse(move |refresh| {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<VolumeBrowserState>();
        let detail = app.global::<VolumeState>().get_detail();
        if app.get_page() != Page::Volumes
            || detail.loading
            || !detail.error.is_empty()
            || detail.key.is_empty()
            || (detail.key == state.get_volume() && (!refresh || state.get_busy()))
        {
            return;
        }
        reset(&app);
        state.set_volume(detail.key.clone());
        let job = Job::BrowseVolume {
            app: app.as_weak(),
            name: detail.key.to_string(),
            session: state.get_session(),
            ticket: pending.issue(),
        };
        if sender.send(job).is_ok() {
            state.set_busy(true);
        } else {
            state.set_error("The Docker service is unavailable.".into());
        }
    });
}

pub(super) async fn run(
    api: &BollardApi,
    app: Weak<AppWindow>,
    name: String,
    session: i32,
    ticket: std::sync::Weak<()>,
) {
    let docker = api.long_requests().with_timeout(Duration::from_secs(30));
    let archive = VolumeArchive::new(docker);
    let Some(result) = scan_if_current(ticket, archive.contents(&name)).await else {
        return;
    };
    let _ = app.upgrade_in_event_loop(move |app| {
        let state = app.global::<VolumeBrowserState>();
        if state.get_session() != session {
            return;
        }
        if app.get_page() != Page::Volumes
            || app.global::<VolumeState>().get_detail().key.as_str() != name
        {
            reset(&app);
            return;
        }
        state.set_busy(false);
        match result {
            Ok(view) => {
                let weak = app.as_weak();
                show(&app, &view, 0);
                state.on_visit(move |index| {
                    if let Some(app) = weak.upgrade()
                        && let Ok(index) = usize::try_from(index)
                    {
                        show(&app, &view, index);
                    }
                });
            }
            Err(error) => {
                let message = if error.kind() == io::ErrorKind::TimedOut {
                    "The volume scan timed out. Use Refresh to try again."
                } else {
                    "Could not read the volume. Check the engine and volume, then refresh."
                };
                state.set_error(message.into());
            }
        }
    });
}

fn show(app: &AppWindow, view: &Contents, index: usize) {
    let Some(node) = view.entries.get(index) else {
        return;
    };
    if node.kind != Kind::Folder && node.preview.is_none() {
        return;
    }
    let rows = node
        .children
        .values()
        .map(|&id| {
            let item = &view.entries[id];
            let (info, action) = match item.kind {
                Kind::Folder => ("Folder".to_owned(), "Open"),
                Kind::File(size) => (
                    format::size(i64::try_from(size).unwrap_or(i64::MAX)),
                    if item.preview.is_some() {
                        "Preview"
                    } else {
                        ""
                    },
                ),
                Kind::Link => ("Link".to_owned(), ""),
                Kind::Other => ("Special".to_owned(), ""),
            };
            VolumeEntry {
                id: id as i32,
                name: item.name.as_str().into(),
                mode: item
                    .mode
                    .map(|mode| format!("{mode:04o}"))
                    .unwrap_or_default()
                    .into(),
                action: action.into(),
                info: info.into(),
            }
        })
        .collect::<Vec<_>>();
    let mut note = if view.partial {
        "Partial read-only snapshot. Scan limit reached.".to_owned()
    } else {
        "Read-only snapshot. Refresh to see changes.".to_owned()
    };
    if view.skipped > 0 {
        note.push_str(&format!(" Skipped {} unsupported entries.", view.skipped));
    }
    if node.preview.is_none() {
        note.push_str(" Previews cover small text files only.");
    } else if node.preview.as_deref() == Some("") {
        note.push_str(" This file is empty.");
    }
    app.global::<VolumeBrowserState>()
        .set_listing(VolumeListing {
            path: view.path(index).into(),
            parent: node.parent as i32,
            rows: ModelRc::from(rows.as_slice()),
            text_file: node.preview.is_some(),
            preview: node.preview.as_deref().unwrap_or_default().into(),
            partial: view.partial || view.skipped > 0,
            note: note.into(),
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dismissed_or_replaced_volume_jobs_never_start_a_scan() {
        let pending = Pending::default();
        let dismissed = pending.issue();
        pending.cancel();
        let replaced = pending.issue();
        let active = pending.issue();
        let starts = Cell::new(0);
        let scan = || async { starts.set(starts.get() + 1) };
        assert!(scan_if_current(dismissed, scan()).await.is_none());
        assert!(scan_if_current(replaced, scan()).await.is_none());
        assert_eq!(starts.get(), 0);
        let result = scan_if_current(active, async {
            starts.set(starts.get() + 1);
            pending.cancel();
            tokio::task::yield_now().await;
            "released"
        })
        .await;
        assert_eq!(result, Some("released"));
        assert_eq!(starts.get(), 1);
    }
}
