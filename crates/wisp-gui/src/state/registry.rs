use slint::{ComponentHandle, ModelRc};
use std::rc::Rc;
use tokio::sync::mpsc::{self, Receiver};

use crate::{
    services::registry::{Client, Request},
    ui::{AppWindow, RegistryRow, RegistryState},
};

#[cfg(all(test, windows))]
mod acceptance;

pub(crate) struct Job {
    app: slint::Weak<AppWindow>,
    request: Request,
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
        if sender
            .try_send(Job {
                app: app.as_weak(),
                request,
            })
            .is_ok()
        {
            state.set_busy(true);
            state.set_note("Working…".into());
        } else {
            state.set_note("Registry service unavailable.".into());
        }
    });
    let state = app.global::<RegistryState>();
    let refresh = send.clone();
    state.on_refresh(move || refresh(Request::Refresh));
    let login = send.clone();
    state.on_login(move |registry, username, secret| {
        login(Request::Login {
            registry: registry.to_string(),
            username: username.to_string(),
            secret: secret.to_string(),
        })
    });
    state.on_logout(move |name| send(Request::Logout(name.to_string())));
    jobs
}

pub(crate) async fn run(client: Result<Client, &'static str>, mut jobs: Receiver<Job>) {
    while let Some(Job { app, request }) = jobs.recv().await {
        let result = match &client {
            Ok(client) => client.apply(request).await,
            Err(error) => Err(*error),
        };
        let _ = app.upgrade_in_event_loop(move |app| {
            let state = app.global::<RegistryState>();
            state.set_busy(false);
            match result {
                Ok((entries, note)) => {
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
