//! The Docker Desktop migration behind the wizard (GH-57): detect, plan, run and resume, with
//! wisp-migrate doing the work exactly as `wisp migrate` does. It runs on its own thread, so
//! streaming and checksums never hold up the other services.

use std::{
    collections::BTreeSet,
    future::Future,
    path::{Path, PathBuf},
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::{info, warn};
use wisp_agent_proto::daemon::ApplyMode;
use wisp_core::{Config, Paths, config::ConfigError};
use wisp_engine::context::{
    self, ContextError, CredentialSwitch, DockerConfig, EnvOverrides, SaveOutcome, WISP_CONTEXT,
};
use wisp_ipc::{Client, ClientError, Endpoint, PeerInfo};
use wisp_migrate::{
    Engine, Host, MigrateError, Migration, Plan, Progress, Report, Selection, Space, StateFile,
    desktop::{self, DesktopDirs, Installation},
    endpoint::DESKTOP_LINUX_ENGINE,
    inventory::Inventory,
    notes::{self, ClientConfig, Note},
    plan::{ContainerAction, ImageAction, Scope},
    run::{ItemKind, ItemReport, Outcome, SkipReason, new_run_id},
    settings::{ConfigKey, SettingsPlan},
    stall::STALL_TIMEOUT,
    state::ItemStatus,
};
use wisp_platform::wsl::{self, DistroName};

/// Byte counts reach the window at most this often.
const BYTES_INTERVAL_MS: u64 = 100;

#[derive(Debug, Clone)]
pub struct MigrationOptions {
    pub source: Host,
    pub target: Host,
    /// Wisp's directories; the data directory holds the state file.
    pub paths: Paths,
    /// The engine's distro, whose disk's drive the space check reads.
    pub distro: DistroName,
    pub desktop: DesktopDirs,
    /// The docker CLI's config directory; `None` finds it as docker does.
    pub docker_config_dir: Option<PathBuf>,
    /// How long a source stream may send nothing before its item fails.
    pub stall_timeout: Duration,
    /// Free bytes on the drive of a path.
    pub free_bytes: fn(&Path) -> Option<u64>,
}

impl MigrationOptions {
    pub fn new(
        paths: &Paths,
        distro: &DistroName,
        docker_pipe: &str,
    ) -> Result<Self, MigrateError> {
        Ok(Self {
            source: DESKTOP_LINUX_ENGINE.parse()?,
            target: Host::named_pipe(docker_pipe),
            paths: paths.clone(),
            distro: distro.clone(),
            desktop: DesktopDirs::from_env(),
            docker_config_dir: None,
            stall_timeout: STALL_TIMEOUT,
            free_bytes: wisp_platform::disk::free_bytes,
        })
    }

    fn state_file(&self) -> StateFile {
        StateFile::in_data_dir(&self.paths.data_dir)
    }

    /// Read again for every check: `wisp disk move` can put the disk on another drive while
    /// the window is open (GH-187).
    fn free_bytes(&self) -> Option<u64> {
        (self.free_bytes)(&wsl::disk_dir(&self.paths, &self.distro))
    }

    fn docker_config_dir(&self) -> Result<PathBuf, ContextError> {
        match &self.docker_config_dir {
            Some(dir) => Ok(dir.clone()),
            None => context::docker_config_dir(),
        }
    }

    fn docker_config(&self) -> Option<DockerConfig> {
        let dir = self.docker_config_dir().ok()?;
        Some(context::ConfigFile::load(&dir).ok()?.config)
    }

    fn client_config(&self) -> ClientConfig {
        self.docker_config()
            .map(|config| {
                ClientConfig::from_parts(
                    config.creds_store.clone(),
                    config.current_context().map(str::to_owned),
                    &config.other,
                )
            })
            .unwrap_or_default()
    }
}

/// What the user picked in the wizard: image IDs, volume and container names, whether
/// settings move and whether config.json switches to `wincred`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Choices {
    pub images: BTreeSet<String>,
    pub volumes: BTreeSet<String>,
    pub containers: BTreeSet<String>,
    pub settings: bool,
    pub credentials: bool,
}

