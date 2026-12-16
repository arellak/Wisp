#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod containers;
#[cfg(windows)]
mod context;
mod daemon;
mod disk;
mod docker;
mod domains;
mod file_events;
mod gui;
mod idle;
mod metrics;
mod reclaim;
mod resources;
mod running;
mod telemetry;
mod tray;
mod udp;
mod update;

use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use clap::Parser;
use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};
use tracing::{error, info, warn};
use wisp_core::{
    Config, Paths,
    logging::{self, LevelFilter, LogApp, LogOptions},
};
use wisp_engine::{
    GpuRewriter, HostNamesRewriter, IsolationRewriter, IsolationRules, PathRewriter,
    RequestRewriter, RewriterChain, WslClientRewriter,
    relay::{EngineUpstream, Relay, Upstream},
};
use wisp_ipc::{Client, Endpoint, EventBus, Instance, Listener, PeerInfo, Server, ShowGui, Topic};
use wisp_platform::{
    EngineHost,
    engine::{AgentSettings, CarrierConnector, HostGateway, Supervisor, Timeouts},
    wsl::{DistroName, MountRoot, SharedHostPaths, WslBackend, WslBackendConfig, WslHostPaths},
};

use crate::{
    containers::{DockerContainers, RestartMemo},
    daemon::{Daemon, publish_engine_states, sync_daemon_settings},
    disk::{DiskApi, DiskService, TRIM_INTERVAL, spawn_maintenance},
    file_events::{BindGate, FileEventBridge},
    gui::{ExeLauncher, GuiControl, OpenGui, STARTUP_GRACE},
    idle::IdleMonitor,
    metrics::{DiskSampler, History, MetricsMonitor, WindowsHost},
    resources::{ResourceMonitor, ResourceState},
    tray::TraySources,
    update::{ExeHelper, Parts, Timing, UpdateApi, UpdateDirs, UpdateService},
};

#[cfg(windows)]
fn default_pipe_allowed(args: &Args, config: &Config, custom_home: bool) -> bool {
    config.docker.serve_default_pipe && normal_instance(args, custom_home)
}

fn normal_instance(args: &Args, custom_home: bool) -> bool {
    !custom_home
        && args.docker_pipe.is_none()
        && args.endpoint.is_none()
        && args.distro.is_none()
        && args.distro_bundle.is_none()
}

#[cfg(windows)]
fn serve_docker<U: Upstream>(
    args: &Args,
    relay: Arc<Relay<U>>,
    config: &Config,
) -> Vec<JoinHandle<()>> {
    use wisp_ipc::docker_pipe::{DEFAULT_DOCKER_PIPE, DockerPipeListener};

    let name = args.docker_pipe.as_deref().unwrap_or(DEFAULT_DOCKER_PIPE);
    let primary = match DockerPipeListener::bind(name) {
        Ok(listener) => listener,
        Err(e) => {
            error!(error = %e, "the Docker API is not available");
            return Vec::new();
        }
    };
    let mut tasks = vec![tokio::spawn(docker::serve_pipe(
        primary,
        relay.clone(),
        false,
    ))];
    if wisp_core::policy::current().disable_wsl_bridge {
        info!("machine policy turns off the pipe for the WSL bridge");
    } else {
        match DockerPipeListener::bind(&wisp_ipc::wsl_docker_pipe(name)) {
            Ok(listener) => tasks.push(tokio::spawn(docker::serve_pipe(
                listener,
                relay.clone(),
                true,
            ))),
            Err(e) => warn!(error = %e, "the pipe for the WSL bridge is not available"),
        }
    }
    let custom_home = std::env::var_os("WISP_HOME").is_some();
    context::maintain(
        config.docker.manage_context,
        name,
        !normal_instance(args, custom_home),
    );
    if default_pipe_allowed(args, config, custom_home) {
        // First-instance creation is the ownership check. A separate probe could race Docker Desktop.
        match DockerPipeListener::bind("docker_engine") {
            Ok(listener) => tasks.push(tokio::spawn(docker::serve_pipe(listener, relay, false))),
            Err(e) => {
                warn!(error = %e, "optional docker_engine pipe unavailable, keeping wisp_engine")
            }
        }
    }
    tasks
}

