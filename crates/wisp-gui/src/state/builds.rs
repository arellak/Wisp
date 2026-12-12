use crate::services::builds::BuilderAction;
use crate::{
    services::{
        Command,
        builds::{Buildx, Record, TIMEOUT},
        compose::TokioRunner,
    },
    state::LogModel,
    ui::{AppWindow, BuildRow, BuildState, EnginePhase},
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
    Prune,
}

pub(crate) struct Job {
    app: slint::Weak<AppWindow>,
    request: Request,
}

enum Reply {
    Managed(String),
    Overview(Result<Vec<Record>, String>, Result<String, String>),
    Details(String, String, String),
}

pub(crate) fn bind(app: &AppWindow) -> UnboundedReceiver<Job> {
    let (sender, receiver) = unbounded_channel();
    let weak = app.as_weak();
    let send = Rc::new(move |request| {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<BuildState>();
        if state.get_busy() || app.get_engine().phase != EnginePhase::Running {
            return;
        }
        if sender
            .send(Job {
                app: app.as_weak(),
                request,
            })
            .is_ok()
        {
            state.set_busy(true);
            state.set_note("Reading Buildx…".into());
            state.set_lines(ModelRc::default());
            state.set_selected("".into());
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
        Ok(Reply::Details(id, summary, text)) => {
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
            state.set_selected(format!("{id} · {summary}").into());
            state.set_note(
                if text.is_empty() {
                    "No log available."
                } else {
                    ""
                }
                .into(),
            );
        }
        Ok(Reply::Overview(history, usage)) => {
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
    client: Buildx<TokioRunner>,
    mut jobs: UnboundedReceiver<Job>,
    mut running: watch::Receiver<bool>,
    commands: UnboundedSender<Command>,
) {
    while let Some(Job { app, request }) = jobs.recv().await {
        let _ = running.borrow_and_update();
        let task = async {
            match request {
                Request::Inspect(id) => {
                    let (summary, text) = client.details(&id).await?;
                    return Ok(Reply::Details(id, summary, text));
                }
                Request::Prune => {
                    client.prune().await?;
                    commands
                        .send(Command::TrimDisk)
                        .map_err(|_| "Cache pruned, but the disk trim could not be requested.")?;
                }
                Request::Refresh => {}
                Request::Manage(action, name) => {
                    return client.manage(action, &name).await.map(Reply::Managed);
                }
            }
            Ok(Reply::Overview(
                client.history().await,
                client.usage().await,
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
