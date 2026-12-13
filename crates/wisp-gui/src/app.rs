use std::{
    cell::Cell,
    env,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, mpsc::sync_channel},
    thread,
    time::Duration,
};

use slint::{CloseRequestResponse, ComponentHandle, ModelRc, PhysicalPosition, PhysicalSize};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    watch,
};
use tracing::{debug, warn};
use wisp_core::{Config, EngineState, Paths, config::WindowGeometry};
use wisp_doctor::Target;
use wisp_ipc::{DEFAULT_DOCKER_PIPE, Endpoint, EndpointError, GuiPage, InstanceArgs};
use wisp_platform::wsl::DistroName;

use crate::{
    services::{
        Command, DaemonLauncher, DiskAction, EngineAction, IpcOptions, Sink, TroubleshootCommand,
        Update,
        compose::{self, ComposeCli, ComposeCommand, ComposeOptions, TokioRunner},
        docker::{
            self, ActionOptions, ActionUpdate, BollardApi, ContainerSignal, DetailCommand,
            DetailOptions, FeedOptions, Hooks, Request, files::explorer::Shown,
        },
        folder, ipc,
        migration::{self as migration_service, MigrationCommand, MigrationOptions},
        terminal::TerminalLauncher,
        troubleshoot,
    },
    state::{
        LogModel, StoreContext,
        bindings::Requests,
        migration, navigation, settings, store,
        window::{GeometryPolicy, WindowSnapshot, capture_geometry, restore_geometry},
    },
    ui::{AppWindow, CheckFix, DashboardData, EnginePhase, Folder, Page, TroubleshootData},
};

