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
use wisp_ipc::{Endpoint, EndpointError, GuiPage};

use crate::{
    services::{
        Command, DaemonLauncher, EngineAction, IpcOptions, Sink, Update,
        compose::{self, ComposeCli, ComposeCommand, ComposeOptions, TokioRunner},
        docker::{
            self, ActionOptions, ActionUpdate, BollardApi, ContainerSignal, DetailCommand,
            DetailOptions, FeedOptions, Hooks, Request,
        },
        ipc,
        terminal::TerminalLauncher,
    },
    state::{
        LogModel, StoreContext,
        bindings::Requests,
        navigation, store,
        window::{GeometryPolicy, WindowSnapshot, capture_geometry, restore_geometry},
    },
    ui::AppWindow,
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
    let context = StoreContext {
        endpoint: endpoint.to_string(),
        config_file: config_file.clone(),
        logs_dir: options.paths.logs_dir(),
        downloads_dir: downloads_dir(&options.paths.logs_dir()),
    };

    let (request_sender, requests) = unbounded_channel();
    let (detail_sender, detail_commands) = unbounded_channel();
    let (compose_sender, compose_commands) = unbounded_channel();
    let send: Requests = Rc::new(move |request| {
        let sent = match request {
            Request::Detail(command) => detail_sender.send(command).is_ok(),
            Request::Compose(command) => compose_sender.send(command).is_ok(),
            request => request_sender.send(request).is_ok(),
        };
        if !sent {
            warn!("the services thread has stopped");
        }
    });
    let app = build_window(&config, &context, &send)?;
    if let Some(page) = options.page {
        app.set_page(navigation::ui_page(page));
    }
    let closing = watch_close(&app);

    let launcher = options
        .start_daemon
        .then(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(ToOwned::to_owned))
        })
        .flatten()
        .and_then(|dir| DaemonLauncher::next_to(&dir, options.endpoint.clone()));
    let terminal = TerminalLauncher::detect(&options.paths, &options.docker_pipe);
    let compose = ComposeCli::detect(&options.paths, &options.docker_pipe);
    let commands = spawn_services(
        IpcOptions {
            endpoint,
            launcher,
            config_file,
            retry_interval: RETRY_INTERVAL,
        },
        &options.docker_pipe,
        Channels {
            requests,
            detail: detail_commands,
            compose: compose_commands,
        },
        terminal,
        compose,
        ui_sink(&app, context),
    )?;
    wire_callbacks(&app, &commands);

    app.run()?;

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
    requests: UnboundedReceiver<Request>,
    detail: UnboundedReceiver<DetailCommand>,
    compose: UnboundedReceiver<ComposeCommand>,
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
    sink: Sink,
) -> Result<UnboundedSender<Command>, GuiError> {
    let (commands, receiver) = unbounded_channel();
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
    let trim = commands.clone();
    let Channels {
        requests,
        detail,
        compose: compose_commands,
    } = channels;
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
                };
                let actions = actions(api.clone(), requests, running.clone(), sink.clone(), hooks);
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
                let feed = async move {
                    if let Some(api) = api {
                        docker::feed::run(api, FeedOptions::default(), running, feed_sink).await;
                    }
                };
                tokio::join!(
                    ipc::run(options, receiver, ipc_sink),
                    feed,
                    actions,
                    details,
                    compose,
                );
            });
        })?;
    Ok(commands)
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
