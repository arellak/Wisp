use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Notify, watch},
    time::Instant,
};
use tracing::{info, warn};
use wisp_core::{Config, EngineState, ErrorCode, HasErrorCode, config::UpdatesConfig};
use wisp_ipc::{
    DowngradeUpdate, ErrorPayload, Event, EventBus, InstallUpdate, RollbackOffer, UpdateOffer,
    UpdatePhase, UpdateState,
};
use wisp_platform::EngineHost;
use wisp_update::{
    Arch, InstallPlan, InstallStep, Manifest, PendingUpdate, Releases, UpdateError, UpdateKind,
    VerifiedInstaller, Version,
    install::{InstallOutcome, MsiProperty},
    record::{self, InstallResult, unix_now},
    releases::verify_file,
};

use super::{HelperLauncher, UpdateDirs};
use crate::containers::RunningContainer;

pub type UpdateFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ErrorPayload>> + Send + 'a>>;

/// What the IPC handler calls.
pub trait UpdateApi: Send + Sync + 'static {
    fn state(&self) -> UpdateState;

    fn check(&self) -> Result<UpdateState, ErrorPayload>;

    fn install(&self, params: InstallUpdate) -> UpdateFuture<'_, ()>;

    fn downgrade(&self, params: DowngradeUpdate) -> Result<(), ErrorPayload>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// No automatic check runs sooner after wispd started.
    pub startup_delay: Duration,
    /// The next automatic check after a failed one.
    pub retry: Duration,
    /// Lets the IPC reply go out before wispd exits for msiexec.
    pub exit_delay: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            startup_delay: Duration::from_secs(2 * 60),
            retry: Duration::from_secs(60 * 60),
            exit_delay: Duration::from_millis(500),
        }
    }
}

/// The MSI properties a downgrade passes, so the reinstall keeps the user's choices.
pub type InstallChoices = Arc<dyn Fn(&Config) -> Vec<MsiProperty> + Send + Sync>;

pub struct UpdateService<H> {
    engine: Arc<H>,
    releases: Result<Arc<dyn Releases>, String>,
    config: watch::Receiver<Config>,
    running: watch::Receiver<Vec<RunningContainer>>,
    dirs: UpdateDirs,
    restart: PathBuf,
    launcher: Arc<dyn HelperLauncher>,
    shutdown: Arc<Notify>,
    events: EventBus,
    choices: InstallChoices,
    timing: Timing,
    current: Version,
    state: watch::Sender<UpdateState>,
    inner: Mutex<Inner>,
    trigger: Notify,
    /// Wakes the health watch when a check, install or downgrade ends: an engine failure
    /// it skipped meanwhile still offers the downgrade (GH-189).
    idle: Notify,
}

#[derive(Default)]
struct Inner {
    offer: Option<Offer>,
    /// The update whose engine has not passed a health check yet.
    pending: Option<PendingUpdate>,
    busy: bool,
    retry_at: Option<Instant>,
}

#[derive(Clone)]
struct Offer {
    manifest: Manifest,
    verified: VerifiedInstaller,
}

#[derive(Debug, Serialize, Deserialize)]
struct Checked {
    checked_at: u64,
}

