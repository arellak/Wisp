#![allow(clippy::unwrap_used)]

mod common;

use std::time::Duration;

use common::{Recorded, check, headless, render, snapshot_dir, start};
use slint::{ComponentHandle, Model};
use wisp_core::{EngineState, config::EngineTransport};
use wisp_gui::{
    services::{SettingsRequest, SettingsUpdate, Update, docker::Request},
    state::{about, store},
    ui::{AboutData, LegalDoc, Page, SettingKey, SettingsData},
};
use wisp_ipc::EngineVersions;

fn applied(recorded: &Recorded) -> wisp_core::Config {
    let mut sent = recorded.take();
    assert_eq!(sent.len(), 1, "{sent:?}");
    match sent.pop() {
        Some(Request::Settings(SettingsRequest::Apply(change))) => {
            assert!(!change.telemetry_changed());
            change.edited
        }
        other => panic!("expected an apply, got {other:?}"),
    }
}

fn version(app: &wisp_gui::ui::AppWindow, key: &str) -> String {
    app.global::<AboutData>()
        .get_versions()
        .iter()
        .find(|row| row.key == key)
        .map(|row| row.value.to_string())
        .unwrap()
}

#[test]
fn settings_and_about_pages_edit_apply_and_show_the_notices() {
    let window = headless(1180, 760);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    start(&app, &context, EngineState::Running);
    app.set_page(Page::Settings);
    let snapshots = snapshot_dir();
    let data = app.global::<SettingsData>();

    assert!(!data.get_apply_state().dirty);
    check(&render(&window), "settings-general", snapshots.as_deref());

    assert!(data.get_form().telemetry.on);
    data.invoke_toggled(SettingKey::Telemetry, false);
    assert_eq!(data.get_form().telemetry.note, "Applies at once");
    data.invoke_apply();
    let changes = recorded.take();
    let [Request::Settings(SettingsRequest::Apply(change))] = &changes[..] else {
        panic!("expected an explicit telemetry update, got {changes:?}");
    };
    assert!(change.telemetry_changed());
    assert!(!change.edited.general.telemetry);
    store::apply(
        &app,
        &context,
        Update::Settings(SettingsUpdate::Applied(Box::new(change.edited.clone()))),
    );
    assert!(!data.get_form().telemetry.on);

    app.set_settings_tab(1);
    data.invoke_edited(SettingKey::IdleTimeout, "10m".into());
    data.invoke_chosen(SettingKey::Transport, 2);
    let form = data.get_form();
    assert_eq!(form.idle_timeout.note, "Applies at once");
    assert_eq!(form.transport.note, "Needs an engine restart");
    assert!(form.transport.restart);
    let state = data.get_apply_state();
    assert!(state.dirty && state.can_apply);
    assert_eq!(state.summary, "2 unsaved changes");
    check(
        &render(&window),
        "settings-engine-dirty",
        snapshots.as_deref(),
    );

    app.set_settings_tab(2);
    data.invoke_edited(SettingKey::Cpus, "0.1".into());
    assert!(data.get_form().cpus.error.contains("at least 0.5"));
    assert_eq!(data.get_form().cpus.note, "");
    assert!(!data.get_apply_state().can_apply);
    check(
        &render(&window),
        "settings-resources-invalid",
        snapshots.as_deref(),
    );
    data.invoke_edited(SettingKey::Cpus, "".into());
    assert!(data.get_apply_state().can_apply);

    app.set_settings_tab(3);
    let owned = data.get_daemon_owned();
    assert!(
        owned
            .iter()
            .any(|row| row.key == "data-root" && !row.reason.is_empty()),
    );
    data.invoke_daemon_added();
    data.invoke_daemon_key_edited(0, "hosts".into());
    data.invoke_daemon_value_edited(0, r#"["tcp://0.0.0.0:2375"]"#.into());
    let entries = data.get_daemon_entries();
    assert_eq!(entries.row_count(), 1);
    assert!(entries.row_data(0).unwrap().error.contains("set by Wisp"));
    assert!(!data.get_apply_state().can_apply);
    check(
        &render(&window),
        "settings-docker-owned",
        snapshots.as_deref(),
    );
    data.invoke_daemon_key_edited(0, "registry-mirrors".into());
    data.invoke_daemon_value_edited(0, r#"["https://mirror.gcr.io"]"#.into());
    assert_eq!(entries.row_data(0).unwrap().error, "");
    assert!(data.get_daemon_preview().contains("mirror.gcr.io"));
    assert_eq!(data.get_daemon_note(), "Applies at once: registry-mirrors",);

    data.invoke_apply();
    assert!(data.get_apply_state().busy);
    let config = applied(&recorded);
    assert!(!config.general.telemetry);
    assert_eq!(config.engine.idle_timeout, Duration::from_secs(600));
    assert_eq!(config.engine.transport, EngineTransport::Stdio);
    assert_eq!(
        config.docker.daemon.registry_mirrors.as_deref(),
        Some(&["https://mirror.gcr.io".to_owned()][..]),
    );
    store::apply(
        &app,
        &context,
        Update::Settings(SettingsUpdate::Applied(Box::new(config))),
    );
    assert!(!data.get_apply_state().dirty);
    let restart = data.get_restart();
    assert!(restart.engine);
    assert!(restart.engine_text.contains("Transport"));
    check(&render(&window), "settings-restart", snapshots.as_deref());

    data.invoke_toggled(SettingKey::Notifications, false);
    data.invoke_apply();
    let live = applied(&recorded);
    assert!(!live.general.notifications);
    store::apply(
        &app,
        &context,
        Update::Settings(SettingsUpdate::Applied(Box::new(live))),
    );
    let restart = data.get_restart();
    assert!(restart.engine, "a live save keeps the pending restart");
    assert!(restart.engine_text.contains("Transport"));

    data.invoke_restart_engine();
    assert_eq!(
        recorded.take(),
        [Request::Settings(SettingsRequest::RestartEngine)],
    );
    start(&app, &context, EngineState::Stopped);
    assert!(!data.get_restart().engine);

    data.invoke_toggled(SettingKey::Tray, false);
    data.invoke_apply();
    assert!(!applied(&recorded).ui.tray);
    store::apply(
        &app,
        &context,
        Update::Settings(SettingsUpdate::Rejected(
            "config_invalid: refused".to_owned(),
        )),
    );
    let state = data.get_apply_state();
    assert_eq!(state.error, "config_invalid: refused");
    assert!(state.dirty && state.can_apply && !state.busy);
    data.invoke_discard();
    assert!(!data.get_apply_state().dirty);

    data.invoke_reset_defaults();
    let defaults = applied(&recorded);
    assert!(!defaults.general.telemetry);
    assert_eq!(defaults.engine.transport, EngineTransport::Auto);
    store::apply(
        &app,
        &context,
        Update::Settings(SettingsUpdate::Applied(Box::new(defaults))),
    );
    assert!(!data.get_apply_state().busy);

    start(&app, &context, EngineState::Running);
    store::apply(
        &app,
        &context,
        Update::EngineVersions(Some(EngineVersions {
            agent: "0.1.0".to_owned(),
            dockerd: Some("29.10.2".to_owned()),
            containerd: Some("v2.2.1".to_owned()),
            transport: None,
        })),
    );
    app.set_settings_tab(4);
    let legal = app.global::<AboutData>().get_legal();
    assert_eq!(legal.license, "Wisp, licensed under GPL-3.0-or-later.");
    assert_eq!(
        format!("{} ({})", legal.attribution, legal.attribution_url),
        "Based on Wisp by arellak (https://github.com/arellak/Wisp)",
    );
    assert!(
        app.global::<AboutData>()
            .invoke_document(LegalDoc::Notice)
            .contains("section 7(b)"),
    );
    assert_eq!(version(&app, about::DAEMON), "0.1.0");
    assert_eq!(version(&app, about::DOCKERD), "29.10.2");
    assert_eq!(version(&app, about::CONTAINERD), "v2.2.1");
    assert_eq!(version(&app, about::APP), wisp_core::VERSION);
    check(&render(&window), "about", snapshots.as_deref());
}

#[test]
fn the_firewall_backend_choice_saves_the_override_and_offers_the_restart() {
    use wisp_agent_proto::daemon::FirewallBackend;

    let window = headless(1180, 1600);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    start(&app, &context, EngineState::Running);
    app.set_page(Page::Settings);
    app.set_settings_tab(3);
    let snapshots = snapshot_dir();
    let data = app.global::<SettingsData>();

    let mut hand_set = wisp_core::Config::default();
    hand_set.docker.daemon.firewall_backend = Some(FirewallBackend::Nftables);
    store::apply(&app, &context, Update::Config(Box::new(hand_set)));
    assert_eq!(data.get_form().firewall_backend.choice, 1);
    let entries = data.get_daemon_entries();
    assert_eq!(entries.row_data(0).unwrap().key, "firewall-backend");

    data.invoke_chosen(SettingKey::FirewallBackend, 0);
    assert_eq!(data.get_form().firewall_backend.choice, 0);
    assert_eq!(entries.row_count(), 0);
    data.invoke_apply();
    let config = applied(&recorded);
    assert_eq!(config.docker.daemon.firewall_backend, None);
    store::apply(
        &app,
        &context,
        Update::Settings(SettingsUpdate::Applied(Box::new(config))),
    );
    start(&app, &context, EngineState::Stopped);
    start(&app, &context, EngineState::Running);

    data.set_firewall_details(true);
    data.invoke_chosen(SettingKey::FirewallBackend, 1);
    let form = data.get_form();
    assert_eq!(form.firewall_backend.choice, 1);
    assert_eq!(form.firewall_backend.note, "Needs an engine restart");
    assert!(form.firewall_backend.restart);
    assert!(
        data.get_daemon_preview()
            .contains(r#""firewall-backend": "nftables""#),
    );
    assert_eq!(data.get_daemon_note(), "");
    assert_eq!(
        data.get_apply_state().detail,
        "Needs an engine restart: Firewall backend",
    );
    check(
        &render(&window),
        "settings-firewall-nftables",
        snapshots.as_deref(),
    );

    data.invoke_apply();
    let config = applied(&recorded);
    assert_eq!(
        config.docker.daemon.firewall_backend,
        Some(FirewallBackend::Nftables),
    );
    store::apply(
        &app,
        &context,
        Update::Settings(SettingsUpdate::Applied(Box::new(config))),
    );
    let restart = data.get_restart();
    assert!(restart.engine);
    assert!(restart.engine_text.contains("Firewall backend"));
    data.invoke_restart_engine();
    assert_eq!(
        recorded.take(),
        [Request::Settings(SettingsRequest::RestartEngine)],
    );
}
