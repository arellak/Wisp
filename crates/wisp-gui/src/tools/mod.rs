mod models;

use crate::ui::{AppWindow, ToolState};
use slint::ComponentHandle;
use std::{cell::RefCell, path::Path, rc::Rc, time::Duration};
use tokio::sync::oneshot;
use wisp_core::{
    Paths,
    catalog::{Catalog, Entry, Kind},
};

#[derive(Default)]
struct Answer {
    result: String,
    reviewed: Option<Entry>,
    id: Option<String>,
}

fn review(entry: &Entry) -> String {
    format!(
        "{} · claimed author {} (unverified)\n{}",
        entry.id,
        entry.author,
        entry.permissions(),
    )
}

fn manifest(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(path.components().next(),Some(Component::Prefix(prefix)) if matches!(prefix.kind(),Prefix::Disk(_)))
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn catalog_action(
    paths: &Paths,
    kind: Kind,
    action: &str,
    id: &str,
    source: &str,
    reviewed: Option<&Entry>,
) -> anyhow::Result<Answer> {
    let catalog = Catalog::new(&paths.data_dir);
    let mut answer = Answer::default();
    if action == "list" {
        let rows = catalog
            .list(kind)?
            .into_iter()
            .map(|entry| {
                let state = if catalog.approved(&entry) {
                    "Enabled"
                } else {
                    "Disabled"
                };
                format!("{}    {state}    {}", entry.id, entry.author)
            })
            .collect::<Vec<_>>();
        answer.result = if rows.is_empty() {
            "Nothing installed yet.".into()
        } else {
            rows.join("\n")
        };
        return Ok(answer);
    }
    if action == "install" {
        let path = Path::new(source.trim());
        anyhow::ensure!(
            manifest(path),
            "Enter the full path to a local manifest file.",
        );
        let entry = catalog.install(path, kind)?;
        answer.result = format!(
            "Installed {} disabled. Review permissions before enabling.",
            entry.id,
        );
        answer.id = Some(entry.id);
        return Ok(answer);
    }
    let entry = catalog.get(id, kind)?;
    answer.result = match action {
        "review" => {
            let description = review(&entry);
            answer.reviewed = Some(entry);
            description
        }
        "enable" => {
            anyhow::ensure!(
                reviewed == Some(&entry),
                "The selection changed. Review it again.",
            );
            catalog.enable(&entry)?;
            format!("Enabled {id}.")
        }
        "open" => {
            anyhow::ensure!(
                catalog.approved(&entry),
                "Review and enable this item first.",
            );
            if kind == Kind::Card {
                entry.content
            } else {
                let cli = paths.bin_dir().join("wisp.exe");
                anyhow::ensure!(
                    cli.is_file(),
                    "Install the Wisp CLI before configuring a client.",
                );
                let value = serde_json::json!({"mcpServers":{(id):{"command":cli,"args":["mcp",id,entry.content]}}});
                serde_json::to_string_pretty(&value)?
            }
        }
        "disable" => {
            catalog.disable(&entry)?;
            if kind == Kind::Mcp {
                "Disabled for future connections. Disconnect active sessions in the client.".into()
            } else {
                "Disabled.".into()
            }
        }
        "remove" => {
            catalog.remove(&entry)?;
            answer.id = Some(String::new());
            format!("Removed {id}.")
        }
        _ => anyhow::bail!("Unknown catalog action."),
    };
    Ok(answer)
}

async fn run_model(
    action: &str,
    id: &str,
    prompt: &str,
    cpu: bool,
    cancel: oneshot::Receiver<()>,
) -> Result<Answer, String> {
    let wait = if action == "pull" { 1800 } else { 180 };
    tokio::select! {
        biased;
        _=cancel => Err("Request cancelled. Check Ollama for any changes already applied.".into()),
        result=tokio::time::timeout(Duration::from_secs(wait), models::execute(action,id,prompt,cpu)) => {
            let result=result.map_err(|_| "The runner timed out. Check its state before retrying.")??;
            Ok(Answer { result, ..Default::default() })
        }
    }
}

pub fn bind(app: &AppWindow, paths: Paths) {
    let weak = app.as_weak();
    let last_review = std::sync::Arc::new(std::sync::Mutex::new(None::<Entry>));
    let cancellation = Rc::new(RefCell::new(None::<oneshot::Sender<()>>));
    let cancel = cancellation.clone();
    app.global::<ToolState>().on_cancel(move || {
        if let Some(tx) = cancel.borrow_mut().take() {
            let _ = tx.send(());
        }
    });
    app.global::<ToolState>()
        .on_execute(move |action, id, input, cpu| {
            let Some(app) = weak.upgrade() else { return };
            let state = app.global::<ToolState>();
            if state.get_busy() {
                return;
            }
            let tab = state.get_tab();
            let id = id.trim().to_owned();
            let action = action.to_string();
            let input = input.to_string();
            let last_review = last_review.clone();
            let reviewed = last_review.lock().unwrap_or_else(|e| e.into_inner()).take();
            state.set_busy(true);
            state.set_failed(false);
            state.set_result(
                if tab == 1 {
                    "Waiting for Ollama…"
                } else {
                    "Reading local catalog…"
                }
                .into(),
            );
            state.set_reviewed("".into());
            state.set_cancellable(tab == 1);
            let (tx, rx) = oneshot::channel();
            cancellation.replace((tab == 1).then_some(tx));
            let target = weak.clone();
            let paths = paths.clone();
            let task = std::thread::Builder::new()
                .name("wisp-tools".into())
                .spawn(move || {
                    let result = if tab == 1 {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|e| e.to_string())
                            .and_then(|runtime| {
                                runtime.block_on(run_model(&action, &id, &input, cpu, rx))
                            })
                    } else {
                        let kind = if tab == 2 { Kind::Mcp } else { Kind::Card };
                        catalog_action(&paths, kind, &action, &id, &input, reviewed.as_ref())
                            .map_err(|e| e.to_string())
                    };
                    let _ = target.upgrade_in_event_loop(move |app| {
                        let state = app.global::<ToolState>();
                        state.set_busy(false);
                        state.set_cancellable(false);
                        match result {
                            Ok(answer) => {
                                if let Some(selected) = answer.id {
                                    state.set_selected(selected.into());
                                }
                                if let Some(entry) = answer.reviewed {
                                    state.set_reviewed(review(&entry).into());
                                    *last_review.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some(entry);
                                }
                                state.set_result(answer.result.into());
                            }
                            Err(error) => {
                                state.set_failed(true);
                                state.set_result(error.into());
                            }
                        }
                    });
                });
            if task.is_err() {
                state.set_busy(false);
                state.set_failed(true);
                state.set_cancellable(false);
                state.set_result("Could not start the Tools worker.".into());
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_wins_before_the_first_request() {
        let (tx, rx) = oneshot::channel();
        tx.send(()).unwrap();
        let result = run_model("list", "", "", true, rx).await;
        assert!(matches!(result,Err(message) if message.contains("cancelled")));
    }

    #[test]
    fn approval_requires_the_reviewed_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path().to_owned(), tmp.path().to_owned());
        let file = tmp.path().join("card.json");
        let catalog = Catalog::new(&paths.data_dir);
        let install = |content: &str| {
            let data = serde_json::json!({"version":1,"id":"help","author":"Test","kind":"card","content":content});
            std::fs::write(&file, data.to_string()).unwrap();
            catalog.install(&file, Kind::Card).unwrap()
        };
        let first = install("a");
        let reviewed = catalog_action(&paths, Kind::Card, "review", "help", "", None).unwrap();
        catalog.remove(&first).unwrap();
        let second = install("b");
        assert!(
            catalog_action(
                &paths,
                Kind::Card,
                "enable",
                "help",
                "",
                reviewed.reviewed.as_ref()
            )
            .is_err(),
        );
        assert!(!catalog.approved(&second));
        catalog_action(&paths, Kind::Card, "enable", "help", "", Some(&second)).unwrap();
        assert!(catalog.approved(&second));
    }
}
