//! The wizard's view model against fake Docker Desktop and Wisp engines (GH-57): what the plan
//! offers, a failed run, and a retry that resumes from the state file.

#![allow(clippy::unwrap_used)]

mod migration_common;

use migration_common::{
    ANONYMOUS, FakeConfig, Machine, Service, desktop, finished, planned, runtime,
    support::{EngineState, FakeContainer, FakeEngine, FakeFile, FakeImage, FakeMount, FakeVolume},
    wisp,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::atomic::Ordering,
    time::Duration,
};

use wisp_gui::{
    services::migration::{
        Choices, Finish, MigrationCommand, MigrationOptions, MigrationUpdate, Review, RunError,
        Unavailable,
    },
    state::migration::{
        text,
        wizard::{Phase, Wizard},
    },
    ui::{MigrationBlock, StatusTone},
};
use wisp_migrate::run::{ItemKind, Outcome};

fn review(service: &Service, fresh: bool) -> Box<Review> {
    service.send(MigrationCommand::Detect { fresh });
    match service.until(planned).pop().unwrap() {
        MigrationUpdate::Planned(review) => review,
        other => panic!("expected a plan, got {other:?}"),
    }
}

/// Feeds a run's updates into the wizard, as the window does, and returns the last.
fn run(service: &Service, wizard: &mut Wizard) -> MigrationUpdate {
    let mut updates = service.until(finished);
    let last = updates.pop().unwrap();
    for update in updates {
        match update {
            MigrationUpdate::Running(work) => wizard.running(work),
            MigrationUpdate::Progress(progress) => {
                wizard.progress(progress);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    last
}

fn index(items: &[wisp_gui::state::migration::wizard::ReviewItem], name: &str) -> usize {
    items.iter().position(|item| item.name == name).unwrap()
}

#[test]
fn the_plan_offers_what_can_move_and_says_why_the_rest_stays() {
    let rt = runtime();
    let source = rt.block_on(FakeEngine::start(desktop()));
    let target = rt.block_on(FakeEngine::start(wisp()));
    let machine = Machine::new();
    let service = Service::start(
        machine.options(&source.host, &target.host),
        FakeConfig::default(),
    );
    service.send(MigrationCommand::Probe);
    assert!(matches!(service.next(), MigrationUpdate::Offer(true)));

    let review = review(&service, false);
    let mut wizard = Wizard::default();
    wizard.planned(&review);

    let images: Vec<_> = wizard
        .images
        .iter()
        .map(|i| (i.name.as_str(), i.selectable, i.selected))
        .collect();
    assert_eq!(
        images,
        [
            ("222222222222", true, false),
            ("alpine:3.21", true, true),
            ("docker/desktop-kubernetes:v1", false, false),
        ],
    );
    assert!(wizard.images[0].reason.starts_with("Untagged"));
    assert_eq!(wizard.images[2].reason, "Belongs to Docker Desktop itself.");
    let volumes: Vec<_> = wizard
        .volumes
        .iter()
        .map(|v| (v.name.as_str(), v.selectable, v.selected))
        .collect();
    assert_eq!(
        volumes,
        [
            (ANONYMOUS, true, false),
            ("cache", true, false),
            ("pgdata", true, true),
        ],
    );
    let cache = &wizard.volumes[1];
    assert!(
        cache.reason.contains("running container web"),
        "{}",
        cache.reason,
    );
    assert_eq!(cache.tone, StatusTone::Warning);

    assert!(wizard.settings_work && wizard.apply_settings);
    let settings = text::settings(review.settings.as_ref().unwrap());
    assert!(
        settings
            .iter()
            .any(|s| s.key == "registry-mirrors" && s.outcome == "Copied"),
    );
    let notes = text::notes(&review.notes, false);
    let titles: Vec<_> = notes.iter().map(|n| n.title.to_string()).collect();
    assert_eq!(titles, ["Compose project shop"]);
    assert!(notes[0].command.contains("docker compose -p shop"));
    let containers: Vec<_> = wizard
        .containers
        .iter()
        .map(|c| (c.name.as_str(), c.selectable, c.selected))
        .collect();
    assert_eq!(containers, [("web", true, false)], "opt-in");
    assert!(
        wizard.containers[0]
            .reason
            .starts_with("It keeps data in volume cache, which running container web uses."),
        "{}",
        wizard.containers[0].reason,
    );
    assert!(wizard.credentials && wizard.switch_credentials);
    let found = text::found(&review.plan, review.installation.as_ref());
    assert!(found.iter().any(|row| row.key == "Data disk"));

    assert!(wizard.can_start());
    assert_eq!(wizard.space().needed_bytes, 8_000_000);
    assert_eq!(wizard.volumes[2].detail, "Size unknown");
    assert_eq!(wizard.count(ItemKind::Image), "1 of 3 selected");
    assert!(wizard.toggle(ItemKind::Image, 2, true).is_none());
    wizard.toggle(ItemKind::Volume, 0, true).unwrap();
    wizard.toggle(ItemKind::Image, 1, false).unwrap();
    assert!(wizard.choices().containers.is_empty());
    wizard.toggle(ItemKind::Container, 0, true).unwrap();
    assert_eq!(wizard.count(ItemKind::Container), "1 of 1 selected");
    let choices = wizard.choices();
    assert_eq!(
        choices
            .containers
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["web"],
    );
    assert!(choices.credentials);
    assert!(choices.images.is_empty());
    assert_eq!(
        choices
            .volumes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [ANONYMOUS, "pgdata"],
    );
    assert!(choices.settings);
}

#[test]
fn a_failed_run_offers_retry_and_the_retry_resumes() {
    let rt = runtime();
    let mut broken = desktop();
    broken.containers.clear();
    let source = rt.block_on(FakeEngine::start(broken));
    let mut target_state = wisp();
    target_state.load_adds_nothing = true;
    let target = rt.block_on(FakeEngine::start(target_state));
    let machine = Machine::new();
    let config = FakeConfig::default();
    let service = Service::start(machine.options(&source.host, &target.host), config.clone());
    let source_before = source.with(|s| s.lists());

    let mut wizard = Wizard::default();
    wizard.planned(&review(&service, false));
    service.send(MigrationCommand::Start(wizard.choices()));
    let MigrationUpdate::Finished(finish) = run(&service, &mut wizard) else {
        panic!("the run did not finish");
    };
    assert_eq!(finish.report.failed(), 1, "{:#?}", finish.report);
    let summary = text::finished(&finish);
    assert_eq!(summary.title, "1 item failed");
    assert_eq!(summary.tone, StatusTone::Danger);
    let rows: Vec<_> = wizard
        .progress
        .iter()
        .map(|item| (item.name.as_str(), item.row().state.to_string()))
        .collect();
    assert_eq!(
        rows,
        [
            ("alpine:3.21", "Failed".to_owned()),
            ("cache", "Copied".to_owned()),
            ("pgdata", "Copied".to_owned()),
        ],
    );
    assert!(wizard.progress[0].failed());
    let daemon = serde_json::Map::from(config.0.lock().unwrap().docker.daemon.clone());
    assert!(daemon.contains_key("registry-mirrors"));
    assert_eq!(machine.docker_config()["credsStore"], "wincred");

    target.with(|s| s.load_adds_nothing = false);
    service.send(MigrationCommand::Retry);
    let MigrationUpdate::Finished(finish) = run(&service, &mut wizard) else {
        panic!("the retry did not finish");
    };
    assert_eq!(finish.report.failed(), 0, "{:#?}", finish.report);
    assert_eq!(wizard.progress.len(), 1, "the volumes are not copied twice");
    assert!(matches!(
        wizard.progress[0].phase,
        Phase::Finished(Outcome::Copied { .. }),
    ));
    assert_eq!(text::finished(&finish).title, "Migration complete");
    assert_eq!(source.with(|s| s.lists()), source_before);

    let again = review(&service, false);
    wizard.planned(&again);
    let pgdata = &wizard.volumes[index(&wizard.volumes, "pgdata")];
    assert_eq!(
        (pgdata.selectable, pgdata.reason.as_str()),
        (false, "Already migrated."),
    );
    let alpine = &wizard.images[index(&wizard.images, "alpine:3.21")];
    assert_eq!(alpine.reason, "Already on Wisp.");
    service.send(MigrationCommand::Probe);
    assert!(matches!(service.next(), MigrationUpdate::Offer(false)));
}

#[test]
fn a_stopped_docker_desktop_is_reported_with_what_is_on_disk() {
    let rt = runtime();
    let target = rt.block_on(FakeEngine::start(wisp()));
    let machine = Machine::new();
    let closed: wisp_migrate::Host = "tcp://127.0.0.1:9".parse().unwrap();
    let service = Service::start(
        machine.options(&closed, &target.host),
        FakeConfig::default(),
    );
    service.send(MigrationCommand::Detect { fresh: false });
    let MigrationUpdate::Unavailable(unavailable) = service.until(planned).pop().unwrap() else {
        panic!("expected Docker Desktop to be unavailable");
    };
    assert!(matches!(
        &*unavailable,
        Unavailable::Desktop {
            installation: Some(_),
            ..
        },
    ));
    let (block, summary) = text::blocked(&unavailable);
    assert_eq!(block, MigrationBlock::Desktop);
    assert!(
        summary
            .detail
            .starts_with("Start Docker Desktop without updating it"),
    );
    let found = text::found_without_engine(&unavailable);
    assert_eq!(found[0].key, "Data disk");
}

#[test]
fn ticked_containers_are_created_stopped_and_logins_switch_to_wincred() {
    let rt = runtime();
    let source = rt.block_on(FakeEngine::start(desktop()));
    let target = rt.block_on(FakeEngine::start(wisp()));
    let machine = Machine::new();
    let service = Service::start(
        machine.options(&source.host, &target.host),
        FakeConfig::default(),
    );
    let source_before = source.with(|s| s.lists());

    let mut wizard = Wizard::default();
    wizard.planned(&review(&service, false));
    wizard.toggle(ItemKind::Container, 0, true).unwrap();
    wizard.toggle(ItemKind::Volume, 1, true).unwrap();
    service.send(MigrationCommand::Start(wizard.choices()));
    let MigrationUpdate::Finished(finish) = run(&service, &mut wizard) else {
        panic!("the run did not finish");
    };

    assert_eq!(finish.report.failed(), 0, "{:#?}", finish.report);
    let web = wizard.progress.last().unwrap().row();
    assert_eq!(
        (web.kind.as_str(), web.name.as_str(), web.state.as_str()),
        ("Container", "web", "Created"),
    );
    assert!(
        text::finished(&finish)
            .detail
            .contains("created 1 container, stopped"),
    );
    let created = target.with(|s| s.containers.iter().find(|c| c.name == "web").cloned());
    assert!(!created.unwrap().running, "the copy is never started");
    assert_eq!(source.with(|s| s.lists()), source_before);

    let config = machine.docker_config();
    assert_eq!(config["credsStore"], "wincred");
    assert_eq!(config["auths"], serde_json::json!({"ghcr.io": {}}));
    assert_eq!(config["currentContext"], "default");
    let files = machine.docker_config_files();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(
        files[1].starts_with("config.json.wisp-backup-"),
        "{files:?}",
    );
    let setting = finish
        .credentials
        .as_ref()
        .and_then(text::credentials_result)
        .unwrap();
    assert_eq!(setting.outcome, "Set");
    let notes = text::notes(&finish.notes, true);
    let logins = notes.iter().find(|n| n.title == "Registry logins").unwrap();
    assert!(
        logins.text.contains("wincred") && logins.text.contains("ghcr.io"),
        "{}",
        logins.text,
    );
    assert!(
        notes
            .iter()
            .any(|n| n.title == "Containers" && n.text.contains("not started")),
    );
}

#[test]
fn a_source_that_stops_sending_fails_the_item_and_retry_resumes() {
    let rt = runtime();
    let mut stalled = desktop();
    stalled.containers.clear();
    stalled.stall = vec!["/images/get".to_owned()];
    let source = rt.block_on(FakeEngine::start(stalled));
    let target = rt.block_on(FakeEngine::start(wisp()));
    let machine = Machine::new();
    let mut options = machine.options(&source.host, &target.host);
    options.stall_timeout = Duration::from_millis(300);
    let service = Service::start(options, FakeConfig::default());

    let mut wizard = Wizard::default();
    wizard.planned(&review(&service, false));
    service.send(MigrationCommand::Start(wizard.choices()));
    let MigrationUpdate::Finished(finish) = run(&service, &mut wizard) else {
        panic!("the run did not finish");
    };
    assert_eq!(finish.report.failed(), 1, "{:#?}", finish.report);
    let alpine = wizard.progress[0].row();
    assert_eq!(alpine.state, "Failed");
    assert!(alpine.detail.contains("sent nothing"), "{}", alpine.detail);

    source.with(|s| s.stall.clear());
    service.send(MigrationCommand::Retry);
    let MigrationUpdate::Finished(finish) = run(&service, &mut wizard) else {
        panic!("the retry did not finish");
    };
    assert_eq!(finish.report.failed(), 0, "{:#?}", finish.report);
    assert_eq!(wizard.progress.len(), 1, "only the failed image runs again");
}

const GIB: u64 = 1 << 30;

fn on_drive_d(path: &Path) -> bool {
    path.components().any(|part| part.as_os_str() == "drive-d")
}

fn small_d(path: &Path) -> Option<u64> {
    Some(if on_drive_d(path) { GIB } else { 10 * GIB })
}

fn large_d(path: &Path) -> Option<u64> {
    Some(if on_drive_d(path) { 10 * GIB } else { GIB })
}

/// Wisp's home on drive C, its disk moved to drive D with `wisp disk move`.
fn moved_disk(
    machine: &Machine,
    source: &FakeEngine,
    target: &FakeEngine,
    free_bytes: fn(&Path) -> Option<u64>,
) -> MigrationOptions {
    let mut options = machine.options(&source.host, &target.host);
    let disk = machine.dir.path().join("drive-d").join("wisp-disk");
    let state = options.paths.state_dir();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join(format!("{}.location", options.distro)),
        disk.to_str().unwrap(),
    )
    .unwrap();
    options.free_bytes = free_bytes;
    options
}

/// GH-187: the review and the run check the drive of Wisp's disk, not of its data folder.
#[test]
fn the_space_check_follows_the_moved_disk() {
    let rt = runtime();
    let mut desktop = EngineState::new("DESKTOP");
    desktop.images = vec![FakeImage::new('1', &["big:1"], 2 * GIB as i64)];
    let source = rt.block_on(FakeEngine::start(desktop));
    let target = rt.block_on(FakeEngine::start(wisp()));
    let machine = Machine::new();
    let config = FakeConfig::default();

    let service = Service::start(
        moved_disk(&machine, &source, &target, small_d),
        config.clone(),
    );
    let planned = review(&service, false);
    assert_eq!(planned.free_bytes, Some(GIB));
    let mut wizard = Wizard::default();
    wizard.planned(&planned);
    assert_eq!(wizard.space().needed_bytes, 2 * GIB);
    assert!(!wizard.can_start());
    assert_eq!(wizard.space_summary().title, "Not enough disk space");
    service.send(MigrationCommand::Start(wizard.choices()));
    match service.until(finished).pop().unwrap() {
        MigrationUpdate::Failed(RunError::NoSpace { needed }) => assert_eq!(needed, 2 * GIB),
        other => panic!("expected the run to stop for space, got {other:?}"),
    }
    assert!(
        target.with(|s| s.writes().is_empty()),
        "nothing was written",
    );
    assert_eq!(machine.docker_config()["credsStore"], "desktop");
    drop(service);

    let service = Service::start(moved_disk(&machine, &source, &target, large_d), config);
    let planned = review(&service, false);
    assert_eq!(planned.free_bytes, Some(10 * GIB));
    let mut wizard = Wizard::default();
    wizard.planned(&planned);
    assert!(wizard.can_start());
    service.send(MigrationCommand::Start(wizard.choices()));
    let MigrationUpdate::Finished(finish) = run(&service, &mut wizard) else {
        panic!("the run did not finish");
    };
    assert_eq!(finish.report.failed(), 0, "{:#?}", finish.report);
    assert!(target.with(|s| s.image("big:1").is_some()));
}

fn solo() -> FakeContainer {
    FakeContainer {
        id: "c3".repeat(32),
        name: "solo".to_owned(),
        image: "alpine:3.21".to_owned(),
        labels: BTreeMap::new(),
        mounts: Vec::new(),
        running: false,
        spec: serde_json::json!({}),
    }
}

fn finish(service: &Service, wizard: &mut Wizard) -> Box<Finish> {
    match run(service, wizard) {
        MigrationUpdate::Finished(finish) => finish,
        other => panic!("the run did not finish: {other:?}"),
    }
}

/// GH-188: a settings or login switch that failed, or an item Wisp did not take, is not
/// reported as a complete migration, and retry does not copy finished items again.
#[test]
fn a_failed_setting_or_skipped_item_is_not_reported_as_complete() {
    let rt = runtime();
    let mut desktop = desktop();
    desktop.containers = vec![solo()];
    let source = rt.block_on(FakeEngine::start(desktop));
    let target = rt.block_on(FakeEngine::start(wisp()));
    let machine = Machine::new();
    let config = FakeConfig::default();
    config.1.store(true, Ordering::Relaxed);
    let service = Service::start(machine.options(&source.host, &target.host), config.clone());
    let mut wizard = Wizard::default();
    wizard.planned(&review(&service, false));

    service.send(MigrationCommand::Start(Choices {
        volumes: BTreeSet::from(["pgdata".to_owned()]),
        settings: true,
        ..Choices::default()
    }));
    let first = finish(&service, &mut wizard);
    assert_eq!(first.report.failed(), 0, "{:#?}", first.report);
    assert!(first.settings_failed() && first.incomplete());
    let summary = text::finished(&first);
    assert_eq!(
        (summary.title.as_str(), summary.tone),
        ("Settings were not applied", StatusTone::Danger),
    );
    assert!(
        summary.detail.contains("1 volume") && summary.detail.contains("Retry"),
        "{}",
        summary.detail,
    );
    let writes = |target: &FakeEngine| {
        target.with(|s| {
            s.requests
                .iter()
                .filter(|r| r.starts_with("PUT /containers/"))
                .count()
        })
    };
    let copies = writes(&target);
    assert_eq!(copies, 1);

    config.1.store(false, Ordering::Relaxed);
    service.send(MigrationCommand::Retry);
    let retry = finish(&service, &mut wizard);
    assert!(retry.report.items.is_empty(), "{:#?}", retry.report);
    assert_eq!(writes(&target), copies, "pgdata is not copied again");
    assert!(!retry.incomplete());
    assert_eq!(text::finished(&retry).title, "Migration complete");
    let daemon = serde_json::Map::from(config.0.lock().unwrap().docker.daemon.clone());
    assert!(daemon.contains_key("registry-mirrors"));

    std::fs::write(machine.dir.path().join("docker-config/config.json"), "{").unwrap();
    service.send(MigrationCommand::Start(Choices {
        credentials: true,
        ..Choices::default()
    }));
    let logins = finish(&service, &mut wizard);
    assert!(logins.credentials_failed() && logins.incomplete());
    let summary = text::finished(&logins);
    assert_eq!(
        (summary.title.as_str(), summary.tone),
        ("Logins were not switched", StatusTone::Danger),
    );
    assert!(
        summary.detail.starts_with("Nothing was copied."),
        "{}",
        summary.detail,
    );

    service.send(MigrationCommand::Start(Choices {
        containers: BTreeSet::from(["solo".to_owned()]),
        ..Choices::default()
    }));
    let skipped = finish(&service, &mut wizard);
    assert_eq!(skipped.report.failed(), 0, "{:#?}", skipped.report);
    assert_eq!(skipped.report.skipped(), 1, "{:#?}", skipped.report);
    assert!(skipped.incomplete());
    let summary = text::finished(&skipped);
    assert_eq!(
        (summary.title.as_str(), summary.tone),
        ("1 item skipped", StatusTone::Warning),
    );
    let row = wizard.progress[0].row();
    assert_eq!(
        (row.name.as_str(), row.state.as_str(), row.tone),
        ("solo", "Skipped", StatusTone::Warning),
    );
    assert!(row.detail.contains("alpine:3.21"), "{}", row.detail);
}

const DB_PATH: &str = "/var/lib/db";

/// Docker Desktop with a db container whose 2 GiB anonymous volume holds its data; the image
/// is on Wisp already.
fn db_engines(running: bool) -> (EngineState, EngineState) {
    let image = FakeImage::new('4', &["db:1"], 1000).with_volumes(&[DB_PATH]);
    let mut volume = FakeVolume::new(ANONYMOUS, "2026-11-02T00:00:00Z")
        .with_file("data.bin", FakeFile::file(0o600, 999, b"db"));
    volume
        .labels
        .insert("com.docker.volume.anonymous".to_owned(), String::new());
    let mut desktop = EngineState::new("DESKTOP");
    desktop.images = vec![image.clone()];
    desktop.volumes = vec![volume];
    desktop.volume_sizes = BTreeMap::from([(ANONYMOUS.to_owned(), 2 * GIB)]);
    desktop.containers = vec![FakeContainer {
        id: "c4".repeat(32),
        name: "db".to_owned(),
        image: "db:1".to_owned(),
        labels: BTreeMap::new(),
        mounts: vec![FakeMount {
            volume: ANONYMOUS.to_owned(),
            target: DB_PATH.to_owned(),
            read_only: false,
            named: false,
        }],
        running,
        spec: serde_json::json!({"Image": "db:1", "Volumes": {DB_PATH: {}}}),
    }];
    let mut wisp = wisp();
    wisp.images = vec![image];
    (desktop, wisp)
}

/// GH-186: a volume in use is copied only when ticked itself, and the review counts the
/// volumes ticked containers pull in.
#[test]
fn a_volume_in_use_needs_its_own_tick_and_pulled_in_volumes_count() {
    let rt = runtime();
    for (running, tick_volume) in [(true, false), (false, false), (true, true)] {
        let (desktop, wisp) = db_engines(running);
        let source = rt.block_on(FakeEngine::start(desktop));
        let target = rt.block_on(FakeEngine::start(wisp));
        let machine = Machine::new();
        let service = Service::start(
            machine.options(&source.host, &target.host),
            FakeConfig::default(),
        );
        let mut wizard = Wizard::default();
        wizard.planned(&review(&service, false));
        wizard.apply_settings = false;
        wizard.switch_credentials = false;
        let db = index(&wizard.containers, "db");
        wizard.toggle(ItemKind::Container, db, true).unwrap();
        let volume = index(&wizard.volumes, ANONYMOUS);
        if tick_volume {
            wizard.toggle(ItemKind::Volume, volume, true).unwrap();
        }
        let copied = !running || tick_volume;
        let case = format!("running {running}, volume ticked {tick_volume}");
        assert_eq!(
            wizard.space().needed_bytes,
            if copied { 2 * GIB } else { 0 },
            "{case}",
        );
        if !running {
            assert_eq!(
                wizard.count(ItemKind::Volume),
                "0 of 1 selected, 1 more with its container",
            );
        }

        service.send(MigrationCommand::Start(wizard.choices()));
        let finish = finish(&service, &mut wizard);
        assert_eq!(finish.report.failed(), 0, "{case}: {:#?}", finish.report);
        let rows: Vec<(ItemKind, String, String)> = wizard
            .progress
            .iter()
            .map(|item| (item.kind, item.name.clone(), item.row().state.to_string()))
            .collect();
        assert_eq!(
            target.with(|s| s.volume(ANONYMOUS).is_some()),
            copied,
            "{case}: {rows:?}",
        );
        assert_eq!(
            target.with(|s| s.containers.iter().any(|c| c.name == "db")),
            copied,
            "{case}",
        );
        if copied {
            assert_eq!(
                rows,
                [
                    (ItemKind::Volume, ANONYMOUS.to_owned(), "Copied".to_owned()),
                    (ItemKind::Container, "db".to_owned(), "Created".to_owned()),
                ],
                "{case}",
            );
            assert!(!finish.incomplete(), "{case}");
        } else {
            assert_eq!(
                rows,
                [(ItemKind::Container, "db".to_owned(), "Skipped".to_owned())],
                "{case}",
            );
            assert!(
                wizard.progress[0]
                    .row()
                    .detail
                    .contains("running container db"),
                "{case}",
            );
            assert_eq!(text::finished(&finish).title, "1 item skipped");
        }
    }
}
