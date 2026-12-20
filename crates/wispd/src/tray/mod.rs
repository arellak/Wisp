//! The tray icon (#44): engine state at a glance, engine control, the way into the GUI, and
//! notifications for failures, slow starts, OOM kills and (opt-in) idle stops.

mod containers;
mod icon;
mod notices;
mod view;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    sync::{
        Notify,
        broadcast::{self, error::RecvError},
        mpsc, watch,
    },
    task::JoinHandle,
};
use tracing::{info, warn};
use wisp_core::{
    Config, EngineState,
    resources::OomEvent,
    state::{ApiClient, LazyStart},
};
use wisp_engine::context::{self, EnvOverrides};
use wisp_ipc::{Event, GuiPage, ShowGui, UpdatePhase, UpdateState};
use wisp_platform::{
    EngineHost,
    tray::{Notice, NoticeLevel, Tray, TrayEvent, TrayModel},
};

use crate::{gui::OpenGui, idle::IdlePause, resources::EngineMemory};

use crate::containers::RunningContainer;
pub use containers::ContainerCli;
pub use notices::{
    NoticeSettings, Notifier, SLOW_START, backup_failed_notice, reboot_notice, update_notice,
};
pub use view::{Action, IconKind};

const QUIT_TITLE: &str = "Quit Wisp";
const QUIT_TEXT: &str = "Quitting Wisp stops the engine and all running containers.";
/// Time for the `quit` event to reach the Wisp app before the IPC server closes.
const QUIT_GRACE: Duration = Duration::from_millis(300);

pub trait TrayShell: Send + 'static {
    fn icon_size(&self) -> u32;
    fn update(&self, model: TrayModel);
    fn notify(&self, notice: Notice);
}

impl TrayShell for Tray {
    fn icon_size(&self) -> u32 {
        Tray::icon_size(self)
    }

    fn update(&self, model: TrayModel) {
        Tray::update(self, model);
    }

    fn notify(&self, notice: Notice) {
        Tray::notify(self, notice);
    }
}

/// Blocks until the user answers. It runs on its own thread, not tokio's blocking pool, so an
/// open dialog never delays wispd's exit.
pub type Confirm = fn(&str, &str) -> bool;

pub fn model(
    state: &EngineState,
    memory: Option<EngineMemory>,
    started_by: Option<&ApiClient>,
    icon_size: u32,
    paused: bool,
) -> TrayModel {
    TrayModel {
        icon: icon::render(IconKind::from(state), icon_size),
        tooltip: view::tooltip(state, memory, started_by),
        menu: view::menu(state, paused),
    }
}

/// What the tray follows besides the engine state.
pub struct TraySources {
    pub docker_config: Option<(std::path::PathBuf, EnvOverrides)>,
    pub running: watch::Receiver<Vec<RunningContainer>>,
    pub cli: Option<ContainerCli>,
    pub pause: IdlePause,
    pub idle_stops: watch::Receiver<u64>,
    pub memory: watch::Receiver<Option<EngineMemory>>,
    pub lazy_start: watch::Receiver<Option<LazyStart>>,
    pub slow_start: watch::Receiver<bool>,
    /// The volume and retry time of a scheduled backup that just failed (GH-233).
    pub backup_failed: watch::Receiver<Option<(String, u64)>>,
    /// The `oom` topic of the IPC event bus.
    pub oom: broadcast::Receiver<Event>,
    pub update: watch::Receiver<UpdateState>,
}

pub struct TrayController<H, S> {
    engine: Arc<H>,
    gui: Arc<dyn OpenGui>,
    shutdown: Arc<Notify>,
    config: watch::Receiver<Config>,
    shell: S,
    notifier: Notifier,
    confirm: Confirm,
    state: EngineState,
    running: Vec<RunningContainer>,
    cli: Option<ContainerCli>,
    pause: IdlePause,
    memory: Option<EngineMemory>,
    started_by: Option<ApiClient>,
    update: UpdatePhase,
    reboot_required: Option<String>,
    /// A Start, Stop or Restart chosen in the tray, confirmed by a notice once done (GH-287).
    requested: std::sync::Mutex<Option<Action>>,
}