const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const SAVE_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
pub enum GuiError {
    #[error(transparent)]
    Endpoint(#[from] EndpointError),
    #[error("cannot create the window: {0}")]
    Platform(#[from] slint::PlatformError),
    #[error("cannot start the IPC thread: {0}")]
    Runtime(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct Options {
    pub paths: Paths,
    pub endpoint: Option<String>,
    pub docker_pipe: String,
    pub start_daemon: bool,
    pub page: Option<GuiPage>,
    pub distro: DistroName,
}

impl Options {
    /// What a wispd started by the app needs to serve the same instance (GH-194).
    pub fn instance(&self) -> InstanceArgs {
        InstanceArgs {
            endpoint: self.endpoint.clone(),
            docker_pipe: (self.docker_pipe != DEFAULT_DOCKER_PIPE)
                .then(|| self.docker_pipe.clone()),
            distro: (self.distro != DistroName::default()).then(|| self.distro.to_string()),
        }
    }
}

pub fn run(options: Options) -> Result<(), GuiError> {
    let config_file = options.paths.config_file();
    let config = match Config::load(&config_file) {
        Ok(loaded) => loaded.config,
        Err(error) => {
            warn!(error = %error, "cannot read the config, using defaults");
            Config::default()
        }
    };
    let endpoint = match &options.endpoint {
        Some(name) => Endpoint::named(name)?,
        None => Endpoint::for_current_user()?,
    };
    let install_dir = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(ToOwned::to_owned));
    let context = StoreContext {
        endpoint: endpoint.to_string(),
        docker_pipe: options.docker_pipe.clone(),
        config_file: config_file.clone(),
        logs_dir: options.paths.logs_dir(),
        downloads_dir: downloads_dir(&options.paths.logs_dir()),
        diag_dir: options.paths.diag_dir(),
        install_dir: install_dir.clone(),
    };
    let target = Target {
        endpoint: endpoint.clone(),
        docker_pipe: options.docker_pipe.clone(),
        distro: options.distro.clone(),
        paths: options.paths.clone(),
        client: "wisp-gui",
    };

    let (troubleshoot_sender, troubleshoot_commands) = unbounded_channel();
    let (request_sender, requests) = unbounded_channel();
    let (detail_sender, detail_commands) = unbounded_channel();
    let (compose_sender, compose_commands) = unbounded_channel();
    let (commands, command_receiver) = unbounded_channel();
    let settings_sender = commands.clone();
    let send: Requests = Rc::new(move |request| {
        let sent = match request {
            Request::Detail(command) => detail_sender.send(command).is_ok(),
            Request::Compose(command) => compose_sender.send(command).is_ok(),
            Request::Settings(request) => settings_sender.send(Command::from(request)).is_ok(),
            request => request_sender.send(request).is_ok(),
        };
        if !sent {
            warn!("the services thread has stopped");
        }
    });
    let folders = Folders {
        logs: context.logs_dir.clone(),
        diagnostics: context.diag_dir.clone(),
    };
    let app = build_window(&config, &context, &send)?;
    crate::state::volumes::backups::bind(
        &app,
        options.paths.state_dir(),
        options.instance() == InstanceArgs::default() && env::var_os("WISP_HOME").is_none(),
    );
    if let Some(page) = options.page {
        app.set_page(navigation::ui_page(page));
    }
    let registries = crate::state::registry::bind(&app);
    let tty = crate::state::terminal::bind(&app);
    let terminal = TerminalLauncher::detect(&options.paths, &options.docker_pipe);
    let files = crate::state::files::bind(&app, context.downloads_dir.clone(), terminal.clone());
    let explorer = Arc::new(Shown::default());
    let closing = watch_close(&app);
    start_migration(&app, &options, &endpoint);
    crate::tools::bind(&app, options.paths.clone());

    let launcher = install_dir
        .filter(|_| options.start_daemon)
        .and_then(|dir| DaemonLauncher::next_to(&dir, options.instance()));
    let builds = crate::state::builds::bind(&app, &options.paths.state_dir());
    let compose = ComposeCli::detect(&options.paths, &options.docker_pipe);
    spawn_services(
        IpcOptions {
            endpoint,
            launcher,
            config_file,
            retry_interval: RETRY_INTERVAL,
        },
        &options.docker_pipe,
        Channels {
            commands: commands.clone(),
            ipc: command_receiver,
            requests,
            registries,
            detail: detail_commands,
            files,
            explorer: explorer.clone(),
            tty,
            compose: compose_commands,
            troubleshoot: troubleshoot_commands,
            builds,
        },
        terminal,
        compose,
        target,
        ui_sink(&app, context),
    )?;
    wire_callbacks(&app, &commands);
    wire_pages(
        &app,
        &Senders {
            commands: commands.clone(),
            troubleshoot: troubleshoot_sender,
        },
        folders,
    );

    let ran = app.run();
    explorer.release();
    ran?;

    if let Some(geometry) = closing.get()
        && config.ui.window != Some(geometry)
    {
        save_window(&commands, geometry);
    }
    Ok(())
}

pub fn build_window(
    config: &Config,
    context: &StoreContext,
    requests: &Requests,
) -> Result<AppWindow, GuiError> {
    let app = AppWindow::new()?;
    app.set_show_gallery(cfg!(debug_assertions));
    store::bind(&app, config, context, requests);
    if cfg!(debug_assertions) {
        app.set_sample_log_lines(sample_log_lines());
    }
    if let Some(geometry) = restore_geometry(config.ui.window, GeometryPolicy::default()) {
        let window = app.window();
        window.set_size(PhysicalSize::new(geometry.width, geometry.height));
        window.set_position(PhysicalPosition::new(geometry.x, geometry.y));
    }
    Ok(app)
}

pub fn sample_log_lines() -> ModelRc<crate::ui::LogLine> {
    let model = LogModel::new(16);
    model.push_batch(
        [
            "INFO  wispd: wispd started",
            "INFO  wispd::engine: starting the wisp distro",
            "WARN  wispd::engine: dockerd is slow to answer, still waiting",
            "INFO  wispd::engine: engine running",
            "ERROR wispd::relay: client disconnected during a hijacked stream",
        ]
        .map(String::from),
    );
    ModelRc::from(Rc::new(model))
}

fn watch_close(app: &AppWindow) -> Rc<Cell<Option<WindowGeometry>>> {
    let closing = Rc::new(Cell::new(None));
    let weak = app.as_weak();
    let slot = closing.clone();
    app.window().on_close_requested(move || {
        if let Some(app) = weak.upgrade() {
            let window = app.window();
            let position = window.position();
            let size = window.size();
            slot.set(capture_geometry(WindowSnapshot {
                x: position.x,
                y: position.y,
                width: size.width,
                height: size.height,
                maximized: window.is_maximized(),
                minimized: window.is_minimized(),
            }));
        }
        CloseRequestResponse::HideWindow
    });
    closing
}

/// `%USERPROFILE%\Downloads`, where a saved container log goes.
fn downloads_dir(fallback: &std::path::Path) -> PathBuf {
    env::var_os("USERPROFILE")
        .filter(|home| !home.is_empty())
        .map_or_else(
            || fallback.to_owned(),
            |home| PathBuf::from(home).join("Downloads"),
        )
}

fn ui_sink(app: &AppWindow, context: StoreContext) -> Sink {
    let weak = app.as_weak();
    let context = Arc::new(context);
    Arc::new(move |update| {
        let weak = weak.clone();
        let context = context.clone();
        if let Err(error) = slint::invoke_from_event_loop(move || {
            if let Some(app) = weak.upgrade() {
                store::apply(&app, &context, update);
            }
        }) {
            debug!(error = %error, "the window is gone, dropping an update");
        }
    })
}

struct Channels {
    commands: UnboundedSender<Command>,
    ipc: UnboundedReceiver<Command>,
    registries: tokio::sync::mpsc::Receiver<crate::state::registry::Job>,
    requests: UnboundedReceiver<Request>,
    detail: UnboundedReceiver<DetailCommand>,
    files: UnboundedReceiver<crate::state::files::Job>,
    explorer: Arc<Shown>,
    tty: tokio::sync::mpsc::Receiver<docker::tty::Attach>,
    compose: UnboundedReceiver<ComposeCommand>,
    troubleshoot: UnboundedReceiver<TroubleshootCommand>,
    builds: UnboundedReceiver<crate::state::builds::Job>,
}

/// Runs the wispd client, the Docker feed, the action service, the container detail service and
/// the compose service on one background thread. All but the wispd client follow the engine state that wispd
/// reports, so they only talk to the Docker API while the engine runs.
fn spawn_services(
    options: IpcOptions,
    docker_pipe: &str,
    channels: Channels,
    terminal: TerminalLauncher,
    compose: ComposeCli,
    target: Target,
    sink: Sink,
) -> Result<(), GuiError> {
    let (engine_running, running) = watch::channel(false);
    let ipc_sink: Sink = {
        let sink = sink.clone();
        Arc::new(move |update| {
            if let Update::Connection(connection) = &update {
                let now = connection.engine() == Some(&EngineState::Running);
                engine_running.send_if_modified(|was| std::mem::replace(was, now) != now);
            }
            sink(update);
        })
    };
    let api = match BollardApi::for_pipe(docker_pipe) {
        Ok(api) => Some(api),
        Err(error) => {
            warn!(error = %error, "cannot use the Docker API, the resource lists stay empty");
            None
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (signal_sender, signals) = unbounded_channel();
    let feed_sink: Sink = {
        let sink = sink.clone();
        Arc::new(move |update| {
            if let Update::Resources(changes) = &update {
                for signal in changes.iter().filter_map(ContainerSignal::from_change) {
                    let _ = signal_sender.send(signal);
                }
            }
            sink(update);
        })
    };
    let Channels {
        commands: trim,
        ipc: receiver,
        registries,
        requests,
        detail,
        files,
        explorer,
        tty,
        compose: compose_commands,
        troubleshoot: troubleshoot_commands,
        builds,
    } = channels;
    let registry = crate::services::registry::Client::new(&target.paths, docker_pipe);
    let buildx = crate::services::builds::Buildx::new(&target.paths, docker_pipe, TokioRunner);
    let prune = trim.clone();
    let engine = trim.clone();
    thread::Builder::new()
        .name("wisp-gui-ipc".to_owned())
        .spawn(move || {
            runtime.block_on(async move {
                let hooks = Hooks {
                    after_prune: Box::new(move || {
                        let _ = trim.send(Command::TrimDisk);
                    }),
                    open_terminal: Box::new(move |target| {
                        terminal.launch(target).map_err(|error| error.to_string())
                    }),
                    start_engine: Box::new(move || {
                        let _ = engine.send(Command::Engine(EngineAction::Start));
                    }),
                };
                let actions = actions(api.clone(), requests, running.clone(), sink.clone(), hooks);
                let tty = docker::tty::run(api.clone(), tty);
                let files = crate::state::files::run(api.clone(), files, explorer);
                let details = {
                    let (api, running, sink) = (api.clone(), running.clone(), sink.clone());
                    async move {
                        if let Some(api) = api {
                            let options = DetailOptions::default();
                            docker::detail_service::run(
                                api, options, detail, signals, running, sink,
                            )
                            .await;
                        }
                    }
                };
                let compose = compose::service::run(
                    TokioRunner,
                    compose,
                    ComposeOptions::default(),
                    compose_commands,
                    running.clone(),
                    sink.clone(),
                );
                let builds = crate::state::builds::run(buildx, builds, running.clone(), prune);
                let troubleshoot = troubleshoot::run(target, troubleshoot_commands, sink.clone());
                let feed = async move {
                    if let Some(api) = api {
                        docker::feed::run(api, FeedOptions::default(), running, feed_sink).await;
                    }
                };
                tokio::join!(
                    ipc::run(options, receiver, ipc_sink),
                    crate::state::registry::run(registry, registries),
                    feed,
                    actions,
                    details,
                    files,
                    tty,
                    compose,
                    troubleshoot,
                    builds,
                );
            });
        })?;
    Ok(())
}

async fn actions(
    api: Option<BollardApi>,
    mut requests: UnboundedReceiver<Request>,
    running: watch::Receiver<bool>,
    sink: Sink,
    hooks: Hooks,
) {
    match api {
        Some(api) => {
            let options = ActionOptions::default();
            docker::actions::run(api, options, requests, running, sink, hooks).await;
        }
        None => {
            while requests.recv().await.is_some() {
                sink(Update::Action(ActionUpdate::Failed {
                    title: "The Docker API is not available".to_owned(),
                    message: "See the GUI log for details.".to_owned(),
                }));
            }
        }
    }
}

fn wire_callbacks(app: &AppWindow, commands: &UnboundedSender<Command>) {
    let send = |command: fn() -> Command| {
        let commands = commands.clone();
        move || {
            if commands.send(command()).is_err() {
                warn!("the IPC thread has stopped");
            }
        }
    };
    app.on_retry_connection(send(|| Command::Reconnect));
    app.on_start_engine(send(|| Command::Engine(EngineAction::Start)));
    app.on_stop_engine(send(|| Command::Engine(EngineAction::Stop)));
    crate::state::update::bind(app, commands);
}

struct Senders {
    commands: UnboundedSender<Command>,
    troubleshoot: UnboundedSender<TroubleshootCommand>,
}

impl Senders {
    fn command(&self, command: Command) {
        if self.commands.send(command).is_err() {
            warn!("the IPC thread has stopped");
        }
    }

    fn troubleshoot(&self, command: TroubleshootCommand) {
        if self.troubleshoot.send(command).is_err() {
            warn!("the troubleshoot service has stopped");
        }
    }
}

struct Folders {
    logs: PathBuf,
    diagnostics: PathBuf,
}

/// Follows the visible page: only the dashboard keeps wispd's metrics sampler running, and
/// the health checks run on the first visit to Troubleshoot.
fn page_shown(app: &AppWindow, senders: &Senders, page: Page) {
    let browser = app.global::<crate::ui::VolumeBrowserState>();
    if page != Page::Volumes && !browser.get_volume().is_empty() {
        browser.invoke_reset();
    }
    let dashboard = page == Page::Dashboard;
    senders.command(Command::WatchMetrics(dashboard));
    if dashboard {
        senders.troubleshoot(TroubleshootCommand::ProbeDockerDesktop);
    }
    let doctor = app.global::<TroubleshootData>().get_doctor();
    if page == Page::Troubleshoot && !doctor.ran && !doctor.running {
        senders.troubleshoot(TroubleshootCommand::RunChecks);
    }
    if page == Page::Settings {
        settings::refresh_startup(app);
        if app.get_engine().phase == EnginePhase::Running {
            senders.troubleshoot(TroubleshootCommand::ReadDistroRelease);
        }
    }
}

fn wire_pages(app: &AppWindow, senders: &Senders, folders: Folders) {
    let senders = Rc::new(Senders {
        commands: senders.commands.clone(),
        troubleshoot: senders.troubleshoot.clone(),
    });
    page_shown(app, &senders, app.get_page());
    let on = senders.clone();
    let window = app.as_weak();
    app.on_page_changed(move |page| {
        if let Some(app) = window.upgrade() {
            page_shown(&app, &on, page);
        }
    });

    let dashboard = app.global::<DashboardData>();
    let on = senders.clone();
    dashboard.on_restart_engine(move || on.command(Command::Engine(EngineAction::Restart)));
    let on = senders.clone();
    dashboard.on_trim_disk(move || on.command(Command::Disk(DiskAction::Trim)));
    let on = senders.clone();
    dashboard.on_compact_disk(move || on.command(Command::Disk(DiskAction::Compact)));

    let troubleshoot = app.global::<TroubleshootData>();
    let on = senders.clone();
    troubleshoot.on_run_checks(move || on.troubleshoot(TroubleshootCommand::RunChecks));
    let on = senders.clone();
    troubleshoot.on_create_bundle(move || on.troubleshoot(TroubleshootCommand::CreateBundle));
    let on = senders.clone();
    troubleshoot.on_restart_engine(move || on.command(Command::Engine(EngineAction::Restart)));
    let on = senders.clone();
    troubleshoot.on_restart_daemon(move || on.command(Command::RestartDaemon));
    let on = senders.clone();
    troubleshoot.on_reset_settings(move || on.command(Command::ResetSettings));
    let on = senders.clone();
    troubleshoot.on_erase_engine(move |reinstall, confirmation| {
        on.command(Command::EraseEngine {
            reinstall,
            confirmation: confirmation.to_string(),
        });
    });
    let on = senders.clone();
    troubleshoot.on_fix(move |fix| match fix {
        CheckFix::UseContext => on.troubleshoot(TroubleshootCommand::UseWispContext),
        CheckFix::StartDaemon => on.command(Command::Reconnect),
        CheckFix::RestartEngine => on.command(Command::Engine(EngineAction::Restart)),
        CheckFix::None => {}
    });
    troubleshoot.on_open_folder(move |which| {
        let dir = match which {
            Folder::Logs => &folders.logs,
            Folder::Diagnostics => &folders.diagnostics,
        };
        if let Err(error) = folder::open(dir) {
            warn!(error = %error, dir = %dir.display(), "cannot open the folder");
        }
    });
}

fn start_migration(app: &AppWindow, options: &Options, endpoint: &Endpoint) {
    let migration_options =
        match MigrationOptions::new(&options.paths, &options.distro, &options.docker_pipe) {
            Ok(migration_options) => migration_options,
            Err(error) => {
                warn!(error = %error, "the Docker Desktop migration is not available");
                return;
            }
        };
    let wizard = migration::SharedWizard::default();
    let sink = migration::sink(app, wizard.clone());
    match migration_service::spawn(migration_options, endpoint.clone(), sink) {
        Ok(commands) => {
            let _ = commands.send(MigrationCommand::Probe);
            migration::bind(app, wizard, commands);
        }
        Err(error) => warn!(error = %error, "cannot start the migration thread"),
    }
}

fn save_window(commands: &UnboundedSender<Command>, geometry: WindowGeometry) {
    let (done, saved) = sync_channel(1);
    if commands
        .send(Command::SaveWindow { geometry, done })
        .is_ok()
        && saved.recv_timeout(SAVE_WAIT).is_err()
    {
        warn!("saving the window geometry timed out");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaving_volumes_resets_the_open_browser() {
        use slint::platform::{
            Platform, WindowAdapter,
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        };
        struct Headless;
        impl Platform for Headless {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        let app = AppWindow::new().unwrap();
        let browser = app.global::<crate::ui::VolumeBrowserState>();
        browser.set_volume("data".into());
        let reset = Rc::new(Cell::new(false));
        let seen = reset.clone();
        browser.on_reset(move || seen.set(true));
        let (commands, _commands) = unbounded_channel();
        let (troubleshoot, _checks) = unbounded_channel();
        let senders = Senders {
            commands,
            troubleshoot,
        };
        page_shown(&app, &senders, Page::Volumes);
        assert!(!reset.get());
        page_shown(&app, &senders, Page::Networks);
        assert!(reset.get());
    }

    fn options(endpoint: Option<&str>, docker_pipe: &str, distro: &str) -> Options {
        Options {
            paths: Paths::under(PathBuf::from("home"), PathBuf::from("resources")),
            endpoint: endpoint.map(str::to_owned),
            docker_pipe: docker_pipe.to_owned(),
            start_daemon: true,
            page: None,
            distro: DistroName::new(distro).unwrap(),
        }
    }

    /// GH-194.
    #[test]
    fn a_daemon_started_by_the_app_serves_its_instance() {
        let custom = options(
            Some("wisp-test-review"),
            "wisp-test-review",
            "wisp-test-review",
        );
        assert_eq!(
            custom.instance().to_args(),
            [
                "--endpoint",
                "wisp-test-review",
                "--docker-pipe",
                "wisp-test-review",
                "--distro",
                "wisp-test-review",
            ],
        );
        let normal = options(None, DEFAULT_DOCKER_PIPE, DistroName::default().as_str());
        assert!(normal.instance().to_args().is_empty());
    }
}
