use std::{
    collections::VecDeque,
    fs, io,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use sha2::{Digest, Sha256};
use tokio::sync::{Notify, watch};
use wisp_core::{Config, EngineState, ErrorCode, config::UpdateChannel};
use wisp_ipc::{DowngradeUpdate, EventBus, InstallUpdate, Topic, UpdatePhase, UpdateState};
use wisp_platform::{EngineHost, HostError, engine::Transport};
use wisp_update::{
    Arch, InstallPlan, InstallStep, Installer, Manifest, PendingUpdate, Releases, UpdateError,
    UpdateKind, VerifiedInstaller, Version,
    install::{InstallOutcome, MsiProperty},
    record::InstallResult,
};

use super::{HelperLauncher, Parts, Timing, UpdateApi, UpdateDirs, UpdateService};
use crate::containers::RunningContainer;

const MSI: &[u8] = b"the 0.2.0 package";
const OLD_MSI: &[u8] = b"the 0.1.0 package";

fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn installer(version: &str, bytes: &[u8]) -> Installer {
    Installer {
        arch: Arch::current(),
        url: format!(
            "https://github.com/arellak/Wisp/releases/download/v{version}/Wisp-{version}-x64.msi",
        ),
        sha256: sha256(bytes),
        size: bytes.len() as u64,
    }
}

fn manifest(version: &str, bytes: &[u8]) -> Manifest {
    Manifest {
        schema: 1,
        version: v(version),
        notes: format!("Wisp {version}"),
        min_distro_version: v("0.1.0"),
        installers: vec![installer(version, bytes)],
    }
}

#[derive(Default)]
struct FakeReleases {
    /// Holds the next `latest` until the test sends.
    hold: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    latest: Mutex<VecDeque<Result<Manifest, UpdateError>>>,
    tagged: Mutex<Option<Manifest>>,
    packages: Mutex<Vec<(String, Vec<u8>)>>,
}

impl FakeReleases {
    fn publish(&self, version: &str, bytes: &[u8]) {
        self.latest
            .lock()
            .unwrap()
            .push_back(Ok(manifest(version, bytes)));
        self.packages
            .lock()
            .unwrap()
            .push((format!("Wisp-{version}-x64.msi"), bytes.to_vec()));
    }
}

impl Releases for FakeReleases {
    fn latest(&self, channel: UpdateChannel) -> Result<Manifest, UpdateError> {
        assert_eq!(channel, UpdateChannel::Stable);
        let held = self.hold.lock().unwrap().take();
        if let Some(held) = held {
            let _ = held.recv();
        }
        self.latest
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(UpdateError::Status {
                url: "latest.json".to_owned(),
                status: 404,
            }))
    }

    fn release(&self, version: &Version) -> Result<Manifest, UpdateError> {
        self.tagged
            .lock()
            .unwrap()
            .clone()
            .filter(|manifest| manifest.version == *version)
            .ok_or(UpdateError::Status {
                url: "latest.json".to_owned(),
                status: 404,
            })
    }

    fn download(
        &self,
        installer: &Installer,
        dir: &Path,
    ) -> Result<VerifiedInstaller, UpdateError> {
        let name = installer.file_name().to_owned();
        let packages = self.packages.lock().unwrap().clone();
        let named = || packages.iter().filter(|(file, _)| *file == name);
        let bytes = named()
            .find(|(_, bytes)| sha256(bytes) == installer.sha256)
            .or_else(|| named().next())
            .map(|(_, bytes)| bytes.clone())
            .ok_or(UpdateError::Status {
                url: installer.url.clone(),
                status: 404,
            })?;
        if sha256(&bytes) != installer.sha256 {
            return Err(UpdateError::HashMismatch {
                expected: installer.sha256.clone(),
                actual: sha256(&bytes),
            });
        }
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(installer.cache_name());
        fs::write(&path, bytes).unwrap();
        Ok(VerifiedInstaller {
            path,
            installer: installer.clone(),
        })
    }
}

#[derive(Default)]
struct FakeLauncher {
    plans: Mutex<Vec<InstallPlan>>,
}