pub struct Parts<H> {
    pub engine: Arc<H>,
    /// `Err` holds why this wispd does not update itself.
    pub releases: Result<Arc<dyn Releases>, String>,
    pub config: watch::Receiver<Config>,
    pub running: watch::Receiver<Vec<RunningContainer>>,
    pub dirs: UpdateDirs,
    /// The installed wispd that the helper starts again.
    pub restart: PathBuf,
    pub launcher: Arc<dyn HelperLauncher>,
    pub shutdown: Arc<Notify>,
    pub events: EventBus,
    pub choices: InstallChoices,
    pub timing: Timing,
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

fn conflict(message: impl Into<String>) -> ErrorPayload {
    ErrorPayload::new(ErrorCode::Conflict, message)
}

impl<H: EngineHost> UpdateService<H> {
    pub fn new(parts: Parts<H>, current: Version) -> Arc<Self> {
        let checked_at = read_checked(&parts.dirs);
        let phase = initial_phase(&parts.releases, &parts.config.borrow().updates);
        Arc::new(Self {
            engine: parts.engine,
            releases: parts.releases,
            config: parts.config,
            running: parts.running,
            dirs: parts.dirs,
            restart: parts.restart,
            launcher: parts.launcher,
            shutdown: parts.shutdown,
            events: parts.events,
            choices: parts.choices,
            timing: parts.timing,
            state: watch::Sender::new(UpdateState {
                current: current.to_string(),
                checked_at,
                reboot_required: None,
                phase,
            }),
            current,
            inner: Mutex::default(),
            trigger: Notify::new(),
            idle: Notify::new(),
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<UpdateState> {
        self.state.subscribe()
    }

    fn phase(&self) -> UpdatePhase {
        self.state.borrow().phase.clone()
    }

    fn set_phase(&self, phase: UpdatePhase) {
        self.state.send_modify(|state| state.phase = phase);
        self.events
            .publish(Event::Update(Box::new(self.state.borrow().clone())));
    }

    fn checked(&self) {
        let at = unix_now();
        self.state.send_modify(|state| state.checked_at = Some(at));
        lock(&self.inner).retry_at = None;
        let bytes = serde_json::to_vec(&Checked { checked_at: at }).unwrap_or_default();
        if let Err(e) = std::fs::create_dir_all(&self.dirs.root)
            .and_then(|()| std::fs::write(self.dirs.checked(), bytes))
        {
            warn!(error = %e, "cannot record the update check");
        }
    }

    fn fail(&self, error: &UpdateError, what: &str) {
        if error.is_rejection() {
            warn!(error = %error, "{what}: rejected");
        } else {
            warn!(error = %error, "{what}");
        }
        lock(&self.inner).retry_at = Some(Instant::now() + self.timing.retry);
        self.set_phase(UpdatePhase::Failed {
            code: error.code(),
            message: error.to_string(),
        });
    }

    /// Checks on schedule until wispd exits; also finishes an install from before the restart.
    pub async fn run(self: Arc<Self>) {
        self.clone().resume();
        let started = Instant::now();
        let mut config = self.config.clone();
        loop {
            let settings = config.borrow_and_update().updates.clone();
            self.follow_settings(&settings);
            let due = self.next_check(&settings, started);
            tokio::select! {
                () = async {
                    match due {
                        Some(due) => tokio::time::sleep_until(due).await,
                        None => std::future::pending().await,
                    }
                } => self.check_once().await,
                () = self.trigger.notified() => self.check_once().await,
                changed = config.changed() => if changed.is_err() {
                    return;
                },
            }
        }
    }

    fn follow_settings(&self, settings: &UpdatesConfig) {
        match self.phase() {
            UpdatePhase::Idle | UpdatePhase::Failed { .. } if !settings.check => {
                self.set_phase(initial_phase(&self.releases, settings));
            }
            UpdatePhase::Disabled { .. } if self.releases.is_ok() && settings.check => {
                self.set_phase(UpdatePhase::Idle);
            }
            _ => {}
        }
    }

    fn next_check(&self, settings: &UpdatesConfig, started: Instant) -> Option<Instant> {
        if self.releases.is_err() || !settings.check {
            return None;
        }
        let earliest = started + self.timing.startup_delay;
        let due = match lock(&self.inner).retry_at {
            Some(retry) => retry,
            None => {
                let checked_at = self.state.borrow().checked_at.unwrap_or(0);
                let next = checked_at.saturating_add(settings.interval.as_secs());
                Instant::now() + Duration::from_secs(next.saturating_sub(unix_now()))
            }
        };
        Some(due.max(earliest))
    }

    fn begin_check(&self) -> bool {
        let mut inner = lock(&self.inner);
        let blocked = matches!(
            self.phase(),
            UpdatePhase::Installing { .. } | UpdatePhase::RollbackOffered(_),
        );
        if inner.busy || blocked {
            return false;
        }
        inner.busy = true;
        true
    }

    fn end_busy(&self) {
        lock(&self.inner).busy = false;
        self.idle.notify_one();
    }

    async fn check_once(&self) {
        let Ok(releases) = self.releases.clone() else {
            return;
        };
        if !self.begin_check() {
            lock(&self.inner).retry_at = Some(Instant::now() + self.timing.retry);
            return;
        }
        self.set_phase(UpdatePhase::Checking);
        let channel = self.config.borrow().updates.channel;
        let latest = blocking(move || releases.latest(channel)).await;
        match latest {
            Err(e) => self.fail(&e, "the update check failed"),
            Ok(manifest) if !wisp_update::is_newer(&manifest.version, &self.current) => {
                info!(latest = %manifest.version, "Wisp is up to date");
                self.checked();
                self.set_phase(UpdatePhase::Idle);
            }
            Ok(manifest) => self.download(manifest).await,
        }
        self.end_busy();
    }

    async fn download(&self, manifest: Manifest) {
        let Ok(releases) = self.releases.clone() else {
            return;
        };
        info!(version = %manifest.version, "an update is available");
        self.set_phase(UpdatePhase::Downloading {
            version: manifest.version.to_string(),
        });
        let installer = match manifest.installer(Arch::current()) {
            Ok(installer) => installer.clone(),
            Err(e) => return self.fail(&e, "the update has no installer for this PC"),
        };
        let dir = self.dirs.downloads();
        match blocking(move || releases.download(&installer, &dir)).await {
            Ok(verified) => {
                self.checked();
                let offer = Offer { manifest, verified };
                self.set_phase(UpdatePhase::Available(offer_view(&offer)));
                lock(&self.inner).offer = Some(offer);
                self.prune_downloads();
            }
            Err(e) => self.fail(&e, "the update download failed"),
        }
    }

    /// Removes packages that are neither offered nor needed for a downgrade.
    fn prune_downloads(&self) {
        let keep: Vec<PathBuf> = {
            let inner = lock(&self.inner);
            inner
                .offer
                .iter()
                .map(|offer| offer.verified.path.clone())
                .chain(inner.pending.iter().map(|pending| pending.msi.clone()))
                .collect()
        };
        let Ok(entries) = std::fs::read_dir(self.dirs.downloads()) else {
            return;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.is_file()
                && !keep.contains(&path)
                && let Err(e) = std::fs::remove_file(&path)
            {
                warn!(error = %e, path = %path.display(), "cannot remove an old download");
            }
        }
    }

    async fn install_offer(&self, params: InstallUpdate) -> Result<(), ErrorPayload> {
        let offer = self.claim_offer(&params.version)?;
        let result = self.install_claimed(&offer, params.stop_containers).await;
        if result.is_err() {
            self.end_busy();
        }
        result
    }

    fn claim_offer(&self, version: &str) -> Result<Offer, ErrorPayload> {
        let mut inner = lock(&self.inner);
        let Some(offer) = inner.offer.clone() else {
            return Err(ErrorPayload::new(
                ErrorCode::NotFound,
                "no update is ready to install",
            ));
        };
        if offer.manifest.version.to_string() != version {
            return Err(conflict(format!(
                "the update ready to install is {}, not {version}",
                offer.manifest.version,
            )));
        }
        if inner.busy {
            return Err(ErrorPayload::new(
                ErrorCode::EngineBusy,
                "an update check or install is running",
            ));
        }
        inner.busy = true;
        Ok(offer)
    }

    async fn install_claimed(
        &self,
        offer: &Offer,
        stop_containers: bool,
    ) -> Result<(), ErrorPayload> {
        let running = self.running_containers();
        if running > 0 && !stop_containers {
            return Err(conflict(format!(
                "{running} container(s) are running; they stop with the engine during the update",
            )));
        }
        let verified = offer.verified.clone();
        if let Err(e) = blocking(move || verified.recheck()).await {
            lock(&self.inner).offer = None;
            let _ = std::fs::remove_file(&offer.verified.path);
            self.fail(&e, "the downloaded update changed");
            return Err(ErrorPayload::from_error(&e));
        }
        let version = offer.manifest.version.clone();
        self.set_phase(UpdatePhase::Installing {
            version: version.to_string(),
        });
        let was_running = self.engine.state() == EngineState::Running;
        if let Err(e) = self.engine.stop().await {
            self.set_phase(UpdatePhase::Available(offer_view(offer)));
            return Err(ErrorPayload::from_error(&e));
        }
        let pending = PendingUpdate {
            kind: UpdateKind::Upgrade,
            from: self.current.clone(),
            to: version.clone(),
            msi: offer.verified.path.clone(),
            installer: offer.verified.installer.clone(),
            engine_was_running: was_running,
            started_at: unix_now(),
            reboot_required: false,
        };
        let plan = self.plan(
            &version,
            vec![InstallStep::Install {
                msi: offer.verified.path.clone(),
                installer: offer.verified.installer.clone(),
                properties: Vec::new(),
            }],
            None,
        );
        if let Err(e) = self.hand_over(&pending, &plan) {
            self.set_phase(UpdatePhase::Available(offer_view(offer)));
            if was_running {
                self.restart_engine();
            }
            return Err(e);
        }
        Ok(())
    }

    fn running_containers(&self) -> usize {
        if self.engine.state() == EngineState::Running {
            self.running.borrow().len()
        } else {
            0
        }
    }

    fn plan(
        &self,
        version: &Version,
        steps: Vec<InstallStep>,
        fallback: Option<InstallStep>,
    ) -> InstallPlan {
        InstallPlan {
            version: version.to_string(),
            wait_for_pid: Some(std::process::id()),
            steps,
            fallback,
            restart: self.restart.clone(),
            log_dir: self.dirs.logs(),
            result: self.dirs.result(),
        }
    }

    /// Records the update, starts the helper and lets wispd exit.
    fn hand_over(&self, pending: &PendingUpdate, plan: &InstallPlan) -> Result<(), ErrorPayload> {
        let failed = |e: &dyn std::fmt::Display| {
            ErrorPayload::new(ErrorCode::Io, format!("cannot start the update: {e}"))
        };
        record::remove(&self.dirs.result()).map_err(|e| failed(&e))?;
        pending.save(&self.dirs.pending()).map_err(|e| failed(&e))?;
        if let Err(e) = self.launcher.launch(plan, &self.dirs) {
            let _ = record::remove(&self.dirs.pending());
            return Err(failed(&e));
        }
        info!(from = %pending.from, to = %pending.to, "wispd exits for the update");
        let shutdown = self.shutdown.clone();
        let delay = self.timing.exit_delay;
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            shutdown.notify_one();
        });
        Ok(())
    }

    fn restart_engine(&self) {
        let engine = self.engine.clone();
        tokio::spawn(async move {
            if let Err(e) = engine.start().await {
                warn!(error = %e, "the engine did not start again");
            }
        });
    }

    fn start_downgrade(self: &Arc<Self>, params: DowngradeUpdate) -> Result<(), ErrorPayload> {
        let (pending, message) = {
            let mut inner = lock(&self.inner);
            let UpdatePhase::RollbackOffered(offer) = self.phase() else {
                return Err(ErrorPayload::new(
                    ErrorCode::NotFound,
                    "no downgrade is offered",
                ));
            };
            if offer.version != params.version {
                return Err(conflict(format!(
                    "the offered downgrade is to {}, not {}",
                    offer.version, params.version,
                )));
            }
            let Some(pending) = inner.pending.clone() else {
                return Err(ErrorPayload::new(
                    ErrorCode::NotFound,
                    "no downgrade is offered",
                ));
            };
            if inner.busy {
                return Err(ErrorPayload::new(
                    ErrorCode::EngineBusy,
                    "an update check or install is running",
                ));
            }
            inner.busy = true;
            (pending, offer.message)
        };
        self.set_phase(UpdatePhase::Downloading {
            version: pending.from.to_string(),
        });
        let service = self.clone();
        tokio::spawn(async move {
            if let Err(e) = service.downgrade_to(&pending).await {
                warn!(error = %e, "the downgrade failed");
                service.set_phase(UpdatePhase::RollbackOffered(RollbackOffer {
                    version: pending.from.to_string(),
                    message: format!("{message}. The downgrade failed: {}", e.message),
                }));
                service.end_busy();
            }
        });
        Ok(())
    }

    async fn downgrade_to(&self, failed: &PendingUpdate) -> Result<(), ErrorPayload> {
        let releases = self
            .releases
            .clone()
            .map_err(|reason| ErrorPayload::new(ErrorCode::UpdateUnavailable, reason))?;
        let version = failed.from.clone();
        let dir = self.dirs.downloads();
        let current = failed.clone();
        let older = blocking(move || {
            let cached = |e: &dyn std::fmt::Display| {
                UpdateError::InvalidManifest(format!(
                    "the package of {} is no longer in the update cache ({e}); reinstall {} from the release page",
                    current.to, current.from,
                ))
            };
            verify_file(&current.msi, &current.installer).map_err(|e| cached(&e))?;
            let manifest = releases.release(&version)?;
            let installer = manifest.installer(Arch::current())?.clone();
            let older = releases.download(&installer, &dir)?;
            if older.path == current.msi {
                return Err(cached(&"the earlier package has the same file name"));
            }
            verify_file(&current.msi, &current.installer).map_err(|e| cached(&e))?;
            Ok(older)
        })
        .await
        .map_err(|e| ErrorPayload::from_error(&e))?;
        self.set_phase(UpdatePhase::Installing {
            version: failed.from.to_string(),
        });
        if let Err(e) = self.engine.stop().await {
            warn!(error = %e, "the engine did not stop before the downgrade");
        }
        let properties = (self.choices)(&self.config.borrow());
        let pending = PendingUpdate {
            kind: UpdateKind::Downgrade,
            from: self.current.clone(),
            to: failed.from.clone(),
            msi: older.path.clone(),
            installer: older.installer.clone(),
            engine_was_running: true,
            started_at: unix_now(),
            reboot_required: false,
        };
        let plan = self.plan(
            &failed.from,
            vec![
                InstallStep::Remove {
                    msi: failed.msi.clone(),
                },
                InstallStep::Install {
                    msi: older.path.clone(),
                    installer: older.installer.clone(),
                    properties: properties.clone(),
                },
            ],
            Some(InstallStep::Install {
                msi: failed.msi.clone(),
                installer: failed.installer.clone(),
                properties,
            }),
        );
        self.hand_over(&pending, &plan)
    }

    /// Picks up after the helper restarted wispd.
    fn resume(self: Arc<Self>) {
        let result = match InstallResult::load(&self.dirs.result()) {
            Ok(result) => result,
            Err(e) => {
                warn!(error = %e, "cannot read the last install result");
                None
            }
        };
        let _ = record::remove(&self.dirs.result());
        let rebooting = result
            .as_ref()
            .is_some_and(|result| result.outcome == InstallOutcome::RebootRequired);
        if let Some(result) = &result
            && !result.outcome.installed()
        {
            warn!(version = %result.version, outcome = %result.outcome, "the update was not installed");
            self.set_phase(UpdatePhase::Failed {
                code: ErrorCode::UpdateUnavailable,
                message: format!(
                    "Wisp {} was not installed: {}. The msiexec log is in {}",
                    result.version,
                    result.outcome,
                    result.log_dir.display(),
                ),
            });
        }
        let pending = match PendingUpdate::load(&self.dirs.pending()) {
            Ok(pending) => pending,
            Err(e) => {
                warn!(error = %e, "cannot read the pending update");
                None
            }
        };
        let Some(mut pending) = pending else {
            if let Some(result) = result.filter(|_| rebooting) {
                self.reboot_required(&result.version);
            }
            return;
        };
        if rebooting && !pending.reboot_required {
            pending.reboot_required = true;
            if let Err(e) = pending.save(&self.dirs.pending()) {
                warn!(error = %e, "cannot record that the update waits for a restart");
            }
        }
        if rebooting || (pending.reboot_required && pending.to != self.current) {
            self.reboot_required(&pending.to.to_string());
        }
        if pending.to != self.current {
            if pending.reboot_required {
                info!(to = %pending.to, "the update takes effect once Windows restarts");
                lock(&self.inner).pending = Some(pending);
                return;
            }
            info!(to = %pending.to, "the update did not take effect");
            let _ = record::remove(&self.dirs.pending());
            return;
        }
        match pending.kind {
            UpdateKind::Downgrade => {
                info!(version = %pending.to, "downgraded");
                let _ = record::remove(&self.dirs.pending());
                self.prune_downloads();
            }
            UpdateKind::Upgrade => {
                info!(from = %pending.from, "updated; waiting for the engine's health check");
                lock(&self.inner).pending = Some(pending.clone());
                tokio::spawn(self.watch_health(pending));
            }
        }
    }

    fn reboot_required(&self, version: &str) {
        warn!(%version, "the update needs a restart of Windows to finish");
        self.state
            .send_modify(|state| state.reboot_required = Some(version.to_owned()));
        self.events
            .publish(Event::Update(Box::new(self.state.borrow().clone())));
    }

    /// The first engine start after an update decides: running confirms it, a failure offers
    /// the downgrade. A later successful start withdraws the offer. A failure while a check,
    /// install or downgrade runs is looked at again once that has ended.
    async fn watch_health(self: Arc<Self>, pending: PendingUpdate) {
        let mut states = self.engine.subscribe();
        if pending.engine_was_running {
            self.restart_engine();
        }
        let mut changed = true;
        loop {
            let state = states.borrow_and_update().clone();
            match state {
                EngineState::Running => {
                    info!(version = %pending.to, "the engine passed its health check after the update");
                    lock(&self.inner).pending = None;
                    if let Err(e) = record::remove(&self.dirs.pending()) {
                        warn!(error = %e, "cannot remove the pending update");
                    }
                    if matches!(self.phase(), UpdatePhase::RollbackOffered(_)) {
                        self.set_phase(UpdatePhase::Idle);
                    }
                    self.prune_downloads();
                    return;
                }
                EngineState::Failed { message, .. }
                    if !lock(&self.inner).busy
                        && (changed
                            || !matches!(self.phase(), UpdatePhase::RollbackOffered(_))) =>
                {
                    warn!(%message, "the engine failed after the update; offering the downgrade");
                    self.set_phase(UpdatePhase::RollbackOffered(RollbackOffer {
                        version: pending.from.to_string(),
                        message,
                    }));
                }
                _ => {}
            }
            changed = tokio::select! {
                result = states.changed() => {
                    if result.is_err() {
                        return;
                    }
                    true
                }
                () = self.idle.notified() => false,
            };
        }
    }
}

impl<H: EngineHost> UpdateApi for Arc<UpdateService<H>> {
    fn state(&self) -> UpdateState {
        self.state.borrow().clone()
    }

