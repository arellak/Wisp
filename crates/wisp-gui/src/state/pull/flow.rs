use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use super::{PullFailure, PullPhase, PullProgress, PullView};
use crate::{
    services::{clipboard, docker::Request},
    state::{
        bindings::{self, Requests, view},
        paste::{self, Pasted},
        reference::{self, DOCKER_HUB},
        resources::Filter,
    },
    ui::{
        self, AppWindow, EnginePhase, Page, PullFlow, PullStage, StatusTone, ToastAction, ToastData,
    },
};

fn note(pasted: &Pasted) -> String {
    let mut parts = Vec::new();
    let source = pasted.source.note();
    if !source.is_empty() {
        parts.push(source);
    }
    if pasted.reference.tag.is_none() && pasted.reference.digest.is_none() {
        parts.push("No tag given, so latest is pulled".to_owned());
    }
    parts.join(". ")
}

/// What the pull dialog shows for the text in its field.
pub fn target(text: &str) -> ui::PullTarget {
    if text.trim().is_empty() {
        return ui::PullTarget::default();
    }
    match paste::normalize(text) {
        Ok(pasted) => ui::PullTarget {
            valid: true,
            reference: pasted.reference.pull_name().into(),
            canonical: pasted.reference.canonical().into(),
            note: note(&pasted).into(),
            error: "".into(),
        },
        Err(error) => ui::PullTarget {
            error: error.to_string().into(),
            ..ui::PullTarget::default()
        },
    }
}

fn phase(phase: PullPhase) -> ui::PullPhase {
    match phase {
        PullPhase::Starting => ui::PullPhase::Starting,
        PullPhase::Running => ui::PullPhase::Running,
        PullPhase::Done => ui::PullPhase::Done,
        PullPhase::Failed => ui::PullPhase::Failed,
        PullPhase::Cancelled => ui::PullPhase::Cancelled,
    }
}

pub fn state(view: &PullView) -> ui::PullState {
    let parsed = reference::parse(&view.reference).ok();
    let canonical = parsed
        .as_ref()
        .map_or_else(|| view.reference.clone(), |r| r.canonical());
    let registry = parsed
        .as_ref()
        .map_or(DOCKER_HUB, |r| r.registry())
        .to_owned();
    let lines: Vec<ui::PullLine> = view
        .lines
        .iter()
        .map(|line| ui::PullLine {
            id: line.id.as_deref().unwrap_or_default().into(),
            status: line.status.as_str().into(),
            progress: line.progress.as_str().into(),
            fraction: line.fraction.unwrap_or_default(),
            has_fraction: line.fraction.is_some(),
        })
        .collect();
    let overall = view.overall.as_ref();
    ui::PullState {
        phase: phase(view.phase),
        reference: canonical.into(),
        pull_name: view.reference.as_str().into(),
        message: view.message.as_str().into(),
        title: view
            .failure
            .map(|failure| failure.title(&registry))
            .unwrap_or_default()
            .into(),
        hint: view
            .failure
            .map(|failure| failure.hint(&registry))
            .unwrap_or_default()
            .into(),
        can_login: view.failure.is_some_and(PullFailure::offers_login),
        overall: overall.map_or(0.0, |o| o.fraction),
        has_overall: overall.is_some(),
        summary: overall
            .map(|o| o.summary.as_str())
            .unwrap_or_default()
            .into(),
        registry: registry.into(),
        lines: ModelRc::from(Rc::new(VecModel::from(lines))),
    }
}

pub fn busy(app: &AppWindow) -> bool {
    matches!(
        app.global::<PullFlow>().get_state().phase,
        ui::PullPhase::Starting | ui::PullPhase::Running,
    )
}

/// Opens the dialog with `text` in its field, unless a pull is under way.
pub fn begin(app: &AppWindow, text: &str, origin: &str) {
    let flow = app.global::<PullFlow>();
    flow.set_stage(PullStage::Pull);
    flow.set_open(true);
    if busy(app) {
        return;
    }
    flow.set_state(ui::PullState::default());
    flow.set_draft(text.into());
    flow.set_origin(origin.into());
}

/// The engine cannot start from here: wispd is offline. A missing engine installs on start.
fn engine_unavailable(engine: &ui::EngineStatus) -> Option<String> {
    (engine.phase == EnginePhase::Offline).then(|| engine.detail.to_string())
}

pub fn start(app: &AppWindow, requests: &Requests, text: &str) {
    let Ok(pasted) = paste::normalize(text) else {
        return;
    };
    let name = pasted.reference.pull_name();
    let flow = app.global::<PullFlow>();
    let engine = app.get_engine();
    if let Some(message) = engine_unavailable(&engine) {
        let mut progress = PullProgress::new(&name);
        progress.fail_with(PullFailure::Engine, message);
        flow.set_state(state(&progress.view()));
        return;
    }
    let waiting = if engine.phase == EnginePhase::Running {
        PullPhase::Running
    } else {
        PullPhase::Starting
    };
    flow.set_state(state(&PullView::new(&name, waiting)));
    requests(Request::Pull(name));
}

/// Applies the action service's view of the pull; a running pull keeps its dialog open.
pub fn apply(app: &AppWindow, view: &PullView) {
    let flow = app.global::<PullFlow>();
    if matches!(view.phase, PullPhase::Starting | PullPhase::Running) && !flow.get_open() {
        flow.set_stage(PullStage::Pull);
        flow.set_open(true);
    }
    flow.set_state(state(view));
}

