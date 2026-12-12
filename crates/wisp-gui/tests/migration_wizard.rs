//! The migration wizard in the window (GH-57): offered on the dashboard, driven by its own
//! callbacks against fake engines through Detect, Choose, Migrate and Finish, and rendered at
//! every step.

#![allow(clippy::unwrap_used)]

mod common;
mod migration_common;

use std::sync::{Arc, Mutex};

use common::{Recorded, check, headless, render, snapshot_dir, start};
use migration_common::{
    ANONYMOUS, FakeConfig, Machine, Service, desktop, finished, planned, runtime,
    support::FakeEngine, wisp,
};
use slint::{ComponentHandle, Model};
use wisp_core::EngineState;
use wisp_gui::{
    services::migration::{MigrationUpdate, Unavailable},
    state::migration::{self, Wizard},
    ui::{
        AppWindow, MigrationBlock, MigrationData, MigrationNoteAction, MigrationStep, Page,
        StatusTone,
    },
};

fn pump(app: &AppWindow, wizard: &Arc<Mutex<Wizard>>, updates: Vec<MigrationUpdate>) {
    for update in updates {
        migration::apply(app, &mut wizard.lock().unwrap(), update);
    }
}

#[test]
fn the_wizard_walks_from_detection_to_next_steps() {
    let window = headless(1180, 900);
    let rt = runtime();
    let source = rt.block_on(FakeEngine::start(desktop()));
    let target = rt.block_on(FakeEngine::start(wisp()));
    let machine = Machine::new();
    let config = FakeConfig::default();
    let mut service = Service::start(machine.options(&source.host, &target.host), config.clone());
    let snapshots = snapshot_dir();

    let (app, context) = common::window(&Recorded::default());
    app.show().unwrap();
    start(&app, &context, EngineState::Running);
    let wizard = Arc::new(Mutex::new(Wizard::default()));
    migration::bind(&app, wizard.clone(), service.commands.take().unwrap());
    let data = app.global::<MigrationData>();

    pump(&app, &wizard, vec![MigrationUpdate::Offer(true)]);
    assert!(data.get_offer());
    check(&render(&window), "migration-offer", snapshots.as_deref());

    data.invoke_open();
    assert_eq!(app.get_page(), Page::Migrate);
    let mut updates = service.until(planned).into_iter();
    let detecting = updates.next().unwrap();
    assert!(matches!(detecting, MigrationUpdate::Detecting));
    pump(&app, &wizard, vec![detecting]);
    assert_eq!(data.get_step(), MigrationStep::Detecting);
    check(
        &render(&window),
        "migration-detecting",
        snapshots.as_deref(),
    );
    pump(&app, &wizard, updates.collect());
    assert_eq!(data.get_step(), MigrationStep::Review);
    assert_eq!(data.get_image_count(), "1 of 3 selected");
    assert_eq!(data.get_volume_count(), "1 of 3 selected");
    assert!(data.get_can_start() && data.get_apply_settings());
    assert_eq!(data.get_container_count(), "0 of 1 selected");
    assert!(data.get_credentials() && data.get_switch_credentials());
    assert_eq!(data.get_space().tone, StatusTone::Info);
    assert!(
        data.get_warnings()
            .iter()
            .any(|w| w.title.starts_with("Do not update")),
    );
    check(&render(&window), "migration-review", snapshots.as_deref());

    let volumes = data.get_volumes();
    let anonymous = volumes.iter().position(|v| v.name == ANONYMOUS).unwrap();
    data.invoke_toggle_volume(i32::try_from(anonymous).unwrap(), true);
    assert!(data.get_volumes().row_data(anonymous).unwrap().selected);
    assert_eq!(data.get_volume_count(), "2 of 3 selected");
    let images = data.get_images();
    let system = images
        .iter()
        .position(|i| i.name.starts_with("docker/desktop"))
        .unwrap();
    data.invoke_toggle_image(i32::try_from(system).unwrap(), true);
    assert!(!data.get_images().row_data(system).unwrap().selected);
    data.invoke_toggle_container(0, true);
    assert!(data.get_containers().row_data(0).unwrap().selected);
    assert_eq!(data.get_container_count(), "1 of 1 selected");
    let cache = volumes.iter().position(|v| v.name == "cache").unwrap();
    data.invoke_toggle_volume(i32::try_from(cache).unwrap(), true);
    assert_eq!(data.get_volume_count(), "3 of 3 selected");
    data.invoke_toggle_credentials(false);
    assert!(!data.get_switch_credentials());
    data.invoke_toggle_credentials(true);
    check(
        &render(&window),
        "migration-review-containers",
        snapshots.as_deref(),
    );

    data.invoke_start();
    let updates = service.until(|u| matches!(u, MigrationUpdate::Running(_)));
    pump(&app, &wizard, updates);
    assert_eq!(data.get_step(), MigrationStep::Running);
    assert_eq!(data.get_progress().row_count(), 5);
    check(&render(&window), "migration-running", snapshots.as_deref());

    pump(&app, &wizard, service.until(finished));
    assert_eq!(data.get_step(), MigrationStep::Finished);
    let summary = data.get_summary();
    assert_eq!(
        (summary.title.as_str(), summary.tone),
        ("Migration complete", StatusTone::Success),
    );
    assert!(!data.get_can_retry() && !data.get_offer());
    let states: Vec<String> = data
        .get_progress()
        .iter()
        .map(|r| r.state.to_string())
        .collect();
    assert_eq!(states, ["Copied", "Copied", "Copied", "Copied", "Created"]);
    assert!(
        data.get_settings()
            .iter()
            .any(|s| s.key == "credsStore" && s.outcome == "Set"),
    );
    assert_eq!(machine.docker_config()["credsStore"], "wincred");
    assert!(
        data.get_settings()
            .iter()
            .any(|s| s.key == "docker.daemon.registry-mirrors" && s.outcome == "Set"),
    );
    let daemon = serde_json::Map::from(config.0.lock().unwrap().docker.daemon.clone());
    assert!(daemon.contains_key("registry-mirrors"));
    let notes = data.get_notes();
    assert!(notes.iter().any(|n| n.title == "Registry logins"));
    assert!(notes.iter().any(|n| n.title == "Compose project shop"));
    let context = notes
        .iter()
        .find(|n| n.action == MigrationNoteAction::UseContext)
        .unwrap();
    assert!(context.text.contains("`default`"));
    check(&render(&window), "migration-finished", snapshots.as_deref());

    data.invoke_note_action(MigrationNoteAction::UseContext);
    pump(&app, &wizard, vec![service.next()]);
    assert!(
        data.get_notes()
            .iter()
            .all(|n| n.action == MigrationNoteAction::None),
    );
    assert_eq!(machine.docker_config()["currentContext"], "wisp");
    let copied: Vec<String> = target.with(|s| s.volumes.iter().map(|v| v.name.clone()).collect());
    assert!(copied.contains(&"pgdata".to_owned()) && copied.contains(&ANONYMOUS.to_owned()));
    assert!(
        copied.contains(&"cache".to_owned()),
        "the in-use volume web keeps data in was ticked with it",
    );

    pump(
        &app,
        &wizard,
        vec![MigrationUpdate::Unavailable(Box::new(Unavailable::Wisp {
            error: wisp_migrate::MigrateError::InvalidHost {
                host: "npipe:////./pipe/wisp-test".to_owned(),
                reason: "test",
            },
        }))],
    );
    assert_eq!(data.get_block(), MigrationBlock::Wisp);
    check(
        &render(&window),
        "migration-unavailable",
        snapshots.as_deref(),
    );

    drop(app);
    drop(service);
}
