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
use wisp_ipc::{Event, EventBus, ShowGui};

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExeLauncher {
    program: PathBuf,
    endpoint: Option<String>,
    docker_pipe: Option<String>,
}

impl ExeLauncher {
    pub fn next_to(
        exe_dir: &Path,
        endpoint: Option<String>,
        docker_pipe: Option<String>,
    ) -> Option<Self> {
        let program = exe_dir.join(GUI_EXE);
        program.is_file().then_some(Self {
            program,
            endpoint,
            docker_pipe,
        })
    }

    pub fn next_to_current_exe(
        endpoint: Option<String>,
        docker_pipe: Option<String>,
    ) -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        Self::next_to(exe.parent()?, endpoint, docker_pipe)
    }

    fn args(&self, request: ShowGui) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(endpoint) = &self.endpoint {
            args.extend(["--endpoint".to_owned(), endpoint.clone()]);
        }
        if let Some(pipe) = &self.docker_pipe {
            args.extend(["--docker-pipe".to_owned(), pipe.clone()]);
        }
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

    #[test]
    fn the_launcher_passes_endpoint_pipe_and_page() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(ExeLauncher::next_to(dir.path(), None, None), None);
        std::fs::write(dir.path().join(GUI_EXE), b"").unwrap();
        let launcher = ExeLauncher::next_to(
            dir.path(),
            Some("wisp-test-gui".to_owned()),
            Some("wisp-test-pipe".to_owned()),
        )
        .unwrap();
        assert_eq!(
            launcher.args(ShowGui::page(GuiPage::Troubleshoot)),
            [
                "--endpoint",
                "wisp-test-gui",
                "--docker-pipe",
                "wisp-test-pipe",
                "--page",
                "troubleshoot",
            ],
        );
        let plain = ExeLauncher::next_to(dir.path(), None, None).unwrap();
        assert!(plain.args(ShowGui::default()).is_empty());
    }
}
