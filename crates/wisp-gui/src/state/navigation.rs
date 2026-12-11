use std::time::Duration;

use slint::{ComponentHandle, Timer, winit_030::WinitWindowAccessor};
use tracing::warn;
use wisp_ipc::{GuiPage, ShowGui};

use crate::ui::{AppWindow, Page};

/// Restoring a minimized window completes in winit's event loop, after which it can take focus.
const RESTORE_DELAY: Duration = Duration::from_millis(150);

pub fn ui_page(page: GuiPage) -> Page {
    match page {
        GuiPage::Dashboard => Page::Dashboard,
        GuiPage::Containers => Page::Containers,
        GuiPage::Compose => Page::Compose,
        GuiPage::Images => Page::Images,
        GuiPage::Volumes => Page::Volumes,
        GuiPage::Networks => Page::Networks,
        GuiPage::Settings => Page::Settings,
        GuiPage::Troubleshoot => Page::Troubleshoot,
    }
}

/// Answers wispd's `show_gui` event: switch to the page and bring the window to the front.
pub fn show(app: &AppWindow, request: ShowGui) {
    if let Some(page) = request.page {
        app.set_page(ui_page(page));
    }
    let window = app.window();
    if let Err(error) = window.show() {
        warn!(error = %error, "cannot show the window");
    }
    if window.is_minimized() {
        window.set_minimized(false);
        let weak = app.as_weak();
        Timer::single_shot(RESTORE_DELAY, move || {
            if let Some(app) = weak.upgrade() {
                focus(&app);
            }
        });
    } else {
        focus(app);
    }
}

fn focus(app: &AppWindow) {
    app.window()
        .with_winit_window(|window| window.focus_window());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_has_a_ui_page() {
        let pages: Vec<Page> = GuiPage::ALL.into_iter().map(ui_page).collect();
        for (i, page) in pages.iter().enumerate() {
            assert!(!pages[i + 1..].contains(page), "{page:?} is mapped twice");
        }
        assert_eq!(ui_page(GuiPage::Troubleshoot), Page::Troubleshoot);
    }
}