    fn check(&self) -> Result<UpdateState, ErrorPayload> {
        if let Err(reason) = &self.releases {
            return Err(ErrorPayload::new(
                ErrorCode::UpdateUnavailable,
                reason.clone(),
            ));
        }
        match self.phase() {
            UpdatePhase::Installing { .. } => {
                return Err(ErrorPayload::new(
                    ErrorCode::EngineBusy,
                    "an update is being installed",
                ));
            }
            UpdatePhase::RollbackOffered(_) => {
                return Err(conflict(
                    "the engine failed after the last update; downgrade or start the engine first",
                ));
            }
            UpdatePhase::Checking | UpdatePhase::Downloading { .. } => {}
            _ if !lock(&self.inner).busy => {
                self.set_phase(UpdatePhase::Checking);
                self.trigger.notify_one();
            }
            _ => {}
        }
        Ok(UpdateApi::state(self))
    }

    fn install(&self, params: InstallUpdate) -> UpdateFuture<'_, ()> {
        Box::pin(self.install_offer(params))
    }

    fn downgrade(&self, params: DowngradeUpdate) -> Result<(), ErrorPayload> {
        self.start_downgrade(params)
    }
}

fn initial_phase(
    releases: &Result<Arc<dyn Releases>, String>,
    settings: &UpdatesConfig,
) -> UpdatePhase {
    match releases {
        Err(reason) => UpdatePhase::Disabled {
            reason: reason.clone(),
        },
        Ok(_) if !settings.check => UpdatePhase::Disabled {
            reason: "automatic checks are off (updates.check = false)".to_owned(),
        },
        Ok(_) => UpdatePhase::Idle,
    }
}

fn offer_view(offer: &Offer) -> UpdateOffer {
    UpdateOffer {
        version: offer.manifest.version.to_string(),
        notes: offer.manifest.notes.clone(),
        size: offer.verified.installer.size,
        min_distro_version: offer.manifest.min_distro_version.to_string(),
    }
}

fn read_checked(dirs: &UpdateDirs) -> Option<u64> {
    let bytes = std::fs::read(dirs.checked()).ok()?;
    serde_json::from_slice::<Checked>(&bytes)
        .ok()
        .map(|checked| checked.checked_at)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, UpdateError> + Send + 'static,
) -> Result<T, UpdateError> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|e| {
        Err(UpdateError::Http {
            url: String::new(),
            message: format!("the update task ended: {e}"),
        })
    })
}
