//! The wizard's view model against fake Docker Desktop and Wisp engines (GH-57): what the plan
//! offers, a failed run, and a retry that resumes from the state file.

#![allow(clippy::unwrap_used)]

mod migration_common;

use migration_common::{
    ANONYMOUS, FakeConfig, Machine, Service, desktop, finished, planned, runtime,
    support::FakeEngine, wisp,
};
use std::time::Duration;

use wisp_gui::{
    services::migration::{MigrationCommand, MigrationUpdate, Review, Unavailable},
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
