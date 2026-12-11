#![allow(clippy::unwrap_used)]

//! GH-53 against a real wispd: the Settings page saves through `set_config`, and config.toml
//! changes. Run a wispd with a temporary `WISP_HOME` first, then
//! `WISP_GUI_LIVE_ENDPOINT=<name> WISP_HOME=<dir> cargo test -p wisp-gui --test settings_live -- --ignored`.

mod common;

use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use common::{Recorded, headless, start};
use slint::ComponentHandle;
use tokio::sync::mpsc::unbounded_channel;
use wisp_core::{Config, EngineState, Paths};
use wisp_gui::{
    services::{Command, IpcOptions, SettingsUpdate, Sink, Update, docker::Request, ipc},
    state::store,
    ui::{SettingKey, SettingsData},
};
use wisp_ipc::Endpoint;

const WAIT: Duration = Duration::from_secs(20);

fn wait_for(updates: &mpsc::Receiver<Update>, mut wanted: impl FnMut(&Update) -> bool) -> Update {
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let update = updates.recv_timeout(left).unwrap();
        if wanted(&update) {
            return update;
        }
    }
}

#[test]
#[ignore = "needs a running wispd; see the module docs"]
fn settings_saved_in_the_page_reach_config_toml() {
    let endpoint = std::env::var("WISP_GUI_LIVE_ENDPOINT").unwrap();
    let config_file = Paths::from_env().unwrap().config_file();
    let _window = headless(1180, 760);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);

    let (sender, updates) = mpsc::channel();
    let sink: Sink = Arc::new(move |update| {
        let _ = sender.send(update);
    });
    let (commands, receiver) = unbounded_channel();
    let options = IpcOptions {
        endpoint: Endpoint::named(&endpoint).unwrap(),
        launcher: None,
        config_file: config_file.clone(),
        retry_interval: Duration::from_secs(1),
    };
    let service = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(ipc::run(options, receiver, sink));
    });

    let Update::Config(remote) = wait_for(&updates, |u| matches!(u, Update::Config(_))) else {
        unreachable!();
    };
    store::apply(&app, &context, Update::Config(remote.clone()));
    start(&app, &context, EngineState::NotInstalled);

    let data = app.global::<SettingsData>();
    data.invoke_edited(SettingKey::IdleTimeout, "15m".into());
    data.invoke_edited(SettingKey::Cpus, "1.5".into());
    data.invoke_chosen(SettingKey::Reclaim, 2);
    data.invoke_daemon_added();
    data.invoke_daemon_key_edited(0, "registry-mirrors".into());
    data.invoke_daemon_value_edited(0, r#"["https://mirror.gcr.io"]"#.into());
    data.invoke_edited(SettingKey::MemoryMax, "100MiB".into());
    assert!(!data.get_apply_state().can_apply, "rejected inline");
    data.invoke_edited(SettingKey::MemoryMax, "3GiB".into());
    data.invoke_apply();

    for request in recorded.take() {
        let Request::Settings(request) = request else {
            panic!("unexpected request {request:?}");
        };
        commands.send(Command::from(request)).unwrap();
    }
    let update = wait_for(&updates, |u| matches!(u, Update::Settings(_)));
    let Update::Settings(SettingsUpdate::Applied(saved)) = &update else {
        panic!("wispd did not save: {update:?}");
    };
    store::apply(&app, &context, update.clone());
    assert!(!data.get_apply_state().dirty);

    let on_disk = Config::load(&config_file).unwrap().config;
    assert_eq!(&on_disk, saved.as_ref());
    assert_eq!(on_disk.engine.idle_timeout, Duration::from_secs(900));
    assert_eq!(on_disk.resources.cpus, Some(1.5));
    assert_eq!(
        on_disk.resources.memory_max.map(|m| m.exact()),
        Some("3GiB".to_owned()),
    );
    println!(
        "config.toml after apply:\n{}",
        std::fs::read_to_string(&config_file).unwrap(),
    );

    drop(commands);
    service.join().unwrap();
}