impl<H: EngineHost, S: TrayShell> TrayController<H, S> {
    pub fn new(
        engine: Arc<H>,
        gui: Arc<dyn OpenGui>,
        shutdown: Arc<Notify>,
        config: watch::Receiver<Config>,
        shell: S,
        confirm: Confirm,
    ) -> Self {
        let state = engine.state();
        let notifier = Notifier::new(state.clone(), Instant::now(), SLOW_START);
        Self {
            engine,
            gui,
            shutdown,
            config,
            shell,
            notifier,
            confirm,
            state,
            running: Vec::new(),
            cli: None,
            pause: IdlePause::default(),
            memory: None,
            started_by: None,
            update: UpdatePhase::Idle,
            reboot_required: None,
            requested: std::sync::Mutex::default(),
        }
    }

    fn redraw(&self) {
        let mut model = model(
            &self.state,
            self.memory,
            self.started_by.as_ref(),
            self.shell.icon_size(),
            self.pause.deadline().is_some(),
        );
        if self.state == EngineState::Running && self.cli.is_some() && !self.running.is_empty() {
            model.menu.insert(3, containers::menu(&self.running));
        }
        if let Some(entry) = view::update_entry(&self.update) {
            model.menu.insert(model.menu.len().saturating_sub(2), entry);
        }
        self.shell.update(model);
    }

    fn settings(&self) -> NoticeSettings {
        NoticeSettings::from(&*self.config.borrow())
    }

    pub fn on_state(&mut self, state: &EngineState) {
        if state != &EngineState::Running {
            self.running.clear();
            self.memory = None;
        }
        self.state = state.clone();
        self.redraw();
        let settings = self.settings();
        let done = self.requested_done(state).filter(|_| settings.enabled);
        if let Some(notice) = self
            .notifier
            .on_state(state, Instant::now(), settings)
            .or(done)
        {
            self.shell.notify(notice);
        }
    }

    fn requested_done(&self, state: &EngineState) -> Option<Notice> {
        let mut requested = self
            .requested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (title, body) = match (*requested, state) {
            (Some(Action::Start | Action::Restart), EngineState::Running) => (
                "Wisp engine is running",
                "Docker commands now reach the engine.",
            ),
            (Some(Action::Stop), EngineState::Stopped) => (
                "Wisp engine stopped",
                "Start it again from the tray or the Wisp app.",
            ),
            (_, EngineState::Failed { .. }) => {
                *requested = None;
                return None;
            }
            _ => return None,
        };
        *requested = None;
        Some(Notice {
            level: NoticeLevel::Info,
            title: title.to_owned(),
            body: body.to_owned(),
        })
    }

    pub fn on_memory(&mut self, memory: Option<EngineMemory>) {
        if self.state != EngineState::Running {
            return;
        }
        self.memory = memory;
        self.redraw();
    }

    fn on_backup_failed(&self, volume: &str) {
        if self.settings().enabled {
            self.shell.notify(backup_failed_notice(volume));
        }
    }

    fn on_slow_start(&self, pending: bool) {
        if pending && self.engine.state() == EngineState::Starting && self.settings().enabled {
            self.shell.notify(Notice {
                level: NoticeLevel::Info,
                title: "Starting Wisp engine…".to_owned(),
                body: "A Docker request is waiting for the engine.".to_owned(),
            });
        }
    }

    pub fn on_lazy_start(&mut self, start: Option<&LazyStart>) {
        let started_by = start.map(|start| start.client.clone());
        if started_by != self.started_by {
            self.started_by = started_by;
            self.redraw();
        }
    }

    pub fn on_update(&mut self, phase: UpdatePhase) {
        let previous = std::mem::replace(&mut self.update, phase);
        if previous == self.update {
            return;
        }
        self.redraw();
        if let Some(notice) = update_notice(&previous, &self.update, self.settings()) {
            self.shell.notify(notice);
        }
    }

    pub fn on_reboot_required(&mut self, version: Option<&str>) {
        if self.reboot_required.as_deref() == version {
            return;
        }
        self.reboot_required = version.map(str::to_owned);
        if let Some(notice) = version.and_then(|version| reboot_notice(version, self.settings())) {
            self.shell.notify(notice);
        }
    }