impl HelperLauncher for FakeLauncher {
    fn launch(&self, plan: &InstallPlan, _dirs: &UpdateDirs) -> io::Result<()> {
        self.plans.lock().unwrap().push(plan.clone());
        Ok(())
    }
}

struct FakeEngine {
    state: watch::Sender<EngineState>,
    calls: Mutex<Vec<&'static str>>,
    start_fails: Mutex<bool>,
}

impl EngineHost for FakeEngine {
    fn state(&self) -> EngineState {
        self.state.borrow().clone()
    }

    fn subscribe(&self) -> watch::Receiver<EngineState> {
        self.state.subscribe()
    }

    async fn refresh(&self) -> EngineState {
        self.state()
    }

    async fn start(&self) -> Result<(), HostError> {
        self.calls.lock().unwrap().push("start");
        if *self.start_fails.lock().unwrap() {
            self.state.send_replace(EngineState::Failed {
                code: ErrorCode::EngineStartTimeout,
                message: "dockerd did not answer within 60s".to_owned(),
            });
            return Err(HostError::EngineBusy);
        }
        self.state.send_replace(EngineState::Running);
        Ok(())
    }

    async fn stop(&self) -> Result<(), HostError> {
        self.calls.lock().unwrap().push("stop");
        self.state.send_replace(EngineState::Stopped);
        Ok(())
    }

    fn transport(&self) -> Option<Arc<dyn Transport>> {
        None
    }
}

struct Harness {
    dir: tempfile::TempDir,
    engine: Arc<FakeEngine>,
    releases: Arc<FakeReleases>,
    launcher: Arc<FakeLauncher>,
    running: watch::Sender<Vec<RunningContainer>>,
    config: watch::Sender<Config>,
    shutdown: Arc<Notify>,
    events: EventBus,
    service: Arc<UpdateService<FakeEngine>>,
}

fn harness_with(dir: tempfile::TempDir, current: &str, keyed: bool) -> Harness {
    let engine = Arc::new(FakeEngine {
        state: watch::Sender::new(EngineState::Stopped),
        calls: Mutex::default(),
        start_fails: Mutex::new(false),
    });
    let releases = Arc::new(FakeReleases::default());
    let launcher = Arc::new(FakeLauncher::default());
    let running = watch::Sender::new(Vec::new());
    let config = watch::Sender::new(Config::default());
    let shutdown = Arc::new(Notify::new());
    let events = EventBus::new();
    let service = UpdateService::new(
        Parts {
            engine: engine.clone(),
            releases: if keyed {
                Ok(releases.clone() as Arc<dyn Releases>)
            } else {
                Err("this build has no update key".to_owned())
            },
            config: config.subscribe(),
            running: running.subscribe(),
            dirs: UpdateDirs::new(dir.path()),
            restart: dir.path().join("bin").join("wispd.exe"),
            launcher: launcher.clone(),
            shutdown: shutdown.clone(),
            events: events.clone(),
            choices: Arc::new(|config: &Config| {
                vec![
                    MsiProperty::flag("WISP_AUTOSTART", config.general.start_at_login),
                    MsiProperty::flag("WISP_USE_CONTEXT", true),
                ]
            }),
            timing: Timing {
                startup_delay: Duration::from_secs(3600),
                retry: Duration::from_secs(3600),
                exit_delay: Duration::ZERO,
            },
        },
        v(current),
    );
    Harness {
        dir,
        engine,
        releases,
        launcher,
        running,
        config,
        shutdown,
        events,
        service,
    }
}

fn harness() -> Harness {
    harness_with(tempfile::tempdir().unwrap(), "0.1.0", true)
}

impl Harness {
    fn dirs(&self) -> UpdateDirs {
        UpdateDirs::new(self.dir.path())
    }

    fn cached(&self, version: &str, bytes: &[u8]) -> std::path::PathBuf {
        self.dirs()
            .downloads()
            .join(installer(version, bytes).cache_name())
    }

    async fn phase_where(&self, done: impl Fn(&UpdatePhase) -> bool) -> UpdateState {
        self.state_where(|state| done(&state.phase)).await
    }

    async fn state_where(&self, done: impl Fn(&UpdateState) -> bool) -> UpdateState {
        let mut states = self.service.subscribe();
        tokio::time::timeout(Duration::from_secs(5), states.wait_for(done))
            .await
            .expect("the update state did not arrive")
            .unwrap()
            .clone()
    }