impl Choices {
    /// Picked names count as explicit, as `--image` and `--volume` do, so a dangling image,
    /// an anonymous volume or a volume in use is copied once the user ticks it. A volume in
    /// use is copied only if ticked itself, not because a ticked container needs it (GH-186).
    pub fn selection(&self) -> Selection {
        Selection {
            images: Scope::Only(self.images.clone()),
            volumes: Scope::Only(self.volumes.clone()),
            containers: Scope::Only(self.containers.clone()),
            in_use: Scope::Only(self.volumes.clone()),
            ..Selection::default()
        }
    }

    /// Ticked containers the plan cannot recreate, such as one whose volume in use is not
    /// ticked; the run reports them as skipped instead of leaving them out unseen.
    fn held_back(&self, plan: &Plan) -> Vec<ItemReport> {
        plan.containers
            .iter()
            .filter(|item| self.containers.contains(&item.container.name))
            .filter_map(|item| match &item.action {
                ContainerAction::Skip { reason } => {
                    Some((item, SkipReason::Container(reason.clone())))
                }
                ContainerAction::Recreate { .. } => None,
            })
            .filter(|(_, reason)| !reason.is_on_target())
            .map(|(item, reason)| ItemReport {
                kind: ItemKind::Container,
                name: item.container.name.clone(),
                outcome: Outcome::Skipped { reason },
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationCommand {
    /// Look for Docker Desktop's files, for the dashboard's offer.
    Probe,
    /// Read both engines and plan; `fresh` ignores what earlier runs recorded.
    Detect {
        fresh: bool,
    },
    Start(Choices),
    /// Plan and run again with the last choices; finished items are skipped.
    Retry,
    Cancel,
    UseWispContext,
}

#[derive(Debug)]
pub enum Unavailable {
    Desktop {
        installation: Option<Installation>,
        error: MigrateError,
    },
    Wisp {
        error: MigrateError,
    },
    /// The state of earlier runs is damaged or belongs to other engines.
    State {
        error: MigrateError,
    },
    Refused {
        error: MigrateError,
    },
}

#[derive(Debug)]
pub struct Review {
    pub plan: Plan,
    pub settings: Result<SettingsPlan, MigrateError>,
    pub free_bytes: Option<u64>,
    pub notes: Vec<Note>,
    pub installation: Option<Installation>,
    /// config.json names Docker Desktop's `desktop` credential helper.
    pub credentials: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem {
    pub kind: ItemKind,
    pub name: String,
    pub expected_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ItemProgress {
    Started {
        kind: ItemKind,
        name: String,
        expected_bytes: Option<u64>,
    },
    Bytes {
        kind: ItemKind,
        name: String,
        bytes: u64,
    },
    Finished {
        kind: ItemKind,
        name: String,
        outcome: Outcome,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error(transparent)]
    Read(#[from] MigrateError),
    #[error("cannot reach wispd: {0}")]
    Ipc(#[from] ClientError),
    #[error("cannot merge Docker Desktop's settings into Wisp's: {0}")]
    Merge(#[from] ConfigError),
}

#[derive(Debug)]
pub enum SettingsResult {
    Applied {
        changed: Vec<ConfigKey>,
        kept: Vec<ConfigKey>,
        restart: bool,
    },
    Failed(SettingsError),
}

#[derive(Debug)]
pub struct Finish {
    pub report: Report,
    pub settings: Option<SettingsResult>,
    pub credentials: Option<Result<CredentialSwitch, ContextError>>,
    pub notes: Vec<Note>,
}

impl Finish {
    pub fn settings_failed(&self) -> bool {
        matches!(self.settings, Some(SettingsResult::Failed(_)))
    }

    pub fn credentials_failed(&self) -> bool {
        matches!(self.credentials, Some(Err(_)))
    }

    /// Something the user picked did not reach Wisp, so a retry may still bring it.
    pub fn incomplete(&self) -> bool {
        self.report.failed() > 0
            || self.report.skipped() > 0
            || self.settings_failed()
            || self.credentials_failed()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(transparent)]
    Migrate(#[from] MigrateError),
    #[error("not enough free disk space: the migration needs up to {needed} bytes plus headroom")]
    NoSpace { needed: u64 },
}

#[derive(Debug)]
pub enum MigrationUpdate {
    Offer(bool),
    Detecting,
    Unavailable(Box<Unavailable>),
    Planned(Box<Review>),
    Running(Vec<WorkItem>),
    Progress(ItemProgress),
    Finished(Box<Finish>),
    Failed(RunError),
    Cancelled,
    ContextSwitched(Result<(), ContextError>),
}

pub type MigrationSink = Arc<dyn Fn(MigrationUpdate) + Send + Sync>;

/// Where the settings the migration moves go: wispd's config.
pub trait WispConfig {
    fn load(&self) -> impl Future<Output = Result<Config, SettingsError>>;
    fn save(&self, config: Config) -> impl Future<Output = Result<(), SettingsError>>;
}

pub struct IpcConfig {
    pub endpoint: Endpoint,
}

impl IpcConfig {
    async fn client(&self) -> Result<Client, ClientError> {
        Client::connect(&self.endpoint, PeerInfo::new("wisp-gui")).await
    }
}

impl WispConfig for IpcConfig {
    async fn load(&self) -> Result<Config, SettingsError> {
        Ok(self.client().await?.get_config().await?)
    }

    async fn save(&self, config: Config) -> Result<(), SettingsError> {
        Ok(self.client().await?.set_config(config).await?)
    }
}

/// Starts the service on its own thread; it ends when the returned sender is dropped.
pub fn spawn(
    options: MigrationOptions,
    endpoint: Endpoint,
    sink: MigrationSink,
) -> std::io::Result<UnboundedSender<MigrationCommand>> {
    let (commands, receiver) = unbounded_channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    thread::Builder::new()
        .name("wisp-gui-migrate".to_owned())
        .spawn(move || {
            runtime.block_on(run(options, IpcConfig { endpoint }, receiver, sink));
        })?;
    Ok(commands)
}

pub async fn run<C: WispConfig>(
    options: MigrationOptions,
    config: C,
    mut commands: UnboundedReceiver<MigrationCommand>,
    sink: MigrationSink,
) {
    let service = Service {
        options,
        config,
        sink,
    };
    let mut last: Option<Choices> = None;
    let mut fresh = false;
    while let Some(command) = commands.recv().await {
        match command {
            MigrationCommand::Probe => service.send(MigrationUpdate::Offer(service.offer())),
            MigrationCommand::Detect { fresh: wanted } => {
                fresh = wanted;
                service.send(MigrationUpdate::Detecting);
                service.send(match service.review(fresh).await {
                    Ok(review) => MigrationUpdate::Planned(Box::new(review)),
                    Err(unavailable) => MigrationUpdate::Unavailable(unavailable),
                });
            }
            MigrationCommand::Start(choices) => {
                last = Some(choices.clone());
                service.start(&choices, fresh, &mut commands).await;
                fresh = false;
            }
            MigrationCommand::Retry => match last.clone() {
                Some(choices) => service.start(&choices, false, &mut commands).await,
                None => warn!("retry without an earlier run"),
            },
            MigrationCommand::Cancel => {}
            MigrationCommand::UseWispContext => {
                service.send(MigrationUpdate::ContextSwitched(service.use_wisp_context()));
            }
        }
    }
}

struct Service<C> {
    options: MigrationOptions,
    config: C,
    sink: MigrationSink,
}

async fn inventory(host: &Host) -> Result<Inventory, MigrateError> {
    Engine::connect(host)?.inventory().await
}

fn settings_work(settings: &SettingsPlan) -> bool {
    !settings.daemon.is_empty() || settings.resources.apply
}

/// The items a run works on, in the order it takes them.
pub fn work_items(plan: &Plan) -> Vec<WorkItem> {
    let images = plan
        .images
        .iter()
        .filter(|item| !matches!(item.action, ImageAction::Skip { .. }))
        .map(|item| WorkItem {
            kind: ItemKind::Image,
            name: item.image.display_name(),
            expected_bytes: (item.action == ImageAction::Copy).then_some(item.image.size),
        });
    let volumes = plan.volumes_to_copy().map(|item| WorkItem {
        kind: ItemKind::Volume,
        name: item.volume.name.clone(),
        expected_bytes: item.volume.size,
    });
    let containers = plan.containers_to_recreate().map(|item| WorkItem {
        kind: ItemKind::Container,
        name: item.container.name.clone(),
        expected_bytes: None,
    });
    images.chain(volumes).chain(containers).collect()
}

impl<C: WispConfig> Service<C> {
    fn send(&self, update: MigrationUpdate) {
        (self.sink)(update);
    }

    /// Docker Desktop's files are there and no earlier run finished anything.
    fn offer(&self) -> bool {
        if desktop::detect(&self.options.desktop).is_none() {
            return false;
        }
        match self.options.state_file().load() {
            Ok(Some(state)) => !state
                .images
                .values()
                .map(|record| record.status)
                .chain(state.volumes.values().map(|record| record.status))
                .chain(state.containers.values().map(|record| record.status))
                .any(|status| status == ItemStatus::Done),
            Ok(None) | Err(_) => true,
        }
    }

    async fn review(&self, fresh: bool) -> Result<Review, Box<Unavailable>> {
        let installation = desktop::detect(&self.options.desktop);
        let source = match inventory(&self.options.source).await {
            Ok(source) => source,
            Err(error) => {
                return Err(Box::new(Unavailable::Desktop {
                    installation,
                    error,
                }));
            }
        };
        let target = inventory(&self.options.target)
            .await
            .map_err(|error| Box::new(Unavailable::Wisp { error }))?;
        let state = self
            .options
            .state_file()
            .open(&source.info.id, &target.info.id, fresh)
            .map_err(|error| Box::new(Unavailable::State { error }))?;
        let every_container = Selection {
            containers: Scope::All,
            ..Selection::default()
        };
        let plan = Plan::compute(&source, &target, &state, &every_container)
            .map_err(|error| Box::new(Unavailable::Refused { error }))?;
        Ok(Review {
            notes: notes::notes(&plan, &self.options.client_config()),
            plan,
            settings: self.options.desktop.settings_plan(),
            free_bytes: self.options.free_bytes(),
            installation,
            credentials: self
                .options
                .docker_config()
                .is_some_and(|config| context::uses_desktop_helper(&config)),
        })
    }

    async fn start(
        &self,
        choices: &Choices,
        fresh: bool,
        commands: &mut UnboundedReceiver<MigrationCommand>,
    ) {
        let mut run = pin!(self.migrate(choices, fresh));
        let result = loop {
            tokio::select! {
                result = &mut run => break Some(result),
                command = commands.recv() => match command {
                    Some(MigrationCommand::Cancel) | None => break None,
                    Some(other) => warn!(?other, "ignored while the migration runs"),
                },
            }
        };
        match result {
            Some(Ok(finish)) => self.send(MigrationUpdate::Finished(Box::new(finish))),
            Some(Err(error)) => {
                warn!(error = %error, "the migration stopped");
                self.send(MigrationUpdate::Failed(error));
            }
            None => {
                info!("migration cancelled; removing helper containers");
                self.remove_leftovers().await;
                self.send(MigrationUpdate::Cancelled);
            }
        }
    }

    async fn remove_leftovers(&self) {
        for host in [&self.options.source, &self.options.target] {
            let removed = match Engine::connect(host) {
                Ok(engine) => engine.remove_helpers().await,
                Err(error) => Err(error),
            };
            if let Err(error) = removed {
                warn!(error = %error, "cannot remove helpers; the next run removes them");
            }
        }
    }

    async fn migrate(&self, choices: &Choices, fresh: bool) -> Result<Finish, RunError> {
        let state_file = self.options.state_file();
        let _lock = state_file.lock()?;
        let source = Engine::connect(&self.options.source)?;
        let target = Engine::connect(&self.options.target)?;
        let source_inventory = source.inventory().await?;
        let target_inventory = target.inventory().await?;
        let state = state_file.open(&source_inventory.info.id, &target_inventory.info.id, fresh)?;
        let plan = Plan::compute(
            &source_inventory,
            &target_inventory,
            &state,
            &choices.selection(),
        )?;
        let space = Space {
            needed_bytes: plan.bytes_to_copy(),
            free_bytes: self.options.free_bytes(),
        };
        if !space.is_enough() {
            return Err(RunError::NoSpace {
                needed: space.needed_bytes,
            });
        }
        let held_back = choices.held_back(&plan);
        let mut work = work_items(&plan);
        work.extend(held_back.iter().map(|item| WorkItem {
            kind: item.kind,
            name: item.name.clone(),
            expected_bytes: None,
        }));
        self.send(MigrationUpdate::Running(work));
        for item in &held_back {
            self.send(MigrationUpdate::Progress(ItemProgress::Finished {
                kind: item.kind,
                name: item.name.clone(),
                outcome: item.outcome.clone(),
            }));
        }
        let mut migration = Migration {
            source: &source,
            target: &target,
            state_file: &state_file,
            state,
            run_id: new_run_id(),
            stall_timeout: self.options.stall_timeout,
        };
        let observer = Observer {
            sink: &self.sink,
            started: Instant::now(),
            last_bytes_ms: AtomicU64::new(0),
        };
        let mut report = migration
            .execute(&plan, &|progress| observer.observe(progress))
            .await?;
        report.items.extend(held_back);
        let settings = if choices.settings {
            self.apply_settings().await
        } else {
            None
        };
        let mut notes = notes::notes(&plan, &self.options.client_config());
        let credentials = choices.credentials.then(|| self.switch_credentials());
        if let Some(Ok(switched)) = &credentials
            && switched.changed()
        {
            let backup = match &switched.saved {
                SaveOutcome::Written { backup } => backup.clone(),
                SaveOutcome::Unchanged => None,
            };
            notes::credentials_switched(&mut notes, switched.registries.clone(), backup);
        }
        Ok(Finish {
            report,
            settings,
            credentials,
            notes,
        })
    }

    async fn apply_settings(&self) -> Option<SettingsResult> {
        let settings = match self.options.desktop.settings_plan() {
            Ok(settings) if settings_work(&settings) => settings,
            Ok(_) => return None,
            Err(error) => return Some(SettingsResult::Failed(error.into())),
        };
        let applied = async {
            let current = self.config.load().await?;
            let applied = settings.apply(&current)?;
            if !applied.changed.is_empty() {
                self.config.save(applied.config.clone()).await?;
            }
            Ok::<_, SettingsError>(applied)
        };
        Some(match applied.await {
            Ok(applied) => SettingsResult::Applied {
                restart: !applied.changed.is_empty() && applied.mode == ApplyMode::Restart,
                changed: applied.changed,
                kept: applied.kept,
            },
            Err(error) => SettingsResult::Failed(error),
        })
    }

    fn switch_credentials(&self) -> Result<CredentialSwitch, ContextError> {
        let switched = context::switch_desktop_helper(&self.options.docker_config_dir()?)?;
        info!(saved = ?switched.saved, "config.json uses wincred now");
        Ok(switched)
    }

    fn use_wisp_context(&self) -> Result<(), ContextError> {
        let dir = self.options.docker_config_dir()?;
        context::ensure_wisp_context(&dir)?;
        context::use_context(&dir, WISP_CONTEXT, &EnvOverrides::from_process())?;
        info!("docker uses the wisp context now");
        Ok(())
    }
}

struct Observer<'a> {
    sink: &'a MigrationSink,
    started: Instant,
    last_bytes_ms: AtomicU64,
}

impl Observer<'_> {
    fn observe(&self, progress: Progress<'_>) {
        let update = match progress {
            Progress::Started {
                kind,
                name,
                expected_bytes,
                ..
            } => ItemProgress::Started {
                kind,
                name: name.to_owned(),
                expected_bytes,
            },
            Progress::Bytes { kind, name, bytes } => {
                let now = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let last = self.last_bytes_ms.load(Ordering::Relaxed);
                if now.saturating_sub(last) < BYTES_INTERVAL_MS {
                    return;
                }
                self.last_bytes_ms.store(now, Ordering::Relaxed);
                ItemProgress::Bytes {
                    kind,
                    name: name.to_owned(),
                    bytes,
                }
            }
            Progress::Finished {
                kind,
                name,
                outcome,
            } => ItemProgress::Finished {
                kind,
                name: name.to_owned(),
                outcome: outcome.clone(),
            },
        };
        (self.sink)(MigrationUpdate::Progress(update));
    }
}