    pub fn on_oom(&self, event: &OomEvent) {
        if let Some(notice) = Notifier::on_oom(event, self.settings()) {
            self.shell.notify(notice);
        }
    }

    pub fn on_idle_stop(&self) {
        let idle_timeout = self.config.borrow().engine.idle_timeout;
        if let Some(notice) = Notifier::on_idle_stop(idle_timeout, self.settings()) {
            self.shell.notify(notice);
        }
    }

    pub fn on_event(&self, event: TrayEvent) {
        let action = match event {
            TrayEvent::Target(action, target) => {
                if self.engine.state() == EngineState::Running
                    && let Some(cli) = &self.cli
                {
                    cli.run(action, &target, &self.running);
                }
                None
            }
            TrayEvent::Activate => Some(Action::Open),
            TrayEvent::Command(id) => Action::from_id(id),
        };
        if let Some(action) = action {
            self.run(action);
        }
    }

    fn run(&self, action: Action) {
        info!(?action, "tray action");
        if matches!(action, Action::Start | Action::Stop | Action::Restart) {
            *self
                .requested
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(action);
        }
        match action {
            Action::Open | Action::Update => self.open(ShowGui::default()),
            Action::Troubleshoot => self.open(ShowGui::page(GuiPage::Troubleshoot)),
            Action::Start => {
                self.spawn_engine(action, |engine| async move { engine.start().await })
            }
            Action::Stop => self.spawn_engine(action, |engine| async move { engine.stop().await }),
            Action::Restart => self.spawn_engine(action, |engine| async move {
                engine.stop().await?;
                engine.start().await
            }),
            Action::Pause | Action::Resume => {
                self.pause.set(action == Action::Pause);
                self.redraw();
            }
            Action::Quit => self.quit(),
        }
    }

    fn open(&self, request: ShowGui) {
        if let Err(e) = self.gui.show(request) {
            warn!(error = %e, "cannot open the Wisp app");
            self.shell.notify(Notice {
                level: NoticeLevel::Error,
                title: "Cannot open Wisp".to_owned(),
                body: e.to_string(),
            });
        }
    }

    fn spawn_engine<F, Fut>(&self, action: Action, operation: F)
    where
        F: FnOnce(Arc<H>) -> Fut,
        Fut: Future<Output = Result<(), wisp_platform::HostError>> + Send + 'static,
    {
        let running = operation(self.engine.clone());
        tokio::spawn(async move {
            if let Err(e) = running.await {
                warn!(?action, error = %e, "the engine action failed");
            }
        });
    }

    fn quit(&self) {
        let shutdown = self.shutdown.clone();
        let gui = self.gui.clone();
        if !matches!(
            self.engine.state(),
            EngineState::Running | EngineState::Starting,
        ) {
            if gui.quit() {
                tokio::spawn(async move {
                    tokio::time::sleep(QUIT_GRACE).await;
                    shutdown.notify_one();
                });
            } else {
                shutdown.notify_one();
            }
            return;
        }
        let confirm = self.confirm;
        let asked = std::thread::Builder::new()
            .name("wispd-quit".to_owned())
            .spawn(move || {
                if confirm(QUIT_TITLE, QUIT_TEXT) {
                    if gui.quit() {
                        std::thread::sleep(QUIT_GRACE);
                    }
                    shutdown.notify_one();
                } else {
                    info!("quit cancelled");
                }
            });
        if let Err(e) = asked {
            warn!(error = %e, "cannot ask whether to quit");
        }
    }