    async fn available(&self) -> UpdateState {
        let api: &dyn UpdateApi = &self.service;
        api.check().unwrap();
        self.phase_where(|phase| matches!(phase, UpdatePhase::Available(_)))
            .await
    }

    fn api(&self) -> &dyn UpdateApi {
        &self.service
    }

    fn start(&self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.service.clone().run())
    }
}

#[tokio::test]
async fn a_newer_release_is_downloaded_and_offered() {
    let h = harness();
    let task = h.start();
    let mut events = h.events.subscribe(Topic::Update);
    h.releases.publish("0.2.0", MSI);
    let state = h.available().await;
    let UpdatePhase::Available(offer) = &state.phase else {
        unreachable!();
    };
    assert_eq!(offer.version, "0.2.0");
    assert_eq!(offer.size, MSI.len() as u64);
    assert_eq!(offer.notes, "Wisp 0.2.0");
    assert!(state.checked_at.is_some());
    assert_eq!(fs::read(h.cached("0.2.0", MSI)).unwrap(), MSI);
    assert!(h.dirs().checked().is_file());
    let mut seen = Vec::new();
    while let Ok(wisp_ipc::Event::Update(state)) = events.try_recv() {
        seen.push(state.phase);
    }
    assert!(seen.contains(&UpdatePhase::Checking));
    assert!(matches!(seen.last(), Some(UpdatePhase::Available(_))));
    task.abort();
}

#[tokio::test]
async fn the_same_or_an_older_release_is_no_update() {
    let h = harness_with(tempfile::tempdir().unwrap(), "0.2.0", true);
    let task = h.start();
    for version in ["0.2.0", "0.1.0"] {
        h.releases.publish(version, MSI);
        h.api().check().unwrap();
        let state = h.phase_where(|phase| *phase == UpdatePhase::Idle).await;
        assert!(state.checked_at.is_some());
    }
    assert!(!h.dirs().downloads().exists());
    task.abort();
}

#[tokio::test]
async fn a_rejected_manifest_fails_the_check() {
    let h = harness();
    let task = h.start();
    h.releases
        .latest
        .lock()
        .unwrap()
        .push_back(Err(UpdateError::BadSignature));
    h.api().check().unwrap();
    let state = h
        .phase_where(|phase| matches!(phase, UpdatePhase::Failed { .. }))
        .await;
    let UpdatePhase::Failed { code, message } = state.phase else {
        unreachable!();
    };
    assert_eq!(code, ErrorCode::UpdateRejected);
    assert!(message.contains("signature"), "{message}");
    assert!(state.checked_at.is_none());
    task.abort();
}