#[cfg(not(windows))]
fn serve_docker<U: Upstream>(
    _args: &Args,
    _relay: Arc<Relay<U>>,
    _config: &Config,
) -> Vec<JoinHandle<()>> {
    warn!("the Docker API relay needs Windows named pipes");
    Vec::new()
}

#[cfg(all(test, windows))]
#[test]
fn the_default_pipe_requires_opt_in_and_a_normal_instance() {
    let args = Args::default();
    let mut config = Config::default();
    assert!(!default_pipe_allowed(&args, &config, false));
    config.docker.serve_default_pipe = true;
    assert!(default_pipe_allowed(&args, &config, false));
    assert!(!default_pipe_allowed(&args, &config, true));
    for option in ["--endpoint", "--docker-pipe", "--distro", "--distro-bundle"] {
        let custom = Args::parse_from(["wispd", option, "wisp-test-custom"]);
        assert!(!default_pipe_allowed(&custom, &config, false));
    }
}

#[derive(Default, Parser)]
#[command(version, about = "Wisp host daemon")]
struct Args {
    /// Open the Wisp app; when wispd is already running, ask it to
    #[arg(long)]
    show: bool,
    /// Start as Windows does at login: tray only, and only while general.start_at_login is on
    #[arg(long, conflicts_with = "show")]
    background: bool,
    /// Serve the control endpoint under this name instead of the per-user default
    #[arg(long, env = "WISP_IPC_ENDPOINT", hide = true)]
    endpoint: Option<String>,
    /// Manage this WSL distro instead of `wisp`; must be a disposable `wisp-test-*` distro
    #[arg(long, env = "WISP_DISTRO", hide = true)]
    distro: Option<String>,
    /// Install the engine from this distro tarball instead of the bundled one
    #[arg(long, env = "WISP_DISTRO_BUNDLE", hide = true)]
    distro_bundle: Option<PathBuf>,
    /// Serve the Docker API on \\.\pipe\<name> instead of wisp_engine
    #[arg(long, env = "WISP_DOCKER_PIPE", hide = true)]
    docker_pipe: Option<String>,
    /// Require the new daemon and a matching set of private profile endpoints.
    #[arg(long, hide = true)]
    fast_profile: bool,
    /// Require a matching disposable profile when launched by its CLI.
    #[arg(long, hide = true, requires = "fast_profile")]
    fast_ephemeral: bool,
    /// Require support for a preformatted disk before installing an engine.
    #[arg(
        long,
        hide = true,
        requires = "fast_profile",
        conflicts_with = "fast_ephemeral"
    )]
    fast_disk: bool,
    /// Carry out an update plan: run msiexec, then start the installed wispd (GH-60)
    #[arg(long, value_name = "PLAN", hide = true, conflicts_with_all = ["show", "background"])]
    apply_update: Option<PathBuf>,
}

impl Args {
    fn isolated(&self) -> bool {
        wisp_ipc::isolated_task_profile(
            self.distro.as_deref().unwrap_or_default(),
            self.endpoint.as_deref(),
            self.docker_pipe.as_deref().unwrap_or_default(),
            std::env::var_os("WISP_HOME").is_some_and(|home| !home.is_empty()),
        )
    }

    /// What a wisp-gui started by this wispd needs to talk to the same instance (GH-194).
    fn instance(&self) -> wisp_ipc::InstanceArgs {
        wisp_ipc::InstanceArgs {
            endpoint: self.endpoint.clone(),
            docker_pipe: self.docker_pipe.clone(),
            distro: self.distro.clone(),
        }
    }
}

