//! GH-95 against fake engines: the source stays byte-identical, and the target keeps what the
//! user made there unless `--overwrite` says otherwise.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::BTreeSet;

use serde_json::json;
use std::time::{Duration, Instant};
use support::{EngineState, FakeContainer, FakeEngine, FakeFile, FakeImage, FakeVolume};

use wisp_migrate::{
    Migration, MigrationState, Plan, Report, Selection, StateFile,
    containers::ContainerSkip,
    plan::{ContainerAction, ImageAction, ImageSkip, PlanWarning, Scope, VolumeAction, VolumeSkip},
    run::{Outcome, SkipReason},
    stall::STALL_TIMEOUT,
    state::ItemStatus,
};

fn source_state() -> EngineState {
    EngineState::new("SOURCE")
}

fn target_state() -> EngineState {
    let mut state = EngineState::new("WISP");
    state.operating_system = "Alpine Linux v3.21".to_owned();
    state
}

fn pgdata() -> FakeVolume {
    FakeVolume::new("pgdata", "2026-11-01T00:00:00Z")
        .with_file("", FakeFile::dir(0o700, 999))
        .with_file("PG_VERSION", FakeFile::file(0o600, 999, b"16\n"))
        .with_file("base", FakeFile::dir(0o700, 999))
        .with_file("base/1", FakeFile::file(0o600, 999, &[7; 3000]))
}

fn volumes_only() -> Selection {
    Selection {
        images: Scope::Nothing,
        ..Selection::default()
    }
}

struct Run {
    _dir: tempfile::TempDir,
    state_file: StateFile,
    stall_timeout: Duration,
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state_file = StateFile::in_data_dir(dir.path());
        Self {
            _dir: dir,
            state_file,
            stall_timeout: STALL_TIMEOUT,
        }
    }

    async fn plan(&self, source: &FakeEngine, target: &FakeEngine, selection: &Selection) -> Plan {
        let source_inventory = source.engine().inventory().await.unwrap();
        let target_inventory = target.engine().inventory().await.unwrap();
        let state = self
            .state_file
            .open(&source_inventory.info.id, &target_inventory.info.id, false)
            .unwrap();
        Plan::compute(&source_inventory, &target_inventory, &state, selection).unwrap()
    }

    async fn execute(&self, source: &FakeEngine, target: &FakeEngine, plan: &Plan) -> Report {
        let (source, target) = (source.engine(), target.engine());
        let state = self
            .state_file
            .open(&plan.source.id, &plan.target.id, false)
            .unwrap();
        let mut migration = Migration {
            source: &source,
            target: &target,
            state_file: &self.state_file,
            state,
            run_id: "test".to_owned(),
            stall_timeout: self.stall_timeout,
        };
        migration.execute(plan, &|_| {}).await.unwrap()
    }

    fn state(&self) -> MigrationState {
        self.state_file.load().unwrap().unwrap()
    }
}

fn outcomes(report: &Report) -> Vec<(String, Outcome)> {
    report
        .items
        .iter()
        .map(|item| (item.name.clone(), item.outcome.clone()))
        .collect()
}

fn volume_names(engine: &FakeEngine) -> BTreeSet<String> {
    engine.with(|s| s.volumes.iter().map(|v| v.name.clone()).collect())
}

