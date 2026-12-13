//! `show_gui` (#44): a running wisp-gui subscribes to the `show_gui` topic and brings its window
//! to the front when wispd publishes the request. Without a subscriber, wispd starts wisp-gui.

use std::{
    io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tracing::{debug, info};
use wisp_core::{ErrorCode, HasErrorCode};
use wisp_ipc::{Event, EventBus, InstanceArgs, ShowGui};

#[cfg(windows)]
const GUI_EXE: &str = "wisp-gui.exe";
#[cfg(not(windows))]
const GUI_EXE: &str = "wisp-gui";

/// How long a started wisp-gui may take to subscribe before another request starts a second one.
pub const STARTUP_GRACE: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Raised,
    Starting,
    Launched,
}

#[derive(Debug, thiserror::Error)]
pub enum GuiError {
    #[error("the Wisp app ({GUI_EXE}) is not installed next to wispd")]
    Missing,
    #[error("cannot start {}: {source}", program.display())]
    Launch {
        program: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl HasErrorCode for GuiError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Missing => ErrorCode::NotFound,
            Self::Launch { .. } => ErrorCode::Io,
        }
    }
}

pub trait GuiProcess: Send + 'static {
    fn is_running(&mut self) -> bool;
}

impl GuiProcess for Child {
    fn is_running(&mut self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }
}

pub trait GuiLauncher: Send + Sync + 'static {
    type Process: GuiProcess;

    fn program(&self) -> &Path;

    fn launch(&self, request: ShowGui) -> io::Result<Self::Process>;
}