#[cfg(test)]
#[test]
fn a_started_gui_gets_the_instance_of_wispd() {
    let args = Args::parse_from([
        "wispd",
        "--endpoint",
        "wisp-test-review",
        "--docker-pipe",
        "wisp-test-review",
        "--distro",
        "wisp-test-review",
    ]);
    assert_eq!(
        args.instance().to_args(),
        [
            "--endpoint",
            "wisp-test-review",
            "--docker-pipe",
            "wisp-test-review",
            "--distro",
            "wisp-test-review",
        ],
    );
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let fast = args
        .distro
        .as_deref()
        .is_some_and(|name| DistroName::new(name).is_ok_and(|distro| distro.is_fast()));
    anyhow::ensure!(
        (!fast && !args.fast_profile) || (args.fast_profile && args.isolated()),
        "the fast daemon requires its private home, distro, control endpoint and Docker pipe",
    );
    let paths = Paths::from_env()?;
    if args.fast_profile {
        anyhow::ensure!(
            args.fast_ephemeral == (wisp_core::paths::fast_ephemeral_mib()? != 0)
                && args.fast_disk == wisp_core::paths::fast_disk(),
            "use the matching Fast client and storage setting",
        );
        paths.fast_home(
            args.distro.as_deref().unwrap_or_default(),
            std::env::var("WISP_FAST_EGRESS").ok().as_deref() == Some("1"),
        )?;
    }
    let _ = wisp_platform::working_dir::leave_exe_dir();
    paths
        .ensure()
        .with_context(|| format!("cannot create {}", paths.data_dir.display()))?;
    let _log = logging::init(LogOptions {
        app: if args.apply_update.is_some() {
            LogApp::Updater
        } else {
            LogApp::Daemon
        },
        dir: Some(paths.logs_dir()),
        stderr: !args.background,
        default_level: LevelFilter::INFO,
    })?;
    logging::log_panics();
    if let Some(plan) = &args.apply_update {
        return update::apply(plan);
    }
    // A release wispd has no console: an error that ends it must reach the log file.
    let result = run(&paths, &args).await;
    if let Err(e) = &result {
        error!(error = %format_args!("{e:#}"), "wispd stopped on an error");
    }
    result
}

async fn run(paths: &Paths, args: &Args) -> anyhow::Result<()> {
    wisp_platform::machine_policy::install().context("read Wisp machine policy")?;
    wisp_core::policy::current().check_wsl()?;
    if args.background && !login_start_wanted(paths, args) {
        return Ok(());
    }
    let endpoint = match &args.endpoint {
        Some(name) => Endpoint::named(name)?,
        None => Endpoint::for_current_user()?,
    };
    match wisp_ipc::acquire(&endpoint, PeerInfo::new("wispd")).await? {
        Instance::Primary(listener) => serve(listener, paths, args).await,
        Instance::Secondary(client) => {
            hand_over(&client, args.show).await;
            Ok(())
        }
    }
}

async fn hand_over(client: &Client, show: bool) {
    info!(
        version = %client.server().server.version,
        "wispd is already running",
    );
    if show && let Err(e) = client.show_gui(ShowGui::default()).await {
        warn!(error = %e, "the running wispd could not show its window");
    }
}

/// A login start from a `Run` entry the user turned off by editing config.toml removes the
/// entry instead of starting. A config.toml that does not load is no reason to remove it.
fn login_start_wanted(paths: &Paths, args: &Args) -> bool {
    let wanted = match Config::load(&paths.config_file()) {
        Ok(loaded) => loaded.config.general.start_at_login,
        Err(e) => {
            error!(error = %e, "cannot load the settings for the login start");
            true
        }
    };
    if !wanted {
        info!("general.start_at_login is off; not starting at login");
        if let Some(entry) = autostart::for_current_exe(args) {
            autostart::repair(&entry, false);
        }
    }
    wanted
}