    pub async fn run_loop(
        mut self,
        mut events: mpsc::UnboundedReceiver<TrayEvent>,
        mut sources: TraySources,
    ) {
        let mut states = self.engine.subscribe();
        self.cli = sources.cli;
        self.running = sources.running.borrow_and_update().clone();
        self.pause = sources.pause;
        self.memory = *sources.memory.borrow_and_update();
        self.started_by = sources
            .lazy_start
            .borrow_and_update()
            .as_ref()
            .map(|start| start.client.clone());
        let update = sources.update.borrow_and_update().clone();
        self.update = update.phase;
        let current = states.borrow_and_update().clone();
        self.on_state(&current);
        self.on_reboot_required(update.reboot_required.as_deref());
        let mut desktop = notices::DesktopWarning::default();
        let mut context_warning = notices::ContextWarning::default();
        let mut context_checks = tokio::task::JoinSet::new();
        let mut check = tokio::time::interval(std::time::Duration::from_secs(60));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let until = self.pause.deadline();
            tokio::select! {
                () = async {
                    if let Some(end) = until {
                        tokio::time::sleep_until(end).await;
                    }
                }, if until.is_some() => self.redraw(),
                changed = states.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let state = states.borrow_and_update().clone();
                    self.on_state(&state);
                    if state != EngineState::Running {
                        desktop = notices::DesktopWarning::default();
                    } else {
                        check.reset_immediately();
                    }
                }
                _ = check.tick(), if self.settings().enabled => {
                    if self.state == EngineState::Running
                        && let Ok(processes) = wisp_platform::probe::processes()
                        && let Some(warning) = desktop.observe(&processes)
                    {
                        self.shell.notify(warning);
                    }
                    if context_checks.is_empty() && self.config.borrow().docker.manage_context
                        && let Some((dir, env)) = sources.docker_config.clone()
                    {
                        context_checks.spawn_blocking(move || context::changed_from_wisp(&dir, &env));
                    }
                }
                Some(result) = context_checks.join_next(), if !context_checks.is_empty() => {
                    if let Ok(Ok(changed)) = result
                        && self.settings().enabled && self.config.borrow().docker.manage_context
                        && let Some(warning) = context_warning.observe(changed)
                    {
                        self.shell.notify(warning);
                    }
                }
                Ok(()) = sources.running.changed() => {
                    let running = sources.running.borrow_and_update();
                    if self.state == EngineState::Running && self.running != *running {
                        self.running.clone_from(&running);
                        self.redraw();
                    }
                }
                Ok(()) = sources.idle_stops.changed() => self.on_idle_stop(),
                Ok(()) = sources.update.changed() => {
                    let state = sources.update.borrow_and_update().clone();
                    self.on_reboot_required(state.reboot_required.as_deref());
                    self.on_update(state.phase);
                }
                Ok(()) = sources.memory.changed() => {
                    let memory = *sources.memory.borrow_and_update();
                    self.on_memory(memory);
                }
                Ok(()) = sources.slow_start.changed() => {
                    let pending = *sources.slow_start.borrow_and_update();
                    self.on_slow_start(pending);
                }
                Ok(()) = sources.backup_failed.changed() => {
                    let failed = sources.backup_failed.borrow_and_update().clone();
                    if let Some((volume, _)) = failed {
                        self.on_backup_failed(&volume);
                    }
                }
                Ok(()) = sources.lazy_start.changed() => {
                    let start = sources.lazy_start.borrow_and_update().clone();
                    self.on_lazy_start(start.as_ref());
                }
                received = sources.oom.recv() => match received {
                    Ok(Event::Oom(event)) => self.on_oom(&event),
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
                event = events.recv() => match event {
                    Some(event) => self.on_event(event),
                    None => return,
                },
            }
        }
    }
}

