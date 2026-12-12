#![allow(clippy::unwrap_used)]

mod common;

use common::{Frame, Recorded, check, headless, render, snapshot_dir, start};
use slint::{
    ComponentHandle, Model, SharedString,
    platform::{Key, WindowEvent},
};
use wisp_core::{EngineState, ErrorCode};
use wisp_gui::{
    services::{
        Update,
        docker::{ActionUpdate, Request},
    },
    state::{
        pull::{Overall, PullFailure, PullLine, PullPhase, PullView, flow},
        resources::{Change, FeedStatus, Image, Snapshot},
        store,
    },
    ui::{self, AppWindow, Page, PullStage},
};

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 720;

fn press(app: &AppWindow, key: impl Into<SharedString>) {
    let text = key.into();
    let window = app.window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

fn with_control(app: &AppWindow, key: &str) {
    app.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    press(app, key);
    app.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
}

fn image(i: u8, tag: &str) -> Image {
    Image {
        id: format!("sha256:{i:02x}{:062x}", 0),
        tags: vec![tag.to_owned()],
        created: 1_700_000_000,
        size: 8_000_000,
    }
}

fn view(phase: PullPhase, lines: Vec<PullLine>) -> PullView {
    PullView {
        lines,
        ..PullView::new("alpine:3.20", phase)
    }
}

fn layer(id: &str, status: &str, fraction: Option<f32>, progress: &str) -> PullLine {
    PullLine {
        id: Some(id.to_owned()),
        status: status.to_owned(),
        progress: progress.to_owned(),
        fraction,
    }
}

/// The overlay of a dialog darkens the page.
fn page_luminance(frame: &Frame) -> u32 {
    frame.mean_luminance(260, 300, 600, 200)
}

#[test]
fn pull_dialog_from_any_page_with_paste_lazy_start_and_results() {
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
    let flow_state = app.global::<ui::PullFlow>();

    start(&app, &context, EngineState::Stopped);
    app.set_page(Page::Dashboard);
    let plain = shot("pull-dashboard");
    with_control(&app, "p");
    assert!(
        flow_state.get_open(),
        "Ctrl+P opens the pull dialog on any page",
    );
    assert_eq!(flow_state.get_state().phase, ui::PullPhase::Idle);
    let empty = shot("pull-dialog-empty");
    assert!(page_luminance(&empty) < page_luminance(&plain));
    press(&app, Key::Escape);
    assert!(!flow_state.get_open(), "Escape closes an idle dialog");
    render(&window);

    flow::paste_clipboard(&app, Ok("hello there".to_owned()));
    assert!(
        !flow_state.get_open(),
        "text that is no image reference only shows a toast",
    );
    flow::paste_clipboard(
        &app,
        Ok("docker run -d \\\n  -p 8080:80 \\\n  nginx:1.27\n".to_owned()),
    );
    assert!(flow_state.get_open());
    assert_eq!(flow_state.get_draft(), "nginx:1.27");
    assert_eq!(
        flow_state.get_origin(),
        "Read from the docker run command on the clipboard.",
    );
    let target = flow_state.invoke_preview(flow_state.get_draft());
    assert!(target.valid);
    assert_eq!(target.canonical, "docker.io/library/nginx:1.27");
    shot("pull-dialog-pasted");

    flow_state.invoke_start(flow_state.get_draft());
    assert_eq!(recorded.take(), [Request::Pull("nginx:1.27".to_owned())]);
    assert_eq!(
        flow_state.get_state().phase,
        ui::PullPhase::Starting,
        "a stopped engine is started for the pull",
    );
    shot("pull-starting-engine");
    start(&app, &context, EngineState::Starting);
    assert!(recorded.take().is_empty());
    start(
        &app,
        &context,
        EngineState::Failed {
            code: ErrorCode::Internal,
            message: "dockerd exited".to_owned(),
        },
    );
    assert_eq!(
        recorded.take(),
        [Request::EngineFailed(app.get_engine().detail.to_string())],
        "a failed engine ends the waiting pull",
    );

    start(&app, &context, EngineState::Running);
    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(Snapshot {
            images: vec![image(1, "busybox:1.37"), image(2, "alpine:3.20")],
            ..Snapshot::default()
        }))]),
    );
    flow_state.invoke_begin("".into());
    flow_state.set_draft("https://hub.docker.com/_/alpine/tags?name=3.20".into());
    flow_state.invoke_start(flow_state.get_draft());
    assert_eq!(recorded.take(), [Request::Pull("alpine:3.20".to_owned())]);
    assert_eq!(flow_state.get_state().phase, ui::PullPhase::Running);
    store::apply(
        &app,
        &context,
        Update::Action(ActionUpdate::Pull(PullView {
            overall: Some(Overall {
                fraction: 0.44,
                summary: "1 of 2 layers done, 1.4MB of 3.6MB downloaded".to_owned(),
            }),
            ..view(
                PullPhase::Running,
                vec![
                    PullLine {
                        id: Some("3.20".to_owned()),
                        status: "Pulling from library/alpine".to_owned(),
                        progress: String::new(),
                        fraction: None,
                    },
                    layer("a258b2a6b59a", "Downloading", Some(0.4), "1.4MB/3.6MB"),
                    layer("b1c2d3e4f5a6", "Already exists", None, ""),
                ],
            )
        })),
    );
    let running = flow_state.get_state();
    assert_eq!(running.reference, "docker.io/library/alpine:3.20");
    assert_eq!(running.lines.row_count(), 3);
    assert!(running.has_overall);
    with_control(&app, "p");
    assert_eq!(
        flow_state.get_state().phase,
        ui::PullPhase::Running,
        "Ctrl+P during a pull keeps it",
    );
    shot("pull-running");

    let mut failed = view(PullPhase::Failed, Vec::new());
    failed.failure = Some(PullFailure::RateLimit);
    failed.message = "toomanyrequests: You have reached your pull rate limit.".to_owned();
    store::apply(&app, &context, Update::Action(ActionUpdate::Pull(failed)));
    let state = flow_state.get_state();
    assert_eq!(state.title, "Docker Hub rate limit reached");
    assert!(state.can_login);
    assert_eq!(state.registry, "docker.io");
    shot("pull-failed-rate-limit");
    flow_state.set_stage(PullStage::Login);
    shot("pull-login");
    press(&app, Key::Escape);
    assert_eq!(
        flow_state.get_stage(),
        PullStage::Pull,
        "closing the login returns to the pull",
    );

    store::apply(
        &app,
        &context,
        Update::Action(ActionUpdate::Pull(view(
            PullPhase::Done,
            vec![layer("a258b2a6b59a", "Pull complete", None, "")],
        ))),
    );
    assert_eq!(flow_state.get_state().phase, ui::PullPhase::Done);
    shot("pull-done");
    flow_state.set_stage(PullStage::Run);
    shot("pull-run");
    flow_state.set_stage(PullStage::Pull);

    let filter = ui::ListFilter {
        search: "busybox".into(),
        show_all: false,
        grouped: false,
    };
    app.set_image_filter(filter.clone());
    app.invoke_resource_filter_changed(ui::ResourceKind::Images, filter);
    flow_state.invoke_show(flow_state.get_state().pull_name);
    assert!(!flow_state.get_open());
    assert_eq!(app.get_page(), Page::Images);
    assert_eq!(
        app.get_image_filter().search,
        "",
        "a search that hid the image is cleared",
    );
    let selection = app.get_image_selection();
    assert_eq!(
        (selection.count, selection.reference.as_str()),
        (1, "alpine:3.20"),
    );
    shot("pull-shown-in-images");
    assert_eq!(
        flow_state.get_reveal(),
        -1,
        "the Images page scrolled to it",
    );

    app.hide().unwrap();
}