#[tokio::test]
async fn a_tampered_download_is_not_offered() {
    let h = harness();
    let task = h.start();
    h.releases.publish("0.2.0", MSI);
    h.releases.packages.lock().unwrap()[0].1 = b"evil".to_vec();
    h.api().check().unwrap();
    let state = h
        .phase_where(|phase| matches!(phase, UpdatePhase::Failed { .. }))
        .await;
    assert!(matches!(
        state.phase,
        UpdatePhase::Failed {
            code: ErrorCode::UpdateRejected,
            ..
        },
    ));
    let err = h
        .api()
        .install(InstallUpdate {
            version: "0.2.0".to_owned(),
            stop_containers: true,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert!(h.launcher.plans.lock().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn running_containers_need_the_users_consent() {
    let h = harness();
    let task = h.start();
    h.releases.publish("0.2.0", MSI);
    h.available().await;
    h.engine.start().await.unwrap();
    h.running.send_replace(vec![RunningContainer {
        name: "web".to_owned(),
        id: "4f1c".to_owned(),
    }]);
    let err = h
        .api()
        .install(InstallUpdate {
            version: "0.2.0".to_owned(),
            stop_containers: false,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(
        err.message.contains("1 container(s) are running"),
        "{}",
        err.message,
    );
    assert_eq!(h.engine.state(), EngineState::Running);
    assert!(h.launcher.plans.lock().unwrap().is_empty());

    let err = h
        .api()
        .install(InstallUpdate {
            version: "0.3.0".to_owned(),
            stop_containers: true,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);

    let shutdown = h.shutdown.clone();
    let exited = tokio::spawn(async move { shutdown.notified().await });
    h.api()
        .install(InstallUpdate {
            version: "0.2.0".to_owned(),
            stop_containers: true,
        })
        .await
        .unwrap();
    assert_eq!(h.engine.state(), EngineState::Stopped);
    assert!(matches!(
        h.api().state().phase,
        UpdatePhase::Installing { ref version } if version == "0.2.0",
    ));
    let plans = h.launcher.plans.lock().unwrap().clone();
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(plan.version, "0.2.0");
    assert_eq!(plan.restart, h.dir.path().join("bin").join("wispd.exe"));
    assert_eq!(plan.wait_for_pid, Some(std::process::id()));
    assert!(matches!(
        plan.steps.as_slice(),
        [InstallStep::Install { msi, properties, .. }]
            if *msi == h.cached("0.2.0", MSI) && properties.is_empty(),
    ));
    let pending = PendingUpdate::load(&h.dirs().pending()).unwrap().unwrap();
    assert_eq!(pending.kind, UpdateKind::Upgrade);
    assert_eq!((pending.from, pending.to), (v("0.1.0"), v("0.2.0")));
    assert!(pending.engine_was_running);
    tokio::time::timeout(Duration::from_secs(5), exited)
        .await
        .expect("wispd exits for msiexec")
        .unwrap();
    task.abort();
}

#[tokio::test]
async fn a_package_changed_after_the_download_is_not_installed() {
    let h = harness();
    let task = h.start();
    h.releases.publish("0.2.0", MSI);
    h.available().await;
    fs::write(h.cached("0.2.0", MSI), b"evil").unwrap();
    let err = h
        .api()
        .install(InstallUpdate {
            version: "0.2.0".to_owned(),
            stop_containers: true,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UpdateRejected);
    assert!(h.launcher.plans.lock().unwrap().is_empty());
    assert!(!h.cached("0.2.0", MSI).exists());
    assert!(!h.dirs().pending().exists());
    assert!(h.engine.calls.lock().unwrap().is_empty());
    task.abort();
}

fn record_upgrade(h: &Harness, was_running: bool) -> PendingUpdate {
    let dirs = h.dirs();
    fs::create_dir_all(dirs.downloads()).unwrap();
    let msi = dirs.downloads().join("Wisp-0.2.0-x64.msi");
    fs::write(&msi, MSI).unwrap();
    let pending = PendingUpdate {
        kind: UpdateKind::Upgrade,
        from: v("0.1.0"),
        to: v("0.2.0"),
        msi,
        installer: installer("0.2.0", MSI),
        engine_was_running: was_running,
        started_at: 1,
        reboot_required: false,
    };
    pending.save(&dirs.pending()).unwrap();
    pending
}

#[tokio::test]
async fn an_update_whose_engine_runs_is_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir, "0.2.0", true);
    record_upgrade(&h, true);
    let task = h.start();
    let mut states = h.engine.subscribe();
    tokio::time::timeout(
        Duration::from_secs(5),
        states.wait_for(|state| *state == EngineState::Running),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while h.dirs().pending().exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the update is confirmed");
    assert_eq!(*h.engine.calls.lock().unwrap(), ["start"]);
    assert_eq!(h.api().state().phase, UpdatePhase::Idle);
    task.abort();
}

#[tokio::test]
async fn a_failed_engine_after_the_update_offers_the_downgrade() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir, "0.2.0", true);
    *h.engine.start_fails.lock().unwrap() = true;
    h.config.send_modify(|c| c.general.start_at_login = true);
    let failed = record_upgrade(&h, true);
    let task = h.start();
    let state = h
        .phase_where(|phase| matches!(phase, UpdatePhase::RollbackOffered(_)))
        .await;
    let UpdatePhase::RollbackOffered(offer) = state.phase else {
        unreachable!();
    };
    assert_eq!(offer.version, "0.1.0");
    assert!(
        offer.message.contains("dockerd did not answer"),
        "{}",
        offer.message,
    );
    assert!(
        h.dirs().pending().exists(),
        "the record stays for the downgrade",
    );

    let err = h.api().check().unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let err = h
        .api()
        .downgrade(DowngradeUpdate {
            version: "0.0.9".to_owned(),
        })
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);

    *h.releases.tagged.lock().unwrap() = Some(manifest("0.1.0", OLD_MSI));
    h.releases
        .packages
        .lock()
        .unwrap()
        .push(("Wisp-0.1.0-x64.msi".to_owned(), OLD_MSI.to_vec()));
    h.api()
        .downgrade(DowngradeUpdate {
            version: "0.1.0".to_owned(),
        })
        .unwrap();
    h.phase_where(|phase| matches!(phase, UpdatePhase::Installing { .. }))
        .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while h.launcher.plans.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let plan = h.launcher.plans.lock().unwrap()[0].clone();
    assert_eq!(plan.version, "0.1.0");
    let older = h.cached("0.1.0", OLD_MSI);
    let choices = vec![
        MsiProperty::flag("WISP_AUTOSTART", true),
        MsiProperty::flag("WISP_USE_CONTEXT", true),
    ];
    assert_eq!(
        plan.steps,
        [
            InstallStep::Remove {
                msi: failed.msi.clone(),
            },
            InstallStep::Install {
                msi: older,
                installer: installer("0.1.0", OLD_MSI),
                properties: choices.clone(),
            },
        ],
    );
    assert_eq!(
        plan.fallback,
        Some(InstallStep::Install {
            msi: failed.msi.clone(),
            installer: failed.installer.clone(),
            properties: choices,
        }),
    );
    let pending = PendingUpdate::load(&h.dirs().pending()).unwrap().unwrap();
    assert_eq!(pending.kind, UpdateKind::Downgrade);
    assert_eq!(pending.to, v("0.1.0"));
    task.abort();
}

#[tokio::test]
async fn a_downgrade_needs_the_installed_package() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir, "0.2.0", true);
    *h.engine.start_fails.lock().unwrap() = true;
    let failed = record_upgrade(&h, true);
    fs::remove_file(&failed.msi).unwrap();
    let task = h.start();
    h.phase_where(|phase| matches!(phase, UpdatePhase::RollbackOffered(_)))
        .await;
    h.api()
        .downgrade(DowngradeUpdate {
            version: "0.1.0".to_owned(),
        })
        .unwrap();
    let state = h
        .phase_where(|phase| {
            matches!(phase, UpdatePhase::RollbackOffered(offer) if offer.message.contains("downgrade failed"))
        })
        .await;
    let UpdatePhase::RollbackOffered(offer) = state.phase else {
        unreachable!();
    };
    assert!(
        offer.message.contains("no longer in the update cache"),
        "{}",
        offer.message,
    );
    assert!(h.launcher.plans.lock().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn a_failed_install_is_reported_and_the_record_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir, "0.1.0", true);
    record_upgrade(&h, false);
    InstallResult {
        version: "0.2.0".to_owned(),
        outcome: InstallOutcome::Failed { exit_code: 1603 },
        log_dir: h.dirs().logs(),
        finished_at: 1,
    }
    .save(&h.dirs().result())
    .unwrap();
    let task = h.start();
    let state = h
        .phase_where(|phase| matches!(phase, UpdatePhase::Failed { .. }))
        .await;
    let UpdatePhase::Failed { message, .. } = state.phase else {
        unreachable!();
    };
    assert!(message.contains("1603"), "{message}");
    assert!(!h.dirs().pending().exists());
    assert!(!h.dirs().result().exists());
    assert!(h.engine.calls.lock().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn without_a_key_updates_are_disabled() {
    let h = harness_with(tempfile::tempdir().unwrap(), "0.1.0", false);
    assert!(matches!(
        h.api().state().phase,
        UpdatePhase::Disabled { ref reason } if reason.contains("no update key"),
    ));
    let err = h.api().check().unwrap_err();
    assert_eq!(err.code, ErrorCode::UpdateUnavailable);
}

#[tokio::test]
async fn turning_checks_off_disables_the_schedule_but_not_a_manual_check() {
    let h = harness();
    let task = h.start();
    h.config.send_modify(|c| c.updates.check = false);
    h.phase_where(|phase| matches!(phase, UpdatePhase::Disabled { .. }))
        .await;
    h.releases.publish("0.2.0", MSI);
    h.available().await;
    h.config.send_modify(|c| c.updates.check = true);
    tokio::task::yield_now().await;
    assert!(matches!(h.api().state().phase, UpdatePhase::Available(_)));
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn the_check_runs_after_the_startup_delay_and_then_per_interval() {
    let h = harness();
    h.releases.publish("0.1.0", MSI);
    h.releases.publish("0.2.0", MSI);
    let task = h.start();
    tokio::time::sleep(Duration::from_secs(3599)).await;
    assert_eq!(h.api().state().checked_at, None);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut states = h.service.subscribe();
    states
        .wait_for(|state| state.checked_at.is_some())
        .await
        .unwrap();
    assert_eq!(h.api().state().phase, UpdatePhase::Idle);
    assert_eq!(h.releases.latest.lock().unwrap().len(), 1);
    tokio::time::sleep(Duration::from_secs(23 * 3600)).await;
    assert_eq!(
        h.releases.latest.lock().unwrap().len(),
        1,
        "not before a day",
    );
    tokio::time::sleep(Duration::from_secs(3600)).await;
    h.phase_where(|phase| matches!(phase, UpdatePhase::Available(_)))
        .await;
    task.abort();
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

fn offer_downgrade_package(h: &Harness) {
    *h.releases.tagged.lock().unwrap() = Some(manifest("0.1.0", OLD_MSI));
    h.releases
        .packages
        .lock()
        .unwrap()
        .push(("Wisp-0.1.0-x64.msi".to_owned(), OLD_MSI.to_vec()));
}

/// GH-189: the engine fails its first start while a check holds the service busy.
#[tokio::test]
async fn an_engine_failure_during_a_check_still_offers_the_downgrade() {
    for later_start_succeeds in [false, true] {
        let h = harness_with(tempfile::tempdir().unwrap(), "0.2.0", true);
        record_upgrade(&h, false);
        let (release, held) = std::sync::mpsc::channel();
        *h.releases.hold.lock().unwrap() = Some(held);
        h.releases.publish("0.2.0", MSI);
        let task = h.start();
        h.api().check().unwrap();
        eventually("the check asks for the latest release", || {
            h.releases.hold.lock().unwrap().is_none()
        })
        .await;

        *h.engine.start_fails.lock().unwrap() = true;
        h.engine.start().await.unwrap_err();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(h.api().state().phase, UpdatePhase::Checking);
        release.send(()).unwrap();
        let state = h
            .phase_where(|phase| matches!(phase, UpdatePhase::RollbackOffered(_)))
            .await;
        let UpdatePhase::RollbackOffered(offer) = state.phase else {
            unreachable!();
        };
        assert_eq!(offer.version, "0.1.0");
        assert!(state.checked_at.is_some(), "the check finished");

        if later_start_succeeds {
            *h.engine.start_fails.lock().unwrap() = false;
            h.engine.start().await.unwrap();
            h.phase_where(|phase| *phase == UpdatePhase::Idle).await;
            eventually("the update is confirmed", || !h.dirs().pending().exists()).await;
        } else {
            offer_downgrade_package(&h);
            h.api()
                .downgrade(DowngradeUpdate {
                    version: "0.1.0".to_owned(),
                })
                .unwrap();
            eventually("the downgrade is handed to the helper", || {
                !h.launcher.plans.lock().unwrap().is_empty()
            })
            .await;
            assert_eq!(h.launcher.plans.lock().unwrap()[0].version, "0.1.0");
        }
        task.abort();
    }
}

/// GH-189, the other order: the offer comes first, and neither a manual nor the scheduled
/// check replaces it.
#[tokio::test(start_paused = true)]
async fn a_check_after_the_engine_failure_keeps_the_offer() {
    let h = harness_with(tempfile::tempdir().unwrap(), "0.2.0", true);
    *h.engine.start_fails.lock().unwrap() = true;
    record_upgrade(&h, true);
    h.releases.publish("0.3.0", MSI);
    let task = h.start();
    h.phase_where(|phase| matches!(phase, UpdatePhase::RollbackOffered(_)))
        .await;
    assert_eq!(h.api().check().unwrap_err().code, ErrorCode::Conflict);
    tokio::time::sleep(Duration::from_secs(3601)).await;
    assert!(matches!(
        h.api().state().phase,
        UpdatePhase::RollbackOffered(_),
    ));
    assert_eq!(h.releases.latest.lock().unwrap().len(), 1, "no check ran");
    task.abort();
}

fn install_result(h: &Harness, outcome: InstallOutcome) {
    InstallResult {
        version: "0.2.0".to_owned(),
        outcome,
        log_dir: h.dirs().logs(),
        finished_at: 1,
    }
    .save(&h.dirs().result())
    .unwrap();
}

/// GH-190: msiexec returned 3010 and the old wispd runs until Windows restarts.
#[tokio::test]
async fn an_install_that_needs_a_restart_keeps_the_update_until_then() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness_with(dir, "0.1.0", true);
    let mut events = h.events.subscribe(Topic::Update);
    record_upgrade(&h, false);
    install_result(&h, InstallOutcome::RebootRequired);
    let task = h.start();
    let state = h.state_where(|state| state.reboot_required.is_some()).await;
    assert_eq!(state.reboot_required.as_deref(), Some("0.2.0"));
    assert_eq!(state.phase, UpdatePhase::Idle, "no failure is shown");
    let Ok(wisp_ipc::Event::Update(event)) = events.try_recv() else {
        panic!("the tray learns about the restart");
    };
    assert_eq!(event.reboot_required.as_deref(), Some("0.2.0"));
    let pending = PendingUpdate::load(&h.dirs().pending()).unwrap().unwrap();
    assert!(pending.reboot_required);
    assert!(pending.msi.exists());
    task.abort();
    let Harness { dir, .. } = h;

    let h = harness_with(dir, "0.1.0", true);
    let task = h.start();
    let state = h.state_where(|state| state.reboot_required.is_some()).await;
    assert_eq!(
        state.reboot_required.as_deref(),
        Some("0.2.0"),
        "a restart of wispd alone does not finish it",
    );
    assert!(h.dirs().pending().exists());
    task.abort();
    let Harness { dir, .. } = h;

    let h = harness_with(dir, "0.2.0", true);
    let task = h.start();
    h.engine.start().await.unwrap();
    eventually("the update is confirmed after the restart", || {
        !h.dirs().pending().exists()
    })
    .await;
    assert_eq!(h.api().state().reboot_required, None);
    task.abort();
}

/// GH-190: the new wispd already runs, but Windows still has files to replace.
#[tokio::test]
async fn a_restart_notice_does_not_stop_the_health_check() {
    let h = harness_with(tempfile::tempdir().unwrap(), "0.2.0", true);
    record_upgrade(&h, true);
    install_result(&h, InstallOutcome::RebootRequired);
    let task = h.start();
    let state = h.state_where(|state| state.reboot_required.is_some()).await;
    assert_eq!(state.reboot_required.as_deref(), Some("0.2.0"));
    eventually("the update is confirmed", || !h.dirs().pending().exists()).await;
    assert_eq!(*h.engine.calls.lock().unwrap(), ["start"]);
    task.abort();
}

#[tokio::test]
async fn an_ordinary_install_shows_no_restart_notice() {
    let h = harness_with(tempfile::tempdir().unwrap(), "0.1.0", true);
    record_upgrade(&h, false);
    install_result(&h, InstallOutcome::Succeeded);
    let task = h.start();
    eventually(
        "the record of an update that did not apply is dropped",
        || !h.dirs().pending().exists(),
    )
    .await;
    assert_eq!(h.api().state().reboot_required, None);
    task.abort();
}

const BETA_MSI: &[u8] = b"the 0.2.0-beta.1 package";

fn beta_manifest() -> Manifest {
    let mut installer = installer("0.2.0-beta.1", BETA_MSI);
    installer.url =
        "https://github.com/arellak/Wisp/releases/download/v0.2.0-beta.1/Wisp-0.2.0-x64.msi"
            .to_owned();
    Manifest {
        installers: vec![installer],
        ..manifest("0.2.0-beta.1", BETA_MSI)
    }
}

/// Runs nothing; records what each msiexec call would have read.
#[derive(Default)]
struct ReadingRunner {
    exits: Mutex<VecDeque<i32>>,
    seen: Mutex<Vec<(String, Vec<u8>)>>,
}

impl wisp_update::install::Runner for ReadingRunner {
    fn wait_for_exit(&self, _pid: u32, _timeout: Duration) -> bool {
        true
    }

    fn msiexec(&self, command: &wisp_update::install::MsiCommand) -> io::Result<i32> {
        let action = command.args[0].to_string_lossy().into_owned();
        let bytes = fs::read(&command.args[1])?;
        self.seen.lock().unwrap().push((action, bytes));
        Ok(self.exits.lock().unwrap().pop_front().unwrap_or(0))
    }

    fn start(&self, _program: &Path) -> io::Result<()> {
        Ok(())
    }
}

/// GH-197: 0.2.0-beta.1 and 0.2.0 both ship `Wisp-0.2.0-x64.msi`.
#[tokio::test]
async fn a_downgrade_to_a_pre_release_keeps_both_packages_apart() {
    let h = harness_with(tempfile::tempdir().unwrap(), "0.2.0-beta.1", true);
    let task = h.start();
    h.releases.publish("0.2.0", MSI);
    h.releases
        .packages
        .lock()
        .unwrap()
        .push(("Wisp-0.2.0-x64.msi".to_owned(), BETA_MSI.to_vec()));
    h.available().await;
    h.api()
        .install(InstallUpdate {
            version: "0.2.0".to_owned(),
            stop_containers: true,
        })
        .await
        .unwrap();
    task.abort();
    let Harness { dir, releases, .. } = h;

    let h = harness_with(dir, "0.2.0", true);
    *h.releases.packages.lock().unwrap() = releases.packages.lock().unwrap().clone();
    *h.releases.tagged.lock().unwrap() = Some(beta_manifest());
    *h.engine.start_fails.lock().unwrap() = true;
    let task = h.start();
    h.engine.start().await.unwrap_err();
    h.phase_where(|phase| matches!(phase, UpdatePhase::RollbackOffered(_)))
        .await;
    h.api()
        .downgrade(DowngradeUpdate {
            version: "0.2.0-beta.1".to_owned(),
        })
        .unwrap();
    eventually("the downgrade is handed to the helper", || {
        !h.launcher.plans.lock().unwrap().is_empty()
    })
    .await;
    let plan = h.launcher.plans.lock().unwrap()[0].clone();
    let newer = h.cached("0.2.0", MSI);
    let older = h
        .dirs()
        .downloads()
        .join(beta_manifest().installers[0].cache_name());
    assert_ne!(newer, older);
    assert_eq!(
        plan.steps,
        [
            InstallStep::Remove { msi: newer.clone() },
            InstallStep::Install {
                msi: older.clone(),
                installer: beta_manifest().installers[0].clone(),
                properties: plan_properties(&plan),
            },
        ],
    );
    assert!(matches!(
        &plan.fallback,
        Some(InstallStep::Install { msi, installer: fallback, .. })
            if *msi == newer && *fallback == installer("0.2.0", MSI),
    ));
    assert_eq!(fs::read(&newer).unwrap(), MSI);
    assert_eq!(fs::read(&older).unwrap(), BETA_MSI);

    let runner = ReadingRunner::default();
    runner.exits.lock().unwrap().extend([0, 1603, 0]);
    let result = plan.run(&runner);
    assert_eq!(result.outcome, InstallOutcome::Failed { exit_code: 1603 });
    assert_eq!(
        *runner.seen.lock().unwrap(),
        [
            ("/x".to_owned(), MSI.to_vec()),
            ("/i".to_owned(), BETA_MSI.to_vec()),
            ("/i".to_owned(), MSI.to_vec()),
        ],
        "removal and fallback use 0.2.0, the downgrade 0.2.0-beta.1",
    );
    task.abort();
}

fn plan_properties(plan: &InstallPlan) -> Vec<MsiProperty> {
    match &plan.steps[1] {
        InstallStep::Install { properties, .. } => properties.clone(),
        InstallStep::Remove { .. } => Vec::new(),
    }
}