/// The source saw no write but the creation and `v=true` removal of its own helpers.
fn assert_only_helper_writes(source: &FakeEngine) {
    for write in source.with(|s| {
        s.writes()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    }) {
        assert!(
            write.starts_with("POST /containers/create")
                || (write.starts_with("DELETE /containers/") && write.contains("v=true")),
            "the source got {write}",
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tc1_a_helper_image_with_volumes_leaves_no_anonymous_volume() {
    let mut source = source_state();
    source.images = vec![
        FakeImage::new('1', &["postgres:16"], 400).with_volumes(&["/var/lib/postgresql/data"]),
    ];
    source.volumes = vec![pgdata()];
    let source = FakeEngine::start(source).await;
    let mut target = target_state();
    target.images = vec![FakeImage::new('2', &["redis:7"], 40).with_volumes(&["/data"])];
    let target = FakeEngine::start(target).await;
    let source_before = source.with(|s| s.lists());
    let target_images_before = target.with(|s| s.images.clone());

    let run = Run::new();
    let plan = run.plan(&source, &target, &volumes_only()).await;
    assert_eq!(plan.volumes[0].action, VolumeAction::Copy);
    let report = run.execute(&source, &target, &plan).await;

    assert_eq!(report.failed(), 0, "{report:#?}");
    assert_eq!(report.volumes.items, 1);
    assert_eq!(source.with(|s| s.lists()), source_before, "source lists");
    assert_only_helper_writes(&source);
    assert!(
        source.with(|s| s.writes().len()) >= 2,
        "a helper was created and removed",
    );
    assert_eq!(volume_names(&target), BTreeSet::from(["pgdata".to_owned()]));
    assert_eq!(target.with(|s| s.images.clone()), target_images_before);
    assert!(target.with(|s| s.containers.is_empty()));
    assert_eq!(
        target.with(|s| s.volume("pgdata").unwrap().files.clone()),
        pgdata().files,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tc1_v_true_keeps_the_named_volume_of_a_helper() {
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["redis:7"], 40).with_volumes(&["/data"])];
    source.volumes = vec![pgdata()];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let run = Run::new();
    let plan = run.plan(&source, &target, &volumes_only()).await;
    run.execute(&source, &target, &plan).await;
    let second = run.plan(&source, &target, &volumes_only()).await;
    assert_eq!(
        second.volumes[0].action,
        VolumeAction::Skip {
            reason: VolumeSkip::AlreadyMigrated,
        },
    );
    assert_eq!(volume_names(&source), BTreeSet::from(["pgdata".to_owned()]));
    assert_eq!(source.with(|s| s.volume("pgdata").cloned()), Some(pgdata()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tc2_a_volume_created_on_the_target_after_the_plan_is_left_alone() {
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["alpine:3.21"], 8)];
    source.volumes = vec![pgdata()];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let run = Run::new();
    let plan = run.plan(&source, &target, &volumes_only()).await;
    assert_eq!(plan.volumes[0].action, VolumeAction::Copy);

    let mine = FakeVolume::new("pgdata", "2026-12-10T00:00:00Z")
        .with_file("mine.txt", FakeFile::file(0o644, 1000, b"the user's"));
    target.with(|s| s.volumes.push(mine.clone()));
    let report = run.execute(&source, &target, &plan).await;

    assert_eq!(
        outcomes(&report),
        [(
            "pgdata".to_owned(),
            Outcome::Skipped {
                reason: SkipReason::Volume(VolumeSkip::ExistsOnTarget),
            },
        )],
    );
    assert_eq!(report.failed(), 0);
    assert_eq!(target.with(|s| s.volume("pgdata").cloned()), Some(mine));
    let recorded = run.state_file.load().unwrap();
    assert!(
        recorded.is_none_or(|state| !state.volumes.contains_key("pgdata")),
        "the user's volume is not recorded as the migration's",
    );
    let again = run.plan(&source, &target, &volumes_only()).await;
    assert_eq!(
        again.volumes[0].action,
        VolumeAction::Skip {
            reason: VolumeSkip::ExistsOnTarget,
        },
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_the_user_recreated_after_an_interrupted_run_is_not_replaced() {
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["alpine:3.21"], 8)];
    source.volumes = vec![pgdata()];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let run = Run::new();
    let plan = run.plan(&source, &target, &volumes_only()).await;
    run.execute(&source, &target, &plan).await;
    let mut state = run.state();
    state.volumes.get_mut("pgdata").unwrap().status = wisp_migrate::state::ItemStatus::InProgress;
    run.state_file.save(&state).unwrap();
    let resume = run.plan(&source, &target, &volumes_only()).await;
    assert_eq!(
        resume.volumes[0].action,
        VolumeAction::Replace { resume: true },
    );

    let mine = FakeVolume::new("pgdata", "2026-12-12T00:00:00Z")
        .with_file("mine.txt", FakeFile::file(0o644, 1000, b"the user's"));
    target.with(|s| {
        s.volumes.retain(|v| v.name != "pgdata");
        s.volumes.push(mine.clone());
    });
    let report = run.execute(&source, &target, &resume).await;
    assert_eq!(
        outcomes(&report)[0].1,
        Outcome::Skipped {
            reason: SkipReason::Volume(VolumeSkip::ExistsOnTarget),
        },
    );
    assert_eq!(target.with(|s| s.volume("pgdata").cloned()), Some(mine));
    let fresh_plan = run.plan(&source, &target, &volumes_only()).await;
    assert_eq!(
        fresh_plan.volumes[0].action,
        VolumeAction::Skip {
            reason: VolumeSkip::ExistsOnTarget,
        },
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tc3_a_source_without_images_gets_no_image() {
    let mut source = source_state();
    source.volumes = vec![pgdata()];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let before = source.with(|s| s.lists());
    let run = Run::new();
    let mut plan = run.plan(&source, &target, &Selection::default()).await;
    assert_eq!(
        plan.volumes[0].action,
        VolumeAction::Skip {
            reason: VolumeSkip::NoSourceImage,
        },
    );
    assert!(!plan.has_work());

    plan.volumes[0].action = VolumeAction::Copy;
    let report = run.execute(&source, &target, &plan).await;
    assert_eq!(report.failed(), 1);
    let Outcome::Failed { error } = &report.items[0].outcome else {
        panic!("{report:#?}");
    };
    assert!(error.contains("docker pull"), "{error}");
    assert_eq!(source.with(|s| s.lists()), before, "source lists");
    assert!(source.with(|s| s.images.is_empty()));
    assert_eq!(source.with(|s| s.writes().len()), 0);
}

#[test]
fn tc4_a_second_run_refuses_while_the_first_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let first = StateFile::in_data_dir(dir.path()).lock().unwrap();
    let second = StateFile::in_data_dir(dir.path()).lock().unwrap_err();
    assert!(
        second
            .to_string()
            .contains("another `wisp migrate` is running"),
        "{second}",
    );
    drop(first);
    StateFile::in_data_dir(dir.path()).lock().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tc6_a_tag_on_another_target_image_keeps_its_image() {
    let users = FakeImage::new('9', &["app:1"], 10);
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["app:1"], 10)];
    let source = FakeEngine::start(source).await;
    let mut target = target_state();
    target.images = vec![users.clone()];
    let target = FakeEngine::start(target).await;
    let run = Run::new();
    let plan = run.plan(&source, &target, &Selection::default()).await;
    assert_eq!(
        plan.images[0].action,
        ImageAction::Skip {
            reason: ImageSkip::TagTaken {
                tags: vec!["app:1".to_owned()],
            },
        },
    );
    run.execute(&source, &target, &plan).await;
    assert_eq!(
        target.with(|s| s.images.clone()),
        std::slice::from_ref(&users),
    );

    target.with(|s| s.images.clear());
    let stale = run.plan(&source, &target, &Selection::default()).await;
    assert_eq!(stale.images[0].action, ImageAction::Copy);
    target.with(|s| s.images.push(users.clone()));
    let report = run.execute(&source, &target, &stale).await;
    assert_eq!(
        outcomes(&report),
        [(
            "app:1".to_owned(),
            Outcome::Skipped {
                reason: SkipReason::Image(ImageSkip::TagTaken {
                    tags: vec!["app:1".to_owned()],
                }),
            },
        )],
    );
    assert_eq!(
        target.with(|s| s.image("app:1").unwrap().id.clone()),
        users.id,
    );

    let overwrite = Selection {
        overwrite: true,
        ..Selection::default()
    };
    let plan = run.plan(&source, &target, &overwrite).await;
    let report = run.execute(&source, &target, &plan).await;
    assert_eq!(report.images.items, 1, "{report:#?}");
    assert_eq!(
        target.with(|s| s.image("app:1").unwrap().id.clone()),
        format!("sha256:{}", "1".repeat(64)),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_containerd_source_exports_the_targets_platform_and_records_the_target_id() {
    for (api, platform) in [("1.48", true), ("1.43", false)] {
        let mut image = FakeImage::new('1', &["app:1"], 10);
        image.config_id = format!("sha256:{}", "c".repeat(64));
        let mut source = source_state();
        source.containerd = true;
        source.api_version = api.to_owned();
        source.images = vec![image.clone()];
        let source = FakeEngine::start(source).await;
        let target = FakeEngine::start(target_state()).await;
        let run = Run::new();
        let plan = run.plan(&source, &target, &Selection::default()).await;
        assert_eq!(
            plan.warnings
                .iter()
                .any(|w| matches!(w, PlanWarning::NoPlatformSelection { .. })),
            !platform,
        );
        let report = run.execute(&source, &target, &plan).await;
        assert_eq!(report.images.items, 1, "{report:#?}");
        let export = source.with(|s| {
            s.requests
                .iter()
                .find(|r| r.starts_with("GET /images/get"))
                .cloned()
                .unwrap()
        });
        assert_eq!(
            export.contains(r#"platform={"architecture":"amd64","os":"linux"}"#)
                || export.contains(r#"platform={"os":"linux","architecture":"amd64"}"#),
            platform,
            "{export}",
        );
        assert_eq!(
            run.state().images[&image.id].target_id.as_deref(),
            Some(image.config_id.as_str()),
        );
        let again = run.plan(&source, &target, &Selection::default()).await;
        assert_eq!(
            again.images[0].action,
            ImageAction::Skip {
                reason: ImageSkip::OnTarget,
            },
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_that_leaves_the_tag_on_another_image_fails() {
    for containerd in [false, true] {
        let mut source = source_state();
        source.containerd = containerd;
        source.images = vec![FakeImage::new('1', &["app:1"], 10)];
        let source = FakeEngine::start(source).await;
        let mut target = target_state();
        target.images = vec![FakeImage::new('9', &["app:1"], 10)];
        target.load_adds_nothing = true;
        let target = FakeEngine::start(target).await;
        let run = Run::new();
        let overwrite = Selection {
            overwrite: true,
            ..Selection::default()
        };
        let plan = run.plan(&source, &target, &overwrite).await;
        assert_eq!(plan.images[0].action, ImageAction::Copy);
        let report = run.execute(&source, &target, &plan).await;
        let Outcome::Failed { error } = &report.items[0].outcome else {
            panic!("{report:#?}");
        };
        assert!(error.contains("names another image"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_that_stops_sending_fails_its_items_and_a_retry_resumes() {
    let mut source = source_state();
    let alpine = FakeImage::new('1', &["alpine:3"], 10);
    let alpine_id = alpine.id.clone();
    source.images = vec![alpine];
    source.volumes = vec![pgdata()];
    source.stall = vec!["/images/get".to_owned(), "/archive".to_owned()];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let mut run = Run::new();
    run.stall_timeout = Duration::from_millis(300);

    let plan = run.plan(&source, &target, &Selection::default()).await;
    let started = Instant::now();
    let report = run.execute(&source, &target, &plan).await;
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the run did not hang",
    );
    let failed: Vec<(String, String)> = outcomes(&report)
        .into_iter()
        .filter_map(|(name, outcome)| match outcome {
            Outcome::Failed { error } => Some((name, error)),
            _ => None,
        })
        .collect();
    assert_eq!(failed.len(), 2, "{report:#?}");
    for (name, error) in &failed {
        assert!(error.contains("sent nothing"), "{name}: {error}");
    }
    let state = run.state();
    assert_eq!(state.images[&alpine_id].status, ItemStatus::Failed);
    assert_eq!(state.volumes["pgdata"].status, ItemStatus::Failed);
    assert_only_helper_writes(&source);

    source.with(|s| s.stall.clear());
    let retry = run.plan(&source, &target, &Selection::default()).await;
    assert_eq!(retry.images[0].action, ImageAction::Copy);
    assert!(matches!(
        retry.volumes[0].action,
        VolumeAction::Replace { resume: true },
    ));
    let report = run.execute(&source, &target, &retry).await;
    assert_eq!(report.failed(), 0, "{report:#?}");
    assert!(target.with(|s| s.image("alpine:3").is_some()));
    assert_eq!(
        target.with(|s| s.volume("pgdata").unwrap().files.clone()),
        pgdata().files,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_that_never_confirms_an_upload_fails_the_volume_and_a_retry_resumes() {
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["alpine:3.21"], 8)];
    source.volumes = vec![pgdata()];
    let source = FakeEngine::start(source).await;
    let mut target = target_state();
    target.stall_writes = vec!["/archive".to_owned()];
    let target = FakeEngine::start(target).await;
    let mut run = Run::new();
    run.stall_timeout = Duration::from_millis(300);
    let selection = volumes_only();

    let plan = run.plan(&source, &target, &selection).await;
    let started = Instant::now();
    let report = run.execute(&source, &target, &plan).await;
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the run did not hang",
    );
    let failed: Vec<(String, String)> = outcomes(&report)
        .into_iter()
        .filter_map(|(name, outcome)| match outcome {
            Outcome::Failed { error } => Some((name, error)),
            _ => None,
        })
        .collect();
    assert_eq!(failed.len(), 1, "{report:#?}");
    assert!(
        failed[0].1.contains("confirming the data of volume pgdata"),
        "{}",
        failed[0].1,
    );
    assert_eq!(run.state().volumes["pgdata"].status, ItemStatus::Failed);
    assert_only_helper_writes(&source);
    assert!(
        target.with(|s| s.containers.is_empty()),
        "the target helper was removed",
    );

    target.with(|s| s.stall_writes.clear());
    let retry = run.plan(&source, &target, &selection).await;
    assert!(matches!(
        retry.volumes[0].action,
        VolumeAction::Replace { resume: true },
    ));
    let report = run.execute(&source, &target, &retry).await;
    assert_eq!(report.failed(), 0, "{report:#?}");
    assert_eq!(
        target.with(|s| s.volume("pgdata").unwrap().files.clone()),
        pgdata().files,
    );
}

fn standalone(id: char, name: &str, spec: serde_json::Value) -> FakeContainer {
    FakeContainer {
        id: id.to_string().repeat(64),
        name: name.to_owned(),
        image: "nginx:1.27".to_owned(),
        labels: Default::default(),
        mounts: Vec::new(),
        running: true,
        spec,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_containers_are_recreated_stopped_and_the_rest_is_explained() {
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["nginx:1.27"], 10)];
    source.volumes = vec![pgdata()];
    source.containers = vec![
        standalone(
            'a',
            "web",
            json!({
                "Image": "nginx:1.27",
                "Env": ["MODE=prod"],
                "HostConfig": {
                    "Binds": ["/run/desktop/mnt/host/c/site:/usr/share/nginx/html:ro", "pgdata:/data"],
                    "PortBindings": {"80/tcp": [{"HostIp": "", "HostPort": "8080"}]},
                    "RestartPolicy": {"Name": "always", "MaximumRetryCount": 0},
                    "NetworkMode": "bridge",
                },
            }),
        ),
        standalone(
            'b',
            "scratch",
            json!({"Image": "nginx:1.27", "HostConfig": {"AutoRemove": true}}),
        ),
        standalone(
            'c',
            "usb",
            json!({
                "Image": "nginx:1.27",
                "HostConfig": {"Devices": [{"PathOnHost": "/dev/ttyUSB0", "PathInContainer": "/dev/ttyUSB0", "CgroupPermissions": "rwm"}]},
            }),
        ),
        standalone(
            'd',
            "shop-api",
            json!({"Image": "nginx:1.27", "HostConfig": {"NetworkMode": "shop"}}),
        ),
    ];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let source_before = source.with(|s| s.lists());
    let run = Run::new();

    let default = run.plan(&source, &target, &Selection::default()).await;
    assert!(default.containers.iter().all(|c| c.action
        == ContainerAction::Skip {
            reason: ContainerSkip::NotSelected,
        }));

    let all = Selection {
        containers: Scope::All,
        ..Selection::default()
    };
    let plan = run.plan(&source, &target, &all).await;
    let actions: Vec<(&str, &ContainerAction)> = plan
        .containers
        .iter()
        .map(|c| (c.container.name.as_str(), &c.action))
        .collect();
    assert!(
        matches!(actions[0], ("web", ContainerAction::Recreate { name, warnings, .. }) if name == "web" && warnings.len() == 1),
    );
    assert_eq!(
        actions[1..],
        [
            (
                "scratch",
                &ContainerAction::Skip {
                    reason: ContainerSkip::AutoRemove,
                },
            ),
            (
                "usb",
                &ContainerAction::Skip {
                    reason: ContainerSkip::Devices {
                        devices: vec!["/dev/ttyUSB0".to_owned()],
                    },
                },
            ),
            (
                "shop-api",
                &ContainerAction::Recreate {
                    name: "shop-api".to_owned(),
                    warnings: Vec::new(),
                    replaces: None,
                },
            ),
        ],
    );

    let report = run.execute(&source, &target, &plan).await;

    assert_eq!(source.with(|s| s.lists()), source_before, "source lists");
    assert_only_helper_writes(&source);
    let outcomes = outcomes(&report);
    assert!(outcomes.contains(&(
        "web".to_owned(),
        Outcome::Created {
            name: "web".to_owned(),
        },
    )));
    assert!(outcomes.contains(&(
        "shop-api".to_owned(),
        Outcome::Skipped {
            reason: SkipReason::Container(ContainerSkip::NetworkMissing {
                network: "shop".to_owned(),
            }),
        },
    )));
    let web = target.with(|s| s.containers.iter().find(|c| c.name == "web").cloned());
    let web = web.expect("web was created on the target");
    assert!(!web.running);
    assert!(
        target.with(|s| s.requests.iter().all(|r| !r.contains("/start"))),
        "nothing was started",
    );
    assert_eq!(web.spec["Env"], json!(["MODE=prod"]));
    assert_eq!(
        web.spec["HostConfig"]["Binds"],
        json!([r"C:\site:/usr/share/nginx/html:ro", "pgdata:/data"]),
    );
    assert_eq!(
        web.spec["HostConfig"]["PortBindings"]["80/tcp"][0]["HostPort"],
        "8080",
    );
    assert!(web.spec["HostConfig"].get("RestartPolicy").is_none());
    assert_eq!(target.with(|s| s.containers.len()), 1);

    let again = run.plan(&source, &target, &all).await;
    assert_eq!(
        again.containers[0].action,
        ContainerAction::Skip {
            reason: ContainerSkip::Recreated {
                name: "web".to_owned(),
            },
        },
    );
    target.with(|s| s.networks.push("shop".to_owned()));
    let report = run.execute(&source, &target, &again).await;
    assert_eq!(report.failed(), 0, "{report:#?}");
    assert!(target.with(|s| {
        s.containers
            .iter()
            .any(|c| c.name == "shop-api" && !c.running)
    }));
}

const PG_PATH: &str = "/var/lib/postgresql";

fn postgres_image() -> FakeImage {
    FakeImage::new('5', &["postgres:18"], 400).with_volumes(&[PG_PATH])
}

/// The anonymous volume moby made for the image's `VOLUME`, with a marker file in it.
fn pg_anonymous(seed: char) -> FakeVolume {
    let mut volume = FakeVolume::new(&seed.to_string().repeat(64), "2026-11-02T00:00:00Z")
        .with_file("", FakeFile::dir(0o700, 999))
        .with_file("PG_VERSION", FakeFile::file(0o600, 999, b"18\n"))
        .with_file("marker", FakeFile::file(0o600, 999, b"gh-170\n"));
    volume
        .labels
        .insert("com.docker.volume.anonymous".to_owned(), String::new());
    volume
}

fn pg_container(volume: &str) -> FakeContainer {
    FakeContainer {
        id: "e".repeat(64),
        name: "pg".to_owned(),
        image: "postgres:18".to_owned(),
        labels: Default::default(),
        mounts: vec![support::FakeMount {
            volume: volume.to_owned(),
            target: PG_PATH.to_owned(),
            read_only: false,
            named: false,
        }],
        running: false,
        spec: json!({
            "Image": "postgres:18",
            "Volumes": {PG_PATH: {}},
            "HostConfig": {"NetworkMode": "bridge"},
        }),
    }
}

fn only_pg(overwrite: bool) -> Selection {
    Selection {
        images: Scope::Nothing,
        containers: Scope::Only(BTreeSet::from(["pg".to_owned()])),
        overwrite,
        ..Selection::default()
    }
}

fn assert_mounts_its_data(target: &FakeEngine, data: &FakeVolume) {
    let copy = target.with(|s| s.containers.iter().find(|c| c.name == "pg").cloned());
    let copy = copy.expect("pg was created on the target");
    assert!(!copy.running);
    assert_eq!(
        copy.spec["HostConfig"]["Mounts"],
        json!([{"Type": "volume", "Source": data.name, "Target": PG_PATH}]),
    );
    assert_eq!(copy.mounts.len(), 1, "{:?}", copy.mounts);
    assert_eq!(copy.mounts[0].volume, data.name);
    assert_eq!(copy.mounts[0].target, PG_PATH);
    assert_eq!(
        target.with(|s| s.volume(&data.name).unwrap().files.clone()),
        data.files,
        "the marker reached Wisp",
    );
}

/// GH-170: a recreated container mounts a copy of its anonymous volume, not a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recreated_container_keeps_the_data_of_its_anonymous_volume() {
    let data = pg_anonymous('a');
    let leftover = pg_anonymous('b');
    let mut source = source_state();
    source.images = vec![postgres_image()];
    source.volumes = vec![data.clone(), leftover.clone()];
    source.containers = vec![pg_container(&data.name)];
    let source = FakeEngine::start(source).await;
    let mut target = target_state();
    target.images = vec![postgres_image()];
    let target = FakeEngine::start(target).await;
    let source_before = source.with(|s| s.lists());
    let run = Run::new();

    let plan = run.plan(&source, &target, &only_pg(false)).await;
    let pulled = plan
        .volumes
        .iter()
        .find(|p| p.volume.name == data.name)
        .unwrap();
    assert_eq!(pulled.action, VolumeAction::Copy);
    assert_eq!(pulled.used_by, ["pg"]);
    let other = plan
        .volumes
        .iter()
        .find(|p| p.volume.name == leftover.name)
        .unwrap();
    assert_eq!(
        other.action,
        VolumeAction::Skip {
            reason: VolumeSkip::Anonymous,
        },
    );
    assert!(matches!(
        plan.containers[0].action,
        ContainerAction::Recreate { .. },
    ));

    let report = run.execute(&source, &target, &plan).await;

    assert_eq!(report.failed(), 0, "{report:#?}");
    assert_eq!(report.volumes.items, 1);
    assert!(outcomes(&report).contains(&(
        "pg".to_owned(),
        Outcome::Created {
            name: "pg".to_owned(),
        },
    )));
    assert_mounts_its_data(&target, &data);
    assert_eq!(
        volume_names(&target),
        BTreeSet::from([data.name.clone()]),
        "no new anonymous volume on Wisp",
    );
    assert_eq!(source.with(|s| s.lists()), source_before, "source lists");
    assert_only_helper_writes(&source);

    let no_volumes = Selection {
        volumes: Scope::Nothing,
        ..only_pg(false)
    };
    let fresh = Run::new();
    let plan = fresh
        .plan(
            &source,
            &FakeEngine::start(target_state()).await,
            &no_volumes,
        )
        .await;
    assert_eq!(
        plan.containers[0].action,
        ContainerAction::Skip {
            reason: ContainerSkip::VolumeNotCopied {
                volume: data.name.clone(),
                reason: VolumeSkip::NotSelected,
            },
        },
    );
}

/// GH-170 repair: a copy an earlier run created with an empty anonymous volume is replaced
/// with `--overwrite`; its own volume stays on Wisp.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_copy_without_its_data_is_replaced_with_overwrite() {
    let data = pg_anonymous('a');
    let mut source = source_state();
    source.images = vec![postgres_image()];
    source.volumes = vec![data.clone()];
    source.containers = vec![pg_container(&data.name)];
    let source = FakeEngine::start(source).await;
    let empty = FakeVolume::new(&"9".repeat(64), "2026-12-12T00:00:00Z");
    let mut broken = pg_container(&empty.name);
    broken.id = "f".repeat(64);
    let mut target = target_state();
    target.images = vec![postgres_image()];
    target.volumes = vec![empty.clone()];
    target.containers = vec![broken.clone()];
    let target = FakeEngine::start(target).await;
    let run = Run::new();
    let mut state = MigrationState::new("SOURCE", "WISP");
    state.containers.insert(
        "e".repeat(64),
        wisp_migrate::state::ContainerRecord {
            status: ItemStatus::Done,
            name: "pg".to_owned(),
            target_id: Some(broken.id.clone()),
            error: None,
        },
    );
    run.state_file.save(&state).unwrap();

    let plan = run.plan(&source, &target, &only_pg(false)).await;
    assert_eq!(
        plan.containers[0].action,
        ContainerAction::Skip {
            reason: ContainerSkip::RecreatedWithoutData {
                name: "pg".to_owned(),
                volumes: vec![data.name.clone()],
                running: false,
            },
        },
    );
    assert!(!plan.has_work());

    let plan = run.plan(&source, &target, &only_pg(true)).await;
    assert_eq!(
        plan.containers[0].action,
        ContainerAction::Recreate {
            name: "pg".to_owned(),
            warnings: Vec::new(),
            replaces: Some(broken.id.clone()),
        },
    );
    let report = run.execute(&source, &target, &plan).await;

    assert_eq!(report.failed(), 0, "{report:#?}");
    assert!(target.with(|s| s.containers.iter().all(|c| c.id != broken.id)));
    assert!(target.with(|s| s.requests.iter().any(|r| r
        == &format!(
            "DELETE /containers/{}?v=false&force=false&link=false",
            broken.id,
        ))));
    assert_mounts_its_data(&target, &data);
    assert_eq!(
        volume_names(&target),
        BTreeSet::from([data.name.clone(), empty.name.clone()]),
        "the earlier copy's volume stays",
    );
    let recorded = run.state().containers["e".repeat(64).as_str()].clone();
    assert_eq!(recorded.status, ItemStatus::Done);
    assert_ne!(recorded.target_id, Some(broken.id.clone()));

    let again = run.plan(&source, &target, &only_pg(true)).await;
    assert_eq!(
        again.containers[0].action,
        ContainerAction::Skip {
            reason: ContainerSkip::Recreated {
                name: "pg".to_owned(),
            },
        },
    );
}

/// GH-177: an `--overwrite` that cannot remove a completed copy leaves it completed, so the
/// next ordinary run keeps it instead of taking it for an unfinished one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_overwrite_keeps_the_completed_copy() {
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["alpine:3"], 10)];
    source.volumes = vec![pgdata()];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let run = Run::new();
    let plan = run.plan(&source, &target, &volumes_only()).await;
    let report = run.execute(&source, &target, &plan).await;
    assert_eq!(report.failed(), 0, "{report:#?}");
    let completed = run.state().volumes["pgdata"].clone();
    assert_eq!(completed.status, ItemStatus::Done);
    let marker = FakeFile::file(0o600, 0, b"target only\n");
    target.with(|s| {
        let volume = s.volumes.iter_mut().find(|v| v.name == "pgdata").unwrap();
        volume.files.insert("marker".to_owned(), marker.clone());
        s.containers.push(FakeContainer {
            id: "d".repeat(64),
            name: "holder".to_owned(),
            image: "alpine:3".to_owned(),
            labels: Default::default(),
            mounts: vec![support::FakeMount {
                volume: "pgdata".to_owned(),
                target: "/data".to_owned(),
                read_only: false,
                named: true,
            }],
            running: false,
            spec: json!({}),
        });
    });

    let overwrite = Selection {
        overwrite: true,
        ..volumes_only()
    };
    let plan = run.plan(&source, &target, &overwrite).await;
    assert_eq!(
        plan.volumes[0].action,
        VolumeAction::Replace { resume: false },
    );
    let report = run.execute(&source, &target, &plan).await;
    let Outcome::Failed { error } = &report.items[0].outcome else {
        panic!("{report:#?}");
    };
    assert!(error.contains("remove volume pgdata"), "{error}");
    assert_eq!(run.state().volumes["pgdata"], completed);

    target.with(|s| s.containers.clear());
    let removals_before = target.with(|s| {
        s.requests
            .iter()
            .filter(|r| r.starts_with("DELETE /volumes/"))
            .count()
    });
    let retry = run.plan(&source, &target, &volumes_only()).await;
    assert_eq!(
        retry.volumes[0].action,
        VolumeAction::Skip {
            reason: VolumeSkip::AlreadyMigrated,
        },
    );
    let report = run.execute(&source, &target, &retry).await;
    assert!(report.items.is_empty(), "{report:#?}");
    assert_eq!(
        target.with(|s| {
            s.requests
                .iter()
                .filter(|r| r.starts_with("DELETE /volumes/"))
                .count()
        }),
        removals_before,
        "the completed copy is not removed again",
    );
    assert_eq!(
        target.with(|s| s.volume("pgdata").unwrap().files.get("marker").cloned()),
        Some(marker),
    );
    assert_eq!(run.state().volumes["pgdata"], completed);
}

/// GH-196: a target that takes the data but never sends it back for the checksum fails the
/// volume within the stall timeout, and a retry copies it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_target_that_stops_sending_the_read_back_fails_the_volume() {
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["alpine:3"], 10)];
    source.volumes = vec![pgdata()];
    let source = FakeEngine::start(source).await;
    let mut target = target_state();
    target.stall = vec!["/archive".to_owned()];
    let target = FakeEngine::start(target).await;
    let mut run = Run::new();
    run.stall_timeout = Duration::from_millis(300);

    let plan = run.plan(&source, &target, &volumes_only()).await;
    let started = Instant::now();
    let report = tokio::time::timeout(Duration::from_secs(5), run.execute(&source, &target, &plan))
        .await
        .expect("the read-back did not hang the run");
    assert!(started.elapsed() < Duration::from_secs(5));
    let Outcome::Failed { error } = &report.items[0].outcome else {
        panic!("{report:#?}");
    };
    assert!(
        error.contains("sent nothing") && error.contains("verifying volume pgdata"),
        "{error}",
    );
    assert!(
        target.with(|s| s.requests.iter().any(|r| r.starts_with("PUT /containers/"))),
        "the data was written before the read-back",
    );
    assert_eq!(run.state().volumes["pgdata"].status, ItemStatus::Failed);
    assert!(
        target.with(|s| s.containers.is_empty()),
        "the helpers are removed",
    );
    assert!(source.with(|s| s.containers.is_empty()));

    target.with(|s| s.stall.clear());
    let retry = run.plan(&source, &target, &volumes_only()).await;
    assert_eq!(
        retry.volumes[0].action,
        VolumeAction::Replace { resume: true },
    );
    let report = run.execute(&source, &target, &retry).await;
    assert_eq!(report.failed(), 0, "{report:#?}");
    assert_eq!(run.state().volumes["pgdata"].status, ItemStatus::Done);
    assert_eq!(
        target.with(|s| s.volume("pgdata").unwrap().files.clone()),
        pgdata().files,
    );
}

fn demo(image_id: &str) -> FakeContainer {
    FakeContainer {
        id: "7".repeat(64),
        name: "demo".to_owned(),
        image: image_id.to_owned(),
        labels: Default::default(),
        mounts: Vec::new(),
        running: false,
        spec: json!({"Image": "sample:v1", "HostConfig": {"NetworkMode": "bridge"}}),
    }
}

fn only_demo() -> Selection {
    Selection {
        containers: Scope::Only(BTreeSet::from(["demo".to_owned()])),
        ..Selection::default()
    }
}

fn demo_skip(report: &Report) -> Option<ContainerSkip> {
    report.items.iter().find_map(|item| match &item.outcome {
        Outcome::Skipped {
            reason: SkipReason::Container(reason),
        } if item.name == "demo" => Some(reason.clone()),
        _ => None,
    })
}

/// GH-178: a container is never created from another image that carries its tag on Wisp.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_is_not_recreated_from_another_image_under_its_tag() {
    let a = FakeImage::new('a', &["sample:v1"], 10);
    let b = FakeImage::new('b', &["sample:v1"], 20);
    let mut source = source_state();
    source.images = vec![a.clone()];
    source.containers = vec![demo(&a.id)];
    let source = FakeEngine::start(source).await;
    let mut target = target_state();
    target.images = vec![b.clone()];
    let target = FakeEngine::start(target).await;
    let run = Run::new();

    let plan = run.plan(&source, &target, &only_demo()).await;
    assert!(matches!(
        plan.images[0].action,
        ImageAction::Skip {
            reason: ImageSkip::TagTaken { .. },
        },
    ));
    let report = run.execute(&source, &target, &plan).await;
    assert_eq!(
        demo_skip(&report),
        Some(ContainerSkip::ImageConflict {
            image: "sample:v1".to_owned(),
            id: "a".repeat(12),
        }),
        "{report:#?}",
    );
    assert!(target.with(|s| s.containers.is_empty()));
    assert!(
        run.state_file
            .load()
            .unwrap()
            .is_none_or(|state| state.containers.is_empty()),
        "nothing is recorded as recreated",
    );
    assert_eq!(
        target.with(|s| s.image("sample:v1").unwrap().id.clone()),
        b.id,
    );

    let mut untagged = a.clone();
    untagged.tags.clear();
    target.with(|s| s.images.push(untagged));
    let plan = run.plan(&source, &target, &only_demo()).await;
    let report = run.execute(&source, &target, &plan).await;
    assert!(
        outcomes(&report).contains(&(
            "demo".to_owned(),
            Outcome::Created {
                name: "demo".to_owned(),
            },
        )),
        "{report:#?}",
    );
    let copy = target.with(|s| s.containers.iter().find(|c| c.name == "demo").cloned());
    let copy = copy.unwrap();
    assert_eq!(copy.image, a.id, "created from the very image");
    assert_eq!(copy.spec["Image"], json!(a.id));
    assert_eq!(
        target.with(|s| s.image("sample:v1").unwrap().id.clone()),
        b.id,
    );
}

/// GH-178: the source moved the tag to a newer image after the container was created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_whose_source_tag_moved_is_not_recreated_from_the_new_image() {
    let old = FakeImage::new('a', &[], 10);
    let new = FakeImage::new('c', &["sample:v1"], 30);
    let mut source = source_state();
    source.images = vec![old.clone(), new.clone()];
    source.containers = vec![demo(&old.id)];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let run = Run::new();

    let plan = run.plan(&source, &target, &only_demo()).await;
    let report = run.execute(&source, &target, &plan).await;
    assert_eq!(report.images.items, 1, "{report:#?}");
    assert_eq!(
        target.with(|s| s.image("sample:v1").unwrap().id.clone()),
        new.id,
    );
    assert_eq!(
        demo_skip(&report),
        Some(ContainerSkip::ImageConflict {
            image: "sample:v1".to_owned(),
            id: "a".repeat(12),
        }),
        "{report:#?}",
    );
    assert!(target.with(|s| s.containers.is_empty()));
    assert!(
        run.state_file
            .load()
            .unwrap()
            .is_none_or(|state| state.containers.is_empty()),
        "nothing is recorded as recreated",
    );

    let with_old = Selection {
        images: Scope::Only(BTreeSet::from([old.id.clone()])),
        ..only_demo()
    };
    let plan = run.plan(&source, &target, &with_old).await;
    let report = run.execute(&source, &target, &plan).await;
    assert_eq!(report.failed(), 0, "{report:#?}");
    let copy = target.with(|s| s.containers.iter().find(|c| c.name == "demo").cloned());
    assert_eq!(copy.unwrap().image, old.id);
    assert_eq!(
        run.state().containers["7".repeat(64).as_str()].status,
        ItemStatus::Done,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helper_left_by_an_interrupted_run_is_neither_recreated_nor_a_volume_user() {
    let mut source = source_state();
    source.images = vec![FakeImage::new('1', &["nginx:1.27"], 10)];
    source.volumes = vec![pgdata()];
    let mut helper = standalone('f', "naughty_kowalevski", json!({"Image": "nginx:1.27"}));
    helper.labels = [(
        wisp_migrate::MIGRATION_LABEL.to_owned(),
        "interrupted-run".to_owned(),
    )]
    .into();
    helper.mounts = vec![support::FakeMount {
        volume: "pgdata".to_owned(),
        target: "/source".to_owned(),
        read_only: true,
        named: true,
    }];
    source.containers = vec![helper];
    let source = FakeEngine::start(source).await;
    let target = FakeEngine::start(target_state()).await;
    let run = Run::new();
    let all = Selection {
        containers: Scope::All,
        in_use: Scope::Nothing,
        ..Selection::default()
    };
    let plan = run.plan(&source, &target, &all).await;
    assert!(plan.containers.is_empty(), "{:?}", plan.containers);
    let pgdata = plan
        .volumes
        .iter()
        .find(|v| v.volume.name == "pgdata")
        .unwrap();
    assert!(pgdata.used_by.is_empty(), "{:?}", pgdata.used_by);
    assert_eq!(pgdata.action, VolumeAction::Copy);
    assert!(pgdata.in_use_by.is_empty(), "{:?}", pgdata.in_use_by);
}
