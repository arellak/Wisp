use std::{
    cell::Cell,
    rc::Rc,
    sync::{Arc, mpsc::sync_channel},
    thread,
    time::Duration,
};

use slint::{CloseRequestResponse, ComponentHandle, ModelRc, PhysicalPosition, PhysicalSize};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::{debug, warn};
use wisp_core::{Config, Paths, config::WindowGeometry};
use wisp_ipc::{Endpoint, EndpointError};

use crate::{
    services::{Command, DaemonLauncher, EngineAction, IpcOptions, Sink, ipc},
    state::{
        LogModel, StoreContext, store,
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
    pub start_daemon: bool,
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
    };

    let app = build_window(&config, &context)?;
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
    let commands = spawn_ipc(
        IpcOptions {
            endpoint,
            launcher,
            config_file,
            retry_interval: RETRY_INTERVAL,
        },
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

pub fn build_window(config: &Config, context: &StoreContext) -> Result<AppWindow, GuiError> {
    let app = AppWindow::new()?;
    app.set_show_gallery(cfg!(debug_assertions));
    store::bind(&app, config, context);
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

fn spawn_ipc(options: IpcOptions, sink: Sink) -> Result<UnboundedSender<Command>, GuiError> {
    let (commands, receiver) = unbounded_channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    thread::Builder::new()
        .name("wisp-gui-ipc".to_owned())
        .spawn(move || runtime.block_on(ipc::run(options, receiver, sink)))?;
    Ok(commands)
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
