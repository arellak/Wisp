use slint::{ComponentHandle, ModelRc, SharedString};
use std::{cell::RefCell, rc::Rc};
use tokio::sync::{
    mpsc::{self, Receiver},
    oneshot,
};

use crate::{
    services::registry::{Client, Entry, Request, destination},
    ui::{AppWindow, RegistryRow, RegistryState},
};

#[cfg(all(test, windows))]
mod acceptance;

pub(crate) struct Job {
    app: slint::Weak<AppWindow>,
    request: Work,
}

enum Work {
    Account(Request),
    Browse(String, String),
    Publish {
        reference: String,
        id: String,
        cancel: oneshot::Receiver<()>,
    },
}

enum Outcome {
    Accounts(Vec<Entry>, &'static str),
    Catalog(Vec<String>),
    Published,
}

pub(crate) fn bind(app: &AppWindow) -> Receiver<Job> {
    let (sender, jobs) = mpsc::channel(1);
    let weak = app.as_weak();
    let send = Rc::new(move |request| {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<RegistryState>();
        if state.get_busy() {
            return;
        }
        let publishing = matches!(request, Work::Publish { .. });
        state.set_catalog(ModelRc::default());
        if sender
            .try_send(Job {
                app: app.as_weak(),
                request,
            })
            .is_ok()
        {
            state.set_busy(true);
            state.set_publishing(publishing);
            state.set_note(
                if publishing {
                    "Checking the local tag…"
                } else {
                    "Working…"
                }
                .into(),
            );
        } else {
            state.set_note("Registry service unavailable.".into());
        }
    });
    let state = app.global::<RegistryState>();
    let refresh = send.clone();
    state.on_refresh(move || refresh(Work::Account(Request::Refresh)));
    let login = send.clone();
    state.on_login(move |registry, username, secret| {
        login(Work::Account(Request::Login {
            registry: registry.to_string(),
            username: username.to_string(),
            secret: secret.to_string(),
        }))
    });
    let logout = send.clone();
    state.on_logout(move |name| logout(Work::Account(Request::Logout(name.to_string()))));
    let browse = send.clone();
    state.on_browse(move |registry, repo| {
        browse(Work::Browse(registry.to_string(), repo.to_string()))
    });
    state.on_destination(|name| destination(name.as_str()).unwrap_or_default().into());
    let active = Rc::new(RefCell::new(None));
    let stop = active.clone();
    let weak = app.as_weak();
    state.on_publish(move |reference, id| {
        let Some(app) = weak.upgrade() else { return };
        if app.global::<RegistryState>().get_busy() {
            return;
        }
        let (sender, cancel) = oneshot::channel();
        *active.borrow_mut() = Some(sender);
        send(Work::Publish {
            reference: reference.to_string(),
            id: id.to_string(),
            cancel,
        });
    });
    state.on_cancel_publish(move || {
        if let Some(cancel) = stop.borrow_mut().take() {
            let _ = cancel.send(());
        }
    });
    jobs
}

pub(crate) async fn run(client: Result<Client, &'static str>, mut jobs: Receiver<Job>) {
    while let Some(Job { app, request }) = jobs.recv().await {
        let result = match (&client, request) {
            (Err(error), _) => Err(*error),
            (Ok(client), Work::Account(request)) => client
                .apply(request)
                .await
                .map(|(rows, note)| Outcome::Accounts(rows, note)),
            (Ok(client), Work::Browse(host, repo)) => {
                client.browse(host, repo).await.map(Outcome::Catalog)
            }
            (
                Ok(client),
                Work::Publish {
                    reference,
                    id,
                    cancel,
                },
            ) => client
                .publish(&reference, &id, cancel, |count| {
                    let _ = app.upgrade_in_event_loop(move |app| {
                        app.global::<RegistryState>().set_note(if count == 0 {
                            "Pushing layers…".into()
                        } else {
                            format!("{count} layers ready on the registry").into()
                        });
                    });
                })
                .await
                .map(|()| Outcome::Published),
        };
        let _ = app.upgrade_in_event_loop(move |app| {
            let state = app.global::<RegistryState>();
            state.set_busy(false);
            state.set_publishing(false);
            match result {
                Ok(Outcome::Published) => state.set_note("Image pushed successfully.".into()),
                Ok(Outcome::Catalog(items)) => {
                    let values = items
                        .into_iter()
                        .map(SharedString::from)
                        .collect::<Vec<_>>();
                    state.set_catalog(ModelRc::from(values.as_slice()));
                    state.set_note(
                        if values.is_empty() {
                            "No entries found."
                        } else {
                            "Showing up to 100 entries."
                        }
                        .into(),
                    );
                }
                Ok(Outcome::Accounts(entries, note)) => {
                    let rows = entries
                        .into_iter()
                        .map(|entry| RegistryRow {
                            name: entry.name.into(),
                            managed: entry.managed,
                        })
                        .collect::<Vec<_>>();
                    state.set_rows(ModelRc::from(rows.as_slice()));
                    state.set_note(note.into());
                }
                Err(message) => state.set_note(message.into()),
            }
        });
    }
}
