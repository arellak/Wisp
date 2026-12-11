//! GH-95 against fake engines: the source stays byte-identical, and the target keeps what the
//! user made there unless `--overwrite` says otherwise.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::BTreeSet;

use support::{EngineState, FakeEngine, FakeFile, FakeImage, FakeVolume};
use wisp_migrate::{
    Migration, MigrationState, Plan, Report, Selection, StateFile,
    plan::{ImageAction, ImageSkip, PlanWarning, Scope, VolumeAction, VolumeSkip},
    run::{Outcome, SkipReason},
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
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state_file = StateFile::in_data_dir(dir.path());
        Self {
            _dir: dir,
            state_file,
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