/// What the IPC handler and the tray call; `GuiControl` is the only implementation outside tests.
pub trait OpenGui: Send + Sync + 'static {
    fn show(&self, request: ShowGui) -> Result<Shown, GuiError>;

    /// Tells running Wisp apps that wispd quits; returns whether one listens (GH-288).
    fn quit(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExeLauncher {
    program: PathBuf,
    instance: InstanceArgs,
}

impl ExeLauncher {
    /// Only start a windowless exporter when a schedule is due and the engine is already up.
    pub fn schedule_backups(
        &self,
        state: PathBuf,
        mut engine: tokio::sync::watch::Receiver<wisp_core::EngineState>,
        failed: tokio::sync::watch::Sender<Option<(String, u64)>>,
    ) -> tokio::task::JoinHandle<()> {
        use wisp_core::{EngineState, backups};
        let program = self.program.clone();
        tokio::spawn(async move {
            loop {
                if engine
                    .wait_for(|s| *s == EngineState::Running)
                    .await
                    .is_err()
                {
                    return;
                }
                let now = backups::now();
                let before = backups::load(&state).ok();
                if before
                    .as_ref()
                    .is_some_and(|plans| plans.values().any(|plan| plan.due(now)))
                    && *engine.borrow() == EngineState::Running
                {
                    let mut command = Command::new(&program);
                    command
                        .arg("--scheduled-backups")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    hide_console(&mut command);
                    if !tokio::process::Command::from(command)
                        .status()
                        .await
                        .is_ok_and(|s| s.success())
                    {
                        tracing::warn!("could not run the scheduled volume backup worker");
                    }
                    let known = before.as_ref().map(backups::failures).unwrap_or_default();
                    if let Some(new) = backups::load(&state).ok().and_then(|plans| {
                        backups::failures(&plans)
                            .into_iter()
                            .find(|failure| !known.contains(failure))
                    }) {
                        failed.send_replace(Some(new));
                    }
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        })
    }

    pub fn next_to(exe_dir: &Path, instance: InstanceArgs) -> Option<Self> {
        let program = exe_dir.join(GUI_EXE);
        program.is_file().then_some(Self { program, instance })
    }

    pub fn next_to_current_exe(instance: InstanceArgs) -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        Self::next_to(exe.parent()?, instance)
    }

    fn args(&self, request: ShowGui) -> Vec<String> {
        let mut args = self.instance.to_args();
        if let Some(page) = request.page {
            args.extend(["--page".to_owned(), page.to_string()]);
        }
        args
    }
}

impl GuiLauncher for ExeLauncher {
    type Process = Child;

    fn program(&self) -> &Path {
        &self.program
    }

    fn launch(&self, request: ShowGui) -> io::Result<Child> {
        let mut command = Command::new(&self.program);
        command
            .args(self.args(request))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hide_console(&mut command);
        command.spawn()
    }
}

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

pub struct GuiControl<L: GuiLauncher> {
    events: EventBus,
    launcher: Option<L>,
    grace: Duration,
    launched: Mutex<Option<(L::Process, Instant)>>,
}

impl<L: GuiLauncher> GuiControl<L> {
    pub fn new(events: EventBus, launcher: Option<L>, grace: Duration) -> Arc<Self> {
        Arc::new(Self {
            events,
            launcher,
            grace,
            launched: Mutex::new(None),
        })
    }
}

impl<L: GuiLauncher> OpenGui for GuiControl<L> {
    fn quit(&self) -> bool {
        self.events.publish(Event::Quit) > 0
    }

    fn show(&self, request: ShowGui) -> Result<Shown, GuiError> {
        if self.events.publish(Event::ShowGui(request)) > 0 {
            debug!(page = ?request.page, "asked the running Wisp app to come to the front");
            return Ok(Shown::Raised);
        }
        let mut launched = self
            .launched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((process, at)) = launched.as_mut()
            && at.elapsed() < self.grace
            && process.is_running()
        {
            debug!("the Wisp app is still starting");
            return Ok(Shown::Starting);
        }
        let launcher = self.launcher.as_ref().ok_or(GuiError::Missing)?;
        let process = launcher
            .launch(request)
            .map_err(|source| GuiError::Launch {
                program: launcher.program().to_owned(),
                source,
            })?;
        info!(program = %launcher.program().display(), page = ?request.page, "started the Wisp app");
        *launched = Some((process, Instant::now()));
        Ok(Shown::Launched)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use wisp_ipc::{GuiPage, Topic};

    use super::*;

    #[derive(Clone, Default)]
    struct FakeProcess(Arc<AtomicBool>);

    impl GuiProcess for FakeProcess {
        fn is_running(&mut self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct FakeLauncher {
        launches: Mutex<Vec<ShowGui>>,
        process: FakeProcess,
        fail: bool,
    }

    impl GuiLauncher for Arc<FakeLauncher> {
        type Process = FakeProcess;

        fn program(&self) -> &Path {
            Path::new("wisp-gui")
        }

        fn launch(&self, request: ShowGui) -> io::Result<FakeProcess> {
            if self.fail {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            self.launches.lock().unwrap().push(request);
            self.process.0.store(true, Ordering::SeqCst);
            Ok(self.process.clone())
        }
    }

    fn control(
        launcher: Option<Arc<FakeLauncher>>,
        grace: Duration,
    ) -> (Arc<GuiControl<Arc<FakeLauncher>>>, EventBus) {
        let events = EventBus::new();
        (GuiControl::new(events.clone(), launcher, grace), events)
    }

    #[test]
    fn a_subscribed_gui_is_raised_instead_of_started() {
        let launcher = Arc::new(FakeLauncher::default());
        let (gui, events) = control(Some(launcher.clone()), STARTUP_GRACE);
        let mut subscriber = events.subscribe(Topic::ShowGui);
        let request = ShowGui::page(GuiPage::Troubleshoot);
        assert_eq!(gui.show(request).unwrap(), Shown::Raised);
        assert_eq!(subscriber.try_recv().unwrap(), Event::ShowGui(request));
        assert!(launcher.launches.lock().unwrap().is_empty());
    }

    #[test]
    fn without_a_gui_one_is_started_once_while_it_starts() {
        let launcher = Arc::new(FakeLauncher::default());
        let (gui, _events) = control(Some(launcher.clone()), STARTUP_GRACE);
        let request = ShowGui::page(GuiPage::Troubleshoot);
        assert_eq!(gui.show(request).unwrap(), Shown::Launched);
        assert_eq!(gui.show(ShowGui::default()).unwrap(), Shown::Starting);
        assert_eq!(*launcher.launches.lock().unwrap(), [request]);

        launcher.process.0.store(false, Ordering::SeqCst);
        assert_eq!(gui.show(ShowGui::default()).unwrap(), Shown::Launched);
        assert_eq!(launcher.launches.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_gui_that_never_subscribes_is_started_again_after_the_grace_period() {
        let launcher = Arc::new(FakeLauncher::default());
        let (gui, _events) = control(Some(launcher.clone()), Duration::ZERO);
        assert_eq!(gui.show(ShowGui::default()).unwrap(), Shown::Launched);
        assert_eq!(gui.show(ShowGui::default()).unwrap(), Shown::Launched);
        assert_eq!(launcher.launches.lock().unwrap().len(), 2);
    }

    #[test]
    fn missing_or_failing_gui_is_reported() {
        let (gui, _events) = control(None, STARTUP_GRACE);
        let err = gui.show(ShowGui::default()).unwrap_err();
        assert!(matches!(err, GuiError::Missing), "{err}");
        assert_eq!(err.code(), ErrorCode::NotFound);

        let failing = Arc::new(FakeLauncher {
            fail: true,
            ..FakeLauncher::default()
        });
        let (gui, _events) = control(Some(failing), STARTUP_GRACE);
        let err = gui.show(ShowGui::default()).unwrap_err();
        assert_eq!(err.code(), ErrorCode::Io);
    }

    /// GH-194: the distro too.
    #[test]
    fn the_launcher_passes_endpoint_pipe_distro_and_page() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            ExeLauncher::next_to(dir.path(), InstanceArgs::default()),
            None,
        );
        std::fs::write(dir.path().join(GUI_EXE), b"").unwrap();
        let launcher = ExeLauncher::next_to(
            dir.path(),
            InstanceArgs {
                endpoint: Some("wisp-test-gui".to_owned()),
                docker_pipe: Some("wisp-test-pipe".to_owned()),
                distro: Some("wisp-test-gui".to_owned()),
            },
        )
        .unwrap();
        assert_eq!(
            launcher.args(ShowGui::page(GuiPage::Troubleshoot)),
            [
                "--endpoint",
                "wisp-test-gui",
                "--docker-pipe",
                "wisp-test-pipe",
                "--distro",
                "wisp-test-gui",
                "--page",
                "troubleshoot",
            ],
        );
        let plain = ExeLauncher::next_to(dir.path(), InstanceArgs::default()).unwrap();
        assert!(plain.args(ShowGui::default()).is_empty());
    }
}