/// Shows the tray icon unless `ui.tray` is off. Dropping the task removes the icon.
pub fn spawn<H: EngineHost>(
    engine: Arc<H>,
    gui: Arc<dyn OpenGui>,
    shutdown: Arc<Notify>,
    config: watch::Receiver<Config>,
    sources: TraySources,
) -> Option<JoinHandle<()>> {
    if !config.borrow().ui.tray {
        info!("the tray icon is turned off (ui.tray = false)");
        return None;
    }
    let (sender, events) = mpsc::unbounded_channel();
    let tray = match Tray::spawn(Box::new(move |event| {
        let _ = sender.send(event);
    })) {
        Ok(tray) => tray,
        Err(e) => {
            warn!(error = %e, "no tray icon");
            return None;
        }
    };
    let controller = TrayController::new(
        engine,
        gui,
        shutdown,
        config,
        tray,
        wisp_platform::tray::confirm,
    );
    Some(tokio::spawn(controller.run_loop(events, sources)))
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use wisp_core::ErrorCode;
    use wisp_platform::{HostError, engine::Transport};

    use super::*;
    use crate::gui::{GuiError, Shown};

    struct FakeEngine {
        state: watch::Sender<EngineState>,
        calls: Mutex<Vec<&'static str>>,
    }

    impl FakeEngine {
        fn new(state: EngineState) -> Arc<Self> {
            Arc::new(Self {
                state: watch::Sender::new(state),
                calls: Mutex::default(),
            })
        }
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

    #[derive(Default)]
    struct FakeGui {
        requests: Mutex<Vec<ShowGui>>,
        missing: AtomicBool,
    }

    impl OpenGui for FakeGui {
        fn show(&self, request: ShowGui) -> Result<Shown, GuiError> {
            if self.missing.load(Ordering::SeqCst) {
                return Err(GuiError::Missing);
            }
            self.requests.lock().unwrap().push(request);
            Ok(Shown::Launched)
        }
    }

    #[derive(Default)]
    struct FakeShell {
        models: Mutex<Vec<TrayModel>>,
        notices: Mutex<Vec<Notice>>,
    }

    impl TrayShell for Arc<FakeShell> {
        fn icon_size(&self) -> u32 {
            16
        }

        fn update(&self, model: TrayModel) {
            self.models.lock().unwrap().push(model);
        }

        fn notify(&self, notice: Notice) {
            self.notices.lock().unwrap().push(notice);
        }
    }

    struct Harness {
        engine: Arc<FakeEngine>,
        gui: Arc<FakeGui>,
        shell: Arc<FakeShell>,
        shutdown: Arc<Notify>,
        config: watch::Sender<Config>,
        controller: TrayController<FakeEngine, Arc<FakeShell>>,
    }

    fn harness(state: EngineState, confirm: Confirm) -> Harness {
        let engine = FakeEngine::new(state);
        let gui = Arc::new(FakeGui::default());
        let shell = Arc::new(FakeShell::default());
        let shutdown = Arc::new(Notify::new());
        let config = watch::Sender::new(Config::default());
        let controller = TrayController::new(
            engine.clone(),
            gui.clone(),
            shutdown.clone(),
            config.subscribe(),
            shell.clone(),
            confirm,
        );
        Harness {
            engine,
            gui,
            shell,
            shutdown,
            config,
            controller,
        }
    }

    fn yes(_: &str, _: &str) -> bool {
        true
    }

    fn no(_: &str, _: &str) -> bool {
        false
    }

    async fn notified(shutdown: &Notify) -> bool {
        tokio::time::timeout(Duration::from_millis(500), shutdown.notified())
            .await
            .is_ok()
    }

    #[test]
    fn the_model_follows_the_state() {
        let running = model(&EngineState::Running, None, None, 20, false);
        assert_eq!(running.icon, icon::render(IconKind::Running, 20));
        assert_eq!(running.tooltip, "Wisp: Engine running");
        assert_eq!(running.menu, view::menu(&EngineState::Running, false));
        assert_ne!(
            model(&EngineState::Stopped, None, None, 20, false).icon,
            running.icon,
        );
    }

    #[tokio::test]
    async fn state_changes_redraw_the_tray_and_failures_notify() {
        let mut h = harness(EngineState::Stopped, yes);
        let failed = EngineState::Failed {
            code: ErrorCode::EngineFailed,
            message: "dockerd exited".to_owned(),
        };
        h.controller.on_state(&EngineState::Starting);
        h.controller.on_state(&failed);
        let models = h.shell.models.lock().unwrap().clone();
        assert_eq!(models.len(), 2);
        assert_eq!(models[1].icon, icon::render(IconKind::Failed, 16));
        let notices = h.shell.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].level, NoticeLevel::Error);

        h.config.send_modify(|c| c.general.notifications = false);
        h.controller.on_state(&EngineState::Stopped);
        h.controller.on_state(&failed);
        assert_eq!(h.shell.notices.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_restart_does_not_reuse_the_previous_engine_memory() {
        let mut h = harness(EngineState::Running, yes);
        let memory = EngineMemory {
            current: 200 << 20,
            max: None,
        };
        h.controller.on_state(&EngineState::Running);
        h.controller.on_memory(Some(memory));
        assert!(tooltips(&h.shell).last().unwrap().contains("200MiB"));
        h.controller.on_state(&EngineState::Stopping);
        h.controller.on_memory(Some(memory));
        h.controller.on_state(&EngineState::Running);
        assert_eq!(
            tooltips(&h.shell).last().map(String::as_str),
            Some("Wisp: Engine running"),
        );
    }

    #[tokio::test]
    async fn tray_engine_actions_are_confirmed_once_done() {
        let mut h = harness(EngineState::Stopped, yes);
        let mut states = h.engine.subscribe();
        h.controller
            .on_event(TrayEvent::Command(Action::Start.id()));
        states
            .wait_for(|s| *s == EngineState::Running)
            .await
            .unwrap();
        h.controller.on_state(&EngineState::Starting);
        assert!(h.shell.notices.lock().unwrap().is_empty());
        h.controller.on_state(&EngineState::Running);
        h.controller.on_state(&EngineState::Running);
        let titles = |h: &Harness| -> Vec<String> {
            h.shell
                .notices
                .lock()
                .unwrap()
                .iter()
                .map(|n| n.title.clone())
                .collect()
        };
        assert_eq!(titles(&h), ["Wisp engine is running"]);

        h.controller.on_event(TrayEvent::Command(Action::Stop.id()));
        h.controller.on_state(&EngineState::Stopping);
        h.controller.on_state(&EngineState::Stopped);
        assert_eq!(
            titles(&h),
            ["Wisp engine is running", "Wisp engine stopped"],
        );

        h.controller.on_state(&EngineState::Starting);
        h.controller.on_state(&EngineState::Running);
        assert_eq!(
            titles(&h).len(),
            2,
            "a start not chosen in the tray stays quiet",
        );

        h.config.send_modify(|c| c.general.notifications = false);
        h.controller.on_event(TrayEvent::Command(Action::Stop.id()));
        h.controller.on_state(&EngineState::Stopped);
        assert_eq!(titles(&h).len(), 2);
    }

    #[tokio::test]
    async fn idle_stops_notify_only_when_turned_on() {
        let h = harness(EngineState::Running, yes);
        h.controller.on_idle_stop();
        assert!(h.shell.notices.lock().unwrap().is_empty());
        h.config.send_modify(|c| c.ui.notify_idle_stop = true);
        h.controller.on_idle_stop();
        assert_eq!(h.shell.notices.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn open_and_troubleshoot_reach_the_gui() {
        let h = harness(EngineState::Stopped, yes);
        h.controller.on_event(TrayEvent::Activate);
        h.controller.on_event(TrayEvent::Command(Action::Open.id()));
        h.controller
            .on_event(TrayEvent::Command(Action::Troubleshoot.id()));
        h.controller.on_event(TrayEvent::Command(0));
        assert_eq!(
            *h.gui.requests.lock().unwrap(),
            [
                ShowGui::default(),
                ShowGui::default(),
                ShowGui::page(GuiPage::Troubleshoot),
            ],
        );

        h.gui.missing.store(true, Ordering::SeqCst);
        h.controller.on_event(TrayEvent::Activate);
        let notices = h.shell.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].title, "Cannot open Wisp");
    }

    #[tokio::test]
    async fn engine_actions_reach_the_engine() {
        let h = harness(EngineState::Stopped, yes);
        let mut states = h.engine.subscribe();
        h.controller
            .on_event(TrayEvent::Command(Action::Start.id()));
        states
            .wait_for(|s| *s == EngineState::Running)
            .await
            .unwrap();
        h.controller
            .on_event(TrayEvent::Command(Action::Restart.id()));
        tokio::time::timeout(Duration::from_secs(1), async {
            while h.engine.calls.lock().unwrap().len() < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*h.engine.calls.lock().unwrap(), ["start", "stop", "start"]);
    }

    #[tokio::test]
    async fn quit_asks_only_while_the_engine_runs() {
        let h = harness(EngineState::Stopped, no);
        h.controller.on_event(TrayEvent::Command(Action::Quit.id()));
        assert!(
            notified(&h.shutdown).await,
            "a stopped engine quits at once",
        );

        let h = harness(EngineState::Running, no);
        h.controller.on_event(TrayEvent::Command(Action::Quit.id()));
        assert!(!notified(&h.shutdown).await, "cancelled");

        let h = harness(EngineState::Running, yes);
        h.controller.on_event(TrayEvent::Command(Action::Quit.id()));
        assert!(notified(&h.shutdown).await, "confirmed");
    }

    #[tokio::test]
    async fn an_available_update_adds_a_menu_entry_and_notifies_once() {
        let mut h = harness(EngineState::Stopped, yes);
        let offer = UpdatePhase::Available(wisp_ipc::UpdateOffer {
            version: "0.2.0".to_owned(),
            notes: String::new(),
            size: 1,
            min_distro_version: "0.1.0".to_owned(),
        });
        h.controller.on_update(offer.clone());
        h.controller.on_update(offer);
        let notices = h.shell.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].title, "Wisp 0.2.0 is available");
        let models = h.shell.models.lock().unwrap().clone();
        assert_eq!(models.len(), 1);
        let menu = &models[0].menu;
        let position = menu
            .iter()
            .position(|entry| {
                matches!(entry, wisp_platform::tray::MenuEntry::Item { id, label, .. }
                    if *id == Action::Update.id() && label == "Install Wisp 0.2.0…")
            })
            .expect("the update entry");
        assert_eq!(position, menu.len() - 3, "above the quit section");

        h.controller
            .on_event(TrayEvent::Command(Action::Update.id()));
        assert_eq!(*h.gui.requests.lock().unwrap(), [ShowGui::default()]);

        h.controller
            .on_update(UpdatePhase::RollbackOffered(wisp_ipc::RollbackOffer {
                version: "0.1.0".to_owned(),
                message: "dockerd did not start".to_owned(),
            }));
        let notices = h.shell.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[1].level, NoticeLevel::Error);

        h.controller.on_update(UpdatePhase::Idle);
        let models = h.shell.models.lock().unwrap().clone();
        assert!(!models.last().unwrap().menu.iter().any(|entry| {
            matches!(entry, wisp_platform::tray::MenuEntry::Item { id, .. } if *id == Action::Update.id())
        }));
    }

    /// GH-190.
    #[tokio::test]
    async fn an_install_that_needs_a_restart_is_announced_once() {
        let mut h = harness(EngineState::Stopped, yes);
        h.controller.on_reboot_required(None);
        h.controller.on_reboot_required(Some("0.2.0"));
        h.controller.on_reboot_required(Some("0.2.0"));
        let notices = h.shell.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].level, NoticeLevel::Warning);
        assert_eq!(notices[0].title, "Restart Windows to finish the update");
        assert!(
            notices[0].body.contains("Wisp 0.2.0"),
            "{}",
            notices[0].body,
        );
    }

    fn tooltips(shell: &FakeShell) -> Vec<String> {
        shell
            .models
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.tooltip.clone())
            .collect()
    }

    async fn eventually(done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !done() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    fn test_sources(bus: &wisp_ipc::EventBus) -> TraySources {
        TraySources {
            docker_config: None,
            cli: None,
            running: watch::channel(Vec::new()).1,
            pause: IdlePause::default(),
            idle_stops: watch::channel(0).1,
            memory: watch::channel(None).1,
            lazy_start: watch::channel(None).1,
            slow_start: watch::channel(false).1,
            backup_failed: watch::channel(None).1,
            oom: bus.subscribe(wisp_ipc::Topic::Oom),
            update: watch::channel(UpdateState {
                current: "0.1.0".to_owned(),
                checked_at: None,
                reboot_required: None,
                phase: UpdatePhase::Idle,
            })
            .1,
        }
    }

    #[test]
    fn the_tray_only_announces_pending_lazy_starts_with_notifications_enabled() {
        for (state, enabled, expected) in [
            (EngineState::Starting, true, 1),
            (EngineState::Starting, false, 0),
            (EngineState::Stopped, true, 0),
        ] {
            let h = harness(state, yes);
            h.config.send_modify(|c| c.general.notifications = enabled);
            h.controller.on_slow_start(true);
            h.controller.on_slow_start(false);
            let notices = h.shell.notices.lock().unwrap();
            assert_eq!(notices.len(), expected);
            if expected == 1 {
                assert_eq!(notices[0].title, "Starting Wisp engine…");
            }
        }
    }

    #[tokio::test]
    async fn a_reset_warns_even_before_the_engine_starts() {
        let h = harness(EngineState::Stopped, yes);
        let dir = tempfile::tempdir().unwrap();
        let env = EnvOverrides::default();
        context::ensure_wisp_context(dir.path()).unwrap();
        context::use_context(dir.path(), context::WISP_CONTEXT, &env).unwrap();
        let path = dir.path().join(context::CONFIG_FILE);
        let reset = r#"{"currentContext":"default"}"#;
        std::fs::write(&path, reset).unwrap();
        let bus = wisp_ipc::EventBus::new();
        let (events, receiver) = mpsc::unbounded_channel();
        let sources = TraySources {
            docker_config: Some((dir.path().to_owned(), env)),
            ..test_sources(&bus)
        };
        let task = tokio::spawn(h.controller.run_loop(receiver, sources));
        eventually(|| !h.shell.notices.lock().unwrap().is_empty()).await;
        assert_eq!(
            h.shell.notices.lock().unwrap()[0].title,
            "Docker context changed",
        );
        assert!(h.engine.calls.lock().unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(path).unwrap(), reset);
        drop(events);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn the_loop_draws_the_current_state_and_follows_changes() {
        let h = harness(EngineState::Stopped, yes);
        let (events, receiver) = mpsc::unbounded_channel();
        let (idle, idle_stops) = watch::channel(0u64);
        let (memory, memory_updates) = watch::channel(None);
        let (lazy_start, lazy_starts) = watch::channel(None);
        let bus = wisp_ipc::EventBus::new();
        let sources = TraySources {
            idle_stops,
            memory: memory_updates,
            lazy_start: lazy_starts,
            ..test_sources(&bus)
        };
        let task = tokio::spawn(h.controller.run_loop(receiver, sources));
        eventually(|| !tooltips(&h.shell).is_empty()).await;
        assert_eq!(tooltips(&h.shell), ["Wisp: Engine stopped"]);

        h.engine.state.send_replace(EngineState::Running);
        events.send(TrayEvent::Command(Action::Open.id())).unwrap();
        idle.send_replace(1);
        eventually(|| {
            tooltips(&h.shell).last().map(String::as_str) == Some("Wisp: Engine running")
                && !h.gui.requests.lock().unwrap().is_empty()
        })
        .await;

        memory.send_replace(Some(EngineMemory {
            current: 300 << 20,
            max: Some(1 << 30),
        }));
        eventually(|| {
            tooltips(&h.shell).last().map(String::as_str)
                == Some("Wisp: Engine running, 300MiB of 1GiB RAM incl. cache")
        })
        .await;

        lazy_start.send_replace(Some(LazyStart {
            at: 1,
            client: ApiClient {
                pid: Some(7),
                exe: Some("Code.exe".to_owned()),
                parent: None,
            },
            request: "GET /containers/json".to_owned(),
        }));
        eventually(|| {
            tooltips(&h.shell).last().map(String::as_str)
                == Some("Wisp: Engine running, 300MiB of 1GiB RAM incl. cache, started by Code.exe")
        })
        .await;

        bus.publish(Event::Oom(OomEvent {
            kills: 1,
            total: 1,
            memory_max: Some(1 << 30),
            scope: wisp_core::resources::OomScope::Engine,
        }));
        eventually(|| {
            h.shell
                .notices
                .lock()
                .unwrap()
                .iter()
                .any(|n| n.title == "A container ran out of memory")
        })
        .await;
        drop(events);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }
}
