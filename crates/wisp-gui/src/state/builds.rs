use crate::services::builds::BuilderAction;
use crate::{
    services::{
        Command,
        builds::{BuilderInfo, Buildx, Record, TIMEOUT, builder_name, read_build_file},
        compose::TokioRunner,
    },
    state::LogModel,
    ui::{AppWindow, BuildRow, BuildState, BuilderRow, EnginePhase},
};
use slint::{ComponentHandle, ModelRc};
use std::rc::Rc;
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    watch,
};

enum Request {
    Manage(BuilderAction, String),
    Refresh,
    Inspect(String),
    Builder(bool),
    Export(String, std::path::PathBuf),
    Open(std::path::PathBuf),
    Prune,
}

pub(crate) struct Job {
    app: slint::Weak<AppWindow>,
    builder: String,
    request: Request,
}

enum Reply {
    Managed(String),
    Overview(
        Result<Vec<Record>, String>,
        Result<String, String>,
        Vec<BuilderInfo>,
    ),
    Display {
        id: String,
        title: String,
        text: String,
    },
    Saved,
}

/// The builder chosen in Wisp, kept across restarts; Docker's own selection is unchanged.
fn saved_builder(file: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    builder_name(&text).ok().map(str::to_owned)
}

fn save_builder(file: &std::path::Path, builder: &str) {
    if let Err(e) = std::fs::write(file, builder) {
        tracing::warn!(error = %e, "cannot remember the selected Buildx builder");
    }
}

pub(crate) fn bind(app: &AppWindow, state_dir: &std::path::Path) -> UnboundedReceiver<Job> {
    let file = state_dir.join("buildx-builder");
    if let Some(builder) = saved_builder(&file) {
        app.global::<BuildState>().set_builder(builder.into());
    }
    let (sender, receiver) = unbounded_channel();
    let weak = app.as_weak();
    let send = Rc::new(move |request| {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<BuildState>();
        if state.get_busy() || app.get_engine().phase != EnginePhase::Running {
            return;
        }
        let keep_detail = matches!(request, Request::Export(..));
        if sender
            .send(Job {
                app: app.as_weak(),
                builder: state.get_builder().to_string(),
                request,
            })
            .is_ok()
        {
            state.set_busy(true);
            state.set_note("Reading Buildx…".into());
            if !keep_detail {
                state.set_lines(ModelRc::default());
                state.set_selected("".into());
                state.set_record_id("".into());
            }
        } else {
            state.set_note("Build service unavailable.".into());
        }
    });
    let state = app.global::<BuildState>();
    let refresh = send.clone();
    state.on_refresh(move || refresh(Request::Refresh));
    let create = send.clone();
    state.on_create_builder(move |name| {
        create(Request::Manage(BuilderAction::Create, name.to_string()))
    });
    let stop = send.clone();
    state.on_stop_builder(move |name| stop(Request::Manage(BuilderAction::Stop, name.to_string())));
    let remove = send.clone();
    state.on_remove_builder(move |name| {
        remove(Request::Manage(BuilderAction::Remove, name.to_string()))
    });
    let inspect = send.clone();
    state.on_inspect(move |id| inspect(Request::Inspect(id.to_string())));
    let (weak, select) = (app.as_weak(), send.clone());
    state.on_select_builder(move |name| {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<BuildState>();
        if state.get_busy() {
            return;
        }
        match builder_name(&name) {
            Ok(builder) => {
                save_builder(&file, builder);
                state.set_builder(builder.into());
                state.set_rows(ModelRc::default());
                state.set_cache("".into());
                select(Request::Refresh);
            }
            Err(error) => state.set_note(error.into()),
        }
    });
    let builder = send.clone();
    state.on_show_builder(move |start| builder(Request::Builder(start)));
    let trace = send.clone();
    state.on_trace(move |id, path| {
        let path = std::path::PathBuf::from(path.trim());
        if id.is_empty() {
            trace(Request::Open(path));
        } else {
            trace(Request::Export(id.to_string(), path));
        }
    });
    state.on_prune(move || send(Request::Prune));
    receiver
}