/// A pull that waits for the engine fails as soon as the engine cannot run.
pub fn engine_changed(app: &AppWindow, before: &ui::EngineStatus, after: &ui::EngineStatus) {
    let flow = app.global::<PullFlow>();
    if flow.get_state().phase != ui::PullPhase::Starting || before.phase == after.phase {
        return;
    }
    if after.phase == EnginePhase::Failed || engine_unavailable(after).is_some() {
        flow.invoke_abandon(after.detail.clone());
    }
}

fn toast(app: &AppWindow, title: &str, message: &str) {
    app.invoke_show_toast(ToastData {
        tone: StatusTone::Warning,
        title: title.into(),
        message: message.into(),
        action: ToastAction::None,
    });
}

/// Ctrl+V on the Images page: an image reference on the clipboard opens the pull dialog.
pub fn paste_clipboard(app: &AppWindow, text: Result<String, String>) {
    let text = match text {
        Ok(text) => text,
        Err(error) => return toast(app, "Could not read the clipboard", &error),
    };
    match paste::normalize(&text) {
        Ok(pasted) => {
            let origin = match pasted.source.note() {
                note if note.is_empty() => "Pasted from the clipboard.".to_owned(),
                note => format!("{note} on the clipboard."),
            };
            begin(app, &pasted.text, &origin);
        }
        Err(error) => toast(
            app,
            "The clipboard holds no image reference",
            &error.to_string(),
        ),
    }
}

/// "Show in Images": selects the pulled image, clearing a search that would hide it.
pub fn show_in_images(app: &AppWindow, name: &str) {
    let flow = app.global::<PullFlow>();
    flow.set_open(false);
    app.set_page(Page::Images);
    let current = app.get_image_filter();
    let found = view(app, |view| {
        let mut found = view.images.select_key(name).map(|row| (row, false));
        if found.is_none() && !current.search.is_empty() {
            view.images.set_filter(&Filter {
                search: String::new(),
                show_all: current.show_all,
                grouped: false,
            });
            found = view.images.select_key(name).map(|row| (row, true));
        }
        bindings::sync(app, &view);
        found
    })
    .flatten();
    match found {
        Some((row, cleared)) => {
            if cleared {
                app.set_image_filter(ui::ListFilter {
                    search: "".into(),
                    ..current
                });
            }
            flow.set_reveal(i32::try_from(row).unwrap_or(-1));
        }
        None => {
            let search = reference::parse(name).map_or_else(|_| name.to_owned(), |r| r.familiar());
            let filter = ui::ListFilter {
                search: search.into(),
                ..current
            };
            app.set_image_filter(filter.clone());
            app.invoke_resource_filter_changed(ui::ResourceKind::Images, filter);
        }
    }
}

pub fn bind(app: &AppWindow, requests: &Requests) {
    let flow = app.global::<PullFlow>();
    flow.on_preview(|text| target(&text));
    let weak = app.as_weak();
    flow.on_begin(move |text| {
        if let Some(app) = weak.upgrade() {
            begin(&app, &text, "");
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    flow.on_start(move |text| {
        if let Some(app) = weak.upgrade() {
            start(&app, &send, &text);
        }
    });
    let send = requests.clone();
    flow.on_cancel(move || send(Request::CancelPull));
    let send = requests.clone();
    flow.on_abandon(move |message| send(Request::EngineFailed(message.to_string())));
    let weak = app.as_weak();
    flow.on_paste(move || {
        if let Some(app) = weak.upgrade() {
            paste_clipboard(&app, clipboard::paste().map_err(|e| e.to_string()));
        }
    });
    let weak = app.as_weak();
    flow.on_show(move |name| {
        if let Some(app) = weak.upgrade() {
            show_in_images(&app, &name);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_preview_shows_what_is_pulled() {
        let empty = target("  ");
        assert!(!empty.valid && empty.error.is_empty());

        let hub = target("https://hub.docker.com/_/alpine/tags?name=3.20");
        assert!(hub.valid);
        assert_eq!(hub.reference, "alpine:3.20");
        assert_eq!(hub.canonical, "docker.io/library/alpine:3.20");
        assert_eq!(hub.note, "Read from the Docker Hub link");

        let untagged = target("docker run -d nginx");
        assert_eq!(
            untagged.note,
            "Read from the docker run command. No tag given, so latest is pulled",
        );

        let invalid = target("Nginx");
        assert!(!invalid.valid);
        assert!(
            invalid.error.starts_with("Invalid repository"),
            "{}",
            invalid.error,
        );
    }

    #[test]
    fn the_state_names_the_registry_and_the_failure() {
        let mut progress = PullProgress::new("ghcr.io/acme/private:1");
        progress.fail("unauthorized: authentication required".to_owned());
        let failed = state(&progress.view());
        assert_eq!(failed.phase, ui::PullPhase::Failed);
        assert_eq!(failed.reference, "ghcr.io/acme/private:1");
        assert_eq!(failed.registry, "ghcr.io");
        assert!(failed.can_login);
        assert_eq!(
            failed.title,
            "Access to the repository on ghcr.io was denied",
        );

        let mut progress = PullProgress::new("alpine:3.20");
        progress.finish();
        let done = state(&progress.view());
        assert_eq!(done.reference, "docker.io/library/alpine:3.20");
        assert_eq!(done.pull_name, "alpine:3.20");
        assert_eq!(done.registry, "docker.io");
        assert!(!done.can_login && done.title.is_empty());
    }
}
