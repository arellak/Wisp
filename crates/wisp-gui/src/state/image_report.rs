mod report;

use crate::ui::{AppWindow, ImageReportState, Page};
use slint::ComponentHandle;

pub(super) fn bind(app: &AppWindow) {
    let state = app.global::<ImageReportState>();
    let weak = app.as_weak();
    state.on_close(move || {
        if let Some(app) = weak.upgrade() {
            let state = app.global::<ImageReportState>();
            state.set_session(state.get_session().wrapping_add(1));
            state.set_opened(false);
            state.set_summary("".into());
        }
    });
    let weak = app.as_weak();
    state.on_read_report(move |path| {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<ImageReportState>();
        if state.get_busy() || !state.get_opened() || app.get_page() != Page::Images {
            return;
        }
        let id = app.get_image_detail().id.to_string();
        let session = state.get_session();
        state.set_busy(true);
        state.set_summary("".into());
        let path = std::path::PathBuf::from(path.trim());
        let weak = app.as_weak();
        // Keep one bounded file read off the UI thread, even across a close and reopen.
        let worker = std::thread::Builder::new()
            .name("image-report".into())
            .spawn(move || {
                let message = report::read(&path, &id).unwrap_or_else(String::from);
                let _ = weak.upgrade_in_event_loop(move |app| {
                    let state = app.global::<ImageReportState>();
                    state.set_busy(false);
                    if state.get_session() == session
                        && state.get_opened()
                        && app.get_page() == Page::Images
                        && app.get_image_detail().id.as_str() == id
                    {
                        state.set_summary(message.into());
                    }
                });
            });
        if worker.is_err() {
            state.set_busy(false);
            state.set_summary("Could not start the report reader.".into());
        }
    });
}