fn show(app: &AppWindow, result: Result<Reply, String>) {
    let state = app.global::<BuildState>();
    state.set_busy(false);
    match result {
        Ok(Reply::Managed(message)) => {
            state.set_rows(ModelRc::default());
            state.set_cache("Refresh to update".into());
            state.set_note(message.into());
        }
        Err(error) => state.set_note(error.into()),
        Ok(Reply::Saved) => state.set_note("Trace saved.".into()),
        Ok(Reply::Display { id, title, text }) => {
            state.set_record_id(id.into());
            let model = Rc::new(LogModel::new(10_000));
            model.push_batch(
                text.lines()
                    .rev()
                    .take(10_000)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|line| line.chars().take(2000).collect()),
            );
            state.set_lines(ModelRc::from(model));
            state.set_selected(title.into());
            state.set_note(
                if text.is_empty() {
                    "No log available."
                } else {
                    ""
                }
                .into(),
            );
        }
        Ok(Reply::Overview(history, usage, builders)) => {
            let builders: Vec<BuilderRow> = builders
                .into_iter()
                .map(|b| BuilderRow {
                    name: b.name.into(),
                    detail: b.detail.into(),
                })
                .collect();
            state.set_builders(ModelRc::from(builders.as_slice()));
            state.set_cache(
                usage
                    .unwrap_or_else(|e| format!("Cache unavailable. {e}"))
                    .into(),
            );
            let mut rows = Vec::new();
            let note = match history {
                Err(error) => error,
                Ok(items) => {
                    rows = items
                        .into_iter()
                        .map(|r| BuildRow {
                            id: r.id.into(),
                            name: r.name.into(),
                            summary: r.summary.into(),
                        })
                        .collect();
                    if rows.is_empty() {
                        "No builds on this engine yet.".into()
                    } else {
                        String::new()
                    }
                }
            };
            state.set_rows(ModelRc::from(rows.as_slice()));
            state.set_note(note.into());
        }
    }
}

pub(crate) async fn run(
    mut client: Buildx<TokioRunner>,
    mut jobs: UnboundedReceiver<Job>,
    mut running: watch::Receiver<bool>,
    commands: UnboundedSender<Command>,
) {
    while let Some(Job {
        app,
        request,
        builder,
    }) = jobs.recv().await
    {
        let _ = running.borrow_and_update();
        let task = async {
            client.select(&builder)?;
            match request {
                Request::Builder(start) => {
                    let description = client.inspect_builder(start).await?;
                    return Ok(Reply::Display {
                        id: String::new(),
                        title: format!("Builder {builder}"),
                        text: description,
                    });
                }
                Request::Export(id, path) => {
                    client.export_trace(&id, path).await?;
                    return Ok(Reply::Saved);
                }
                Request::Open(path) => {
                    let text = tokio::task::spawn_blocking(move || read_build_file(&path))
                        .await
                        .map_err(|_| "Could not open trace.")??;
                    return Ok(Reply::Display {
                        id: String::new(),
                        title: "Local build data".into(),
                        text,
                    });
                }
                Request::Inspect(id) => {
                    let (summary, text) = client.details(&id).await?;
                    return Ok(Reply::Display {
                        title: format!("{id} · {summary}"),
                        id,
                        text,
                    });
                }
                Request::Prune => {
                    client.prune().await?;
                    if builder == "default" {
                        commands.send(Command::TrimDisk).map_err(
                            |_| "Cache pruned, but the disk trim could not be requested.",
                        )?;
                    }
                }
                Request::Refresh => {}
                Request::Manage(action, name) => {
                    return client.manage(action, &name).await.map(Reply::Managed);
                }
            }
            Ok(Reply::Overview(
                client.history().await,
                client.usage().await,
                client.builders().await.unwrap_or_default(),
            ))
        };
        let result = if *running.borrow() {
            tokio::select! {
                _ = running.changed() => Err("Engine state changed. Refresh to retry.".to_owned()),
                result = tokio::time::timeout(TIMEOUT, task) => result.unwrap_or_else(|_|Err("Buildx timed out. Refresh to retry.".into())),
            }
        } else {
            Err("Engine stopped.".into())
        };
        let _ = app.upgrade_in_event_loop(move |app| show(&app, result));
    }
}