/// Only the installed wispd of a normal instance updates itself: an update replaces the
/// install in `%LOCALAPPDATA%\Wisp\bin`, never a development or test build.
fn update_releases(paths: &Paths, args: &Args) -> Result<Arc<dyn wisp_update::Releases>, String> {
    let custom_home = std::env::var_os("WISP_HOME").is_some_and(|home| !home.is_empty());
    let exe = std::env::current_exe().ok();
    updates_allowed(custom_home, args, exe.as_deref(), &paths.bin_dir())?;
    if !cfg!(windows) {
        return Err("updates install an MSI and need Windows".to_owned());
    }
    let key = wisp_update::UpdateKey::embedded().map_err(|e| e.to_string())?;
    Ok(Arc::new(wisp_update::GithubReleases::new(key)))
}

fn updates_allowed(
    custom_home: bool,
    args: &Args,
    exe: Option<&std::path::Path>,
    bin_dir: &std::path::Path,
) -> Result<(), String> {
    if custom_home
        || args.endpoint.is_some()
        || args.distro.is_some()
        || args.distro_bundle.is_some()
        || args.docker_pipe.is_some()
    {
        return Err("updates are off for a test instance".to_owned());
    }
    let exe_dir = exe
        .and_then(|exe| exe.parent())
        .and_then(|dir| std::fs::canonicalize(dir).ok());
    let installed = std::fs::canonicalize(bin_dir).ok();
    if exe_dir.is_none() || exe_dir != installed {
        return Err(format!(
            "this wispd does not run from the installed location {}",
            bin_dir.display(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn only_the_installed_wispd_of_a_normal_instance_may_update() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("Wisp").join("bin");
    let moved = root.path().join("Downloads");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&moved).unwrap();
    let normal = Args::parse_from(["wispd"]);
    let installed = bin.join("wispd.exe");
    assert_eq!(
        updates_allowed(false, &normal, Some(&installed), &bin),
        Ok(()),
    );
    let dotted = bin.join("..").join("bin").join("wispd.exe");
    assert_eq!(updates_allowed(false, &normal, Some(&dotted), &bin), Ok(()));

    let moved_error = updates_allowed(false, &normal, Some(&moved.join("wispd.exe")), &bin);
    assert!(moved_error.unwrap_err().contains("installed location"));
    assert!(updates_allowed(false, &normal, None, &bin).is_err());
    let missing = root.path().join("gone");
    assert!(updates_allowed(false, &normal, Some(&missing.join("wispd.exe")), &missing).is_err());

    let test_error = "updates are off for a test instance";
    assert_eq!(
        updates_allowed(true, &normal, Some(&installed), &bin).unwrap_err(),
        test_error,
    );
    for flags in [
        ["--endpoint", "wisp-test-update"],
        ["--docker-pipe", "wisp-test-update"],
        ["--distro", "wisp-test-update"],
        ["--distro-bundle", "wisp-test-update.tar.gz"],
    ] {
        let args = Args::parse_from(["wispd", flags[0], flags[1]]);
        assert_eq!(
            updates_allowed(false, &args, Some(&installed), &bin).unwrap_err(),
            test_error,
            "{flags:?}",
        );
    }
}

/// The choices of the options page, read again so a downgrade's reinstall keeps them.
fn install_choices(config: &Config) -> Vec<wisp_update::install::MsiProperty> {
    use wisp_update::install::MsiProperty;
    let uses_wisp = wisp_engine::context::docker_config_dir()
        .and_then(|dir| wisp_engine::context::ConfigFile::load(&dir))
        .is_ok_and(|file| file.config.current_context() == Some("wisp"));
    vec![
        MsiProperty::flag("WISP_AUTOSTART", config.general.start_at_login),
        MsiProperty::flag("WISP_USE_CONTEXT", uses_wisp),
    ]
}

fn backend_config(paths: &Paths, args: &Args) -> anyhow::Result<WslBackendConfig> {
    let distro = match &args.distro {
        Some(name) => DistroName::new(name)?,
        None => DistroName::default(),
    };
    let mut config = WslBackendConfig::new(distro, paths)?;
    if args.fast_profile {
        let mib = wisp_core::paths::fast_ephemeral_mib()?;
        if mib != 0 {
            config
                .agent_args
                .extend(["--fast-ephemeral-mib".to_owned(), mib.to_string()]);
        }
    }
    if let Some(bundle) = &args.distro_bundle {
        config.bundle = std::path::absolute(bundle)?;
    }
    Ok(config)
}

/// `engine.start_at_login`, or containers with a restart policy that ran when wispd last saw the
/// engine and would come back with it (`engine.keep_running_with_restart_policies`, #37).
fn eager_start_reason(config: &Config, memo: &RestartMemo) -> Option<&'static str> {
    if config.engine.start_at_login {
        Some("engine.start_at_login")
    } else if config.engine.keep_running_with_restart_policies
        && memo.restart_policy_containers() > 0
    {
        Some("containers with a restart policy were running")
    } else {
        None
    }
}

async fn serve(listener: Listener, paths: &Paths, args: &Args) -> anyhow::Result<()> {
    let config_path = paths.config_file();
    let loaded = Config::load(&config_path)?;
    for key in &loaded.unknown_keys {
        warn!(key, "ignoring unknown config key");
    }
    let timeouts = Timeouts {
        ready: loaded.config.engine.start_timeout,
        ..Timeouts::default()
    };
    let config = Arc::new(watch::Sender::new(loaded.config));
    let login_entry =
        autostart::for_current_exe(args).map(|entry| autostart::follow(entry, config.subscribe()));
    let backend_config = backend_config(paths, args)?;
    let distro = backend_config.distro.clone();
    let connector = CarrierConnector::with_source({
        let config = config.subscribe();
        let isolated_network = distro.is_fast();
        move || {
            let mut settings = AgentSettings::from_config(&config.borrow());
            if isolated_network {
                settings.host_gateway = false;
            }
            settings
        }
    });
    let backend = WslBackend::new(backend_config, connector);
    let disk = Arc::new(backend.disk());
    let engine = Arc::new(Supervisor::new(backend, timeouts));
    let events = EventBus::new();
    let publisher = publish_engine_states(engine.subscribe(), events.clone());
    let memo = RestartMemo::new(paths.state_dir());
    let eager = eager_start_reason(&config.borrow(), &memo);
    let start_engine = {
        let engine = engine.clone();
        async move {
            let state = engine.refresh().await;
            info!(state = %state, "engine state detected");
            if let Some(reason) = eager {
                info!(reason, "starting the engine with wispd");
                if let Err(e) = engine.start().await {
                    warn!(error = %e, "the engine did not start");
                }
            }
        }
    };
    let host_paths = SharedHostPaths::new(
        WslHostPaths::new(MountRoot::default(), distro.as_str())
            .with_drive_probe(wisp_platform::drives::drive_state),
    );
    let mount_root = tokio::spawn(docker::follow_mount_root(
        engine.subscribe(),
        distro.clone(),
        host_paths.clone(),
    ));
    let bind_gate = BindGate::default();
    let file_events = tokio::spawn(
        FileEventBridge::new(
            engine.clone(),
            config.subscribe(),
            host_paths.clone(),
            bind_gate.clone(),
        )
        .run(),
    );
    let upstream = EngineUpstream::new(engine.clone(), {
        let config = config.subscribe();
        move || docker::start_policy(&config.borrow())
    });
    let lazy_starts = upstream.starts();
    let slow_start = upstream.slow_start();
    // The WSL helpers run outside the private Docker network. Forwarding to
    // their loopback could connect to a different engine or distro.
    let shared_network = !distro.is_fast();
    let host_names = HostNamesRewriter::new({
        let config = config.subscribe();
        move || shared_network && config.borrow().docker.inject_host_docker_internal
    })
    .with_gateway({
        let engine = engine.clone();
        move || {
            engine
                .control()
                .map_or(HostGateway::Configured, |control| control.host_gateway())
        }
    });
    let mut rewriters: Vec<Arc<dyn RequestRewriter>> = vec![
        Arc::new(PathRewriter::new(host_paths.clone())),
        Arc::new(bind_gate.create_rewriter(host_paths)),
        Arc::new(host_names),
        Arc::new(GpuRewriter),
    ];
    let policy = wisp_core::policy::current();
    let isolation = IsolationRules {
        deny_privileged: policy.deny_privileged_containers,
        deny_host_namespaces: policy.deny_host_namespaces,
        deny_engine_socket: policy.deny_engine_socket_mounts,
    };
    if isolation.any() {
        info!(?isolation, "machine policy restricts container isolation");
        rewriters.push(Arc::new(IsolationRewriter(isolation)));
    }
    let wsl_rewriters = std::iter::once(Arc::new(WslClientRewriter) as Arc<dyn RequestRewriter>)
        .chain(rewriters.iter().cloned())
        .collect();
    let relay = Arc::new(
        Relay::new(upstream, Arc::new(RewriterChain::new(rewriters)))
            .with_wsl_client_rewriter(Arc::new(RewriterChain::new(wsl_rewriters)))
            .with_start_gate(Arc::new(bind_gate)),
    );
    let udp = shared_network.then(|| {
        tokio::spawn(udp::run(
            engine.clone(),
            distro.clone(),
            config.subscribe(),
            relay.activity(),
        ))
    });
    let domains = shared_network.then(|| {
        tokio::spawn(domains::run(
            engine.clone(),
            distro,
            config.subscribe(),
            relay.activity(),
        ))
    });
    let disk = Arc::new(DiskService::new(engine.clone(), disk, relay.activity()));
    let upkeep = spawn_maintenance(disk.clone(), TRIM_INTERVAL);
    let containers = DockerContainers::new(engine.clone());
    let counts = containers.count.clone();
    let running = containers.subscribe();
    let follower = tokio::spawn(
        running::RunningFollower::new(engine.clone(), containers.running.clone()).run(),
    );
    let shutdown = Arc::new(Notify::new());
    let updates = UpdateService::new(
        Parts {
            engine: engine.clone(),
            releases: update_releases(paths, args),
            config: config.subscribe(),
            running: running.clone(),
            dirs: UpdateDirs::new(&paths.data_dir),
            restart: paths.bin_dir().join(update::DAEMON_EXE),
            launcher: Arc::new(ExeHelper),
            shutdown: shutdown.clone(),
            events: events.clone(),
            choices: Arc::new(install_choices),
            timing: Timing::default(),
        },
        wisp_update::current_version()?,
    );
    let update_task = tokio::spawn(updates.clone().run());
    let idle = IdleMonitor::new(
        engine.clone(),
        relay.activity(),
        containers,
        config.subscribe(),
        Some(memo),
    )
    .trim_before_stop(disk.clone() as Arc<dyn DiskApi>);
    let pause = idle.pause();
    let idle_stops = idle.stops();
    let idle = tokio::spawn(idle.run());
    let activity = relay.activity();
    let docker = serve_docker(args, relay, &config.borrow());
    anyhow::ensure!(
        !args.fast_profile || !docker.is_empty(),
        "could not bind the private Fast Docker endpoint",
    );
    let daemon_sync = sync_daemon_settings(engine.clone(), config.subscribe());
    let resource_state = Arc::new(ResourceState::default());
    let resources = tokio::spawn(
        ResourceMonitor::new(
            engine.clone(),
            config.subscribe(),
            resource_state.clone(),
            events.clone(),
            activity.clone(),
        )
        .run(),
    );
    let history = Arc::new(History::default());
    let metrics = tokio::spawn(
        MetricsMonitor::new(
            engine.clone(),
            events.clone(),
            history.clone(),
            WindowsHost::default(),
        )
        .with_disk(disk.clone() as Arc<dyn DiskSampler>)
        .run(),
    );
    let launcher = ExeLauncher::next_to_current_exe(args.instance());
    let (backup_failed_tx, backup_failed) = tokio::sync::watch::channel(None);
    let backups = launcher
        .as_ref()
        .filter(|_| {
            !docker.is_empty() && normal_instance(args, std::env::var_os("WISP_HOME").is_some())
        })
        .map(|launcher| {
            launcher.schedule_backups(paths.state_dir(), engine.subscribe(), backup_failed_tx)
        });
    let gui: Arc<dyn OpenGui> = GuiControl::new(events.clone(), launcher, STARTUP_GRACE);
    let tray = tray::spawn(
        engine.clone(),
        gui.clone(),
        shutdown.clone(),
        config.subscribe(),
        TraySources {
            docker_config: if !docker.is_empty()
                && normal_instance(args, std::env::var_os("WISP_HOME").is_some())
            {
                wisp_engine::context::docker_config_dir()
                    .ok()
                    .map(|dir| (dir, wisp_engine::context::EnvOverrides::from_process()))
            } else {
                None
            },
            running,
            cli: if docker.is_empty() {
                None
            } else {
                tray::ContainerCli::detect(paths, args.docker_pipe.as_deref())
            },
            pause,
            idle_stops,
            memory: resource_state.engine_memory(),
            lazy_start: lazy_starts.subscribe(),
            slow_start,
            backup_failed,
            oom: events.subscribe(Topic::Oom),
            update: updates.subscribe(),
        },
    );
    if args.show
        && let Err(e) = gui.show(ShowGui::default())
    {
        warn!(error = %e, "cannot open the Wisp app");
    }
    let daemon = Daemon::new(
        engine.clone(),
        config,
        config_path,
        shutdown.clone(),
        resource_state.clone(),
        gui,
    )
    .with_disk(disk)
    .with_metrics(history)
    .with_activity(activity)
    .with_fast_tasks(args.fast_profile && args.isolated())
    .with_lazy_starts(lazy_starts)
    .with_updates(Arc::new(updates) as Arc<dyn UpdateApi>);
    let reporter = if normal_instance(args, std::env::var_os("WISP_HOME").is_some()) {
        telemetry::spawn(
            paths,
            daemon.reporting(),
            engine.subscribe(),
            resource_state,
            counts,
        )
    } else {
        None
    };
    tokio::spawn(start_engine);
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!(error = %e, "cannot listen for Ctrl+C");
            std::future::pending::<()>().await;
        }
    };
    info!(
        version = wisp_core::VERSION,
        at_login = args.background,
        "wispd started",
    );
    Server::new(listener, daemon, events)
        .run(async {
            tokio::select! {
                () = shutdown.notified() => {}
                () = ctrl_c => {}
            }
        })
        .await;
    if let Some(reporter) = reporter {
        reporter.abort();
    }
    if let Some(backups) = backups {
        backups.abort();
    }
    if let Err(e) = engine.stop().await {
        warn!(error = %e, "engine did not stop cleanly");
    }
    for docker in docker {
        docker.abort();
    }
    if let Some(tray) = tray {
        tray.abort();
        let _ = tray.await;
    }
    mount_root.abort();
    for helper in [domains, udp].into_iter().flatten() {
        helper.abort();
    }
    file_events.abort();
    idle.abort();
    resources.abort();
    metrics.abort();
    upkeep.abort();
    follower.abort();
    update_task.abort();
    daemon_sync.abort();
    publisher.abort();
    if let Some(login_entry) = login_entry {
        login_entry.abort();
    }
    info!("wispd stopped");
    Ok(())
}
