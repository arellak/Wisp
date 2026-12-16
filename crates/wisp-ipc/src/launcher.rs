//! Starting wispd on demand from the GUI and the CLI (ADR-003): a hidden, detached process,
//! then polling the control endpoint until it answers.

#[cfg(not(windows))]
use std::process::{Command, Stdio};
use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio::time::{Instant, sleep};
use tracing::debug;
use wisp_core::{ErrorCode, HasErrorCode};

use crate::{Client, ClientError, Endpoint, PeerInfo};

#[cfg(windows)]
const DAEMON_EXE: &str = "wispd.exe";
#[cfg(not(windows))]
const DAEMON_EXE: &str = "wispd";

pub const LAUNCH_WAIT: Duration = Duration::from_secs(10);
const LAUNCH_POLL: Duration = Duration::from_millis(200);

/// The hidden overrides of a test instance, which a launched wispd or wisp-gui must get too:
/// without them it would serve the default endpoint, Docker pipe and distro (GH-194).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceArgs {
    pub endpoint: Option<String>,
    pub docker_pipe: Option<String>,
    pub distro: Option<String>,
}

impl InstanceArgs {
    fn fast_profile(&self) -> bool {
        crate::isolated_task_profile(
            self.distro.as_deref().unwrap_or_default(),
            self.endpoint.as_deref(),
            self.docker_pipe.as_deref().unwrap_or_default(),
            true,
        )
    }

    pub fn to_args(&self) -> Vec<String> {
        [
            ("--endpoint", &self.endpoint),
            ("--docker-pipe", &self.docker_pipe),
            ("--distro", &self.distro),
        ]
        .into_iter()
        .filter_map(|(flag, value)| Some([flag.to_owned(), value.clone()?]))
        .flatten()
        .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonLauncher {
    program: PathBuf,
    instance: InstanceArgs,
}

impl DaemonLauncher {
    pub fn new(program: PathBuf, instance: InstanceArgs) -> Self {
        Self { program, instance }
    }

    pub fn next_to(exe_dir: &Path, instance: InstanceArgs) -> Option<Self> {
        let program = exe_dir.join(DAEMON_EXE);
        program.is_file().then(|| Self::new(program, instance))
    }

    /// The wispd installed next to the running executable.
    pub fn next_to_current_exe(instance: InstanceArgs) -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        Self::next_to(exe.parent()?, instance)
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn args(&self) -> Vec<String> {
        let mut args = self.instance.to_args();
        if self.instance.fast_profile() {
            // An older daemon must reject this invocation before starting
            // an engine in WSL's shared network namespace.
            args.push("--fast-profile".to_owned());
        }
        args
    }

    pub fn launch(&self) -> io::Result<()> {
        let mut args = self.args();
        if self.instance.fast_profile() && wisp_core::paths::fast_ephemeral_mib()? != 0 {
            // A daemon predating disposable stores must fail before it can
            // silently leave session data on the profile disk.
            args.push("--fast-ephemeral".to_owned());
        }
        if self.instance.fast_profile() && wisp_core::paths::fast_disk() {
            args.push("--fast-disk".to_owned());
        }
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        spawn_detached(&self.program, &args).map(drop)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("wispd is not running, and there is no {DAEMON_EXE} next to this program to start")]
    NoDaemon,
    #[error("cannot start {}: {source}", program.display())]
    Spawn {
        program: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl HasErrorCode for LaunchError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Client(e) => e.code(),
            Self::NoDaemon => ErrorCode::IpcUnavailable,
            Self::Spawn { .. } => ErrorCode::Io,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connected {
    AlreadyRunning,
    Launched,
}

/// Connects to wispd and starts it first when it is not running.
pub async fn connect_or_launch(
    endpoint: &Endpoint,
    peer: PeerInfo,
    launcher: Option<&DaemonLauncher>,
    wait: Duration,
) -> Result<(Client, Connected), LaunchError> {
    match Client::connect(endpoint, peer.clone()).await {
        Ok(client) => return Ok((client, Connected::AlreadyRunning)),
        Err(ClientError::Unavailable { .. }) => {}
        Err(e) => return Err(e.into()),
    }
    let launcher = launcher.ok_or(LaunchError::NoDaemon)?;
    launcher.launch().map_err(|source| LaunchError::Spawn {
        program: launcher.program.clone(),
        source,
    })?;
    let deadline = Instant::now() + wait;
    let mut pause = if launcher.instance.fast_profile() {
        Duration::from_millis(5)
    } else {
        LAUNCH_POLL
    };
    loop {
        sleep(pause).await;
        pause = (pause * 2).min(LAUNCH_POLL);
        match Client::connect(endpoint, peer.clone()).await {
            Ok(client) => return Ok((client, Connected::Launched)),
            Err(e @ ClientError::Unavailable { .. }) if Instant::now() < deadline => {
                debug!(error = %e, "waiting for wispd");
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Starts a hidden process that outlives the caller and inherits none of its handles (GH-82).
#[cfg(windows)]
pub fn spawn_detached(program: &Path, args: &[&OsStr]) -> io::Result<u32> {
    crate::win32::spawn_detached(program, &command_line(program, args))
}

#[cfg(not(windows))]
pub fn spawn_detached(program: &Path, args: &[&OsStr]) -> io::Result<u32> {
    let mut command = Command::new(program);
    if let Some(dir) = program.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        command.current_dir(dir);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|child| child.id())
}

/// Quotes the arguments the way `CommandLineToArgvW` and the C runtime split them again.
#[cfg(windows)]
fn command_line(program: &Path, args: &[&OsStr]) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let mut line = vec![QUOTE];
    line.extend(program.as_os_str().encode_wide());
    line.push(QUOTE);
    for arg in args {
        line.push(u16::from(b' '));
        let wide: Vec<u16> = arg.encode_wide().collect();
        let plain = !wide.is_empty()
            && !wide
                .iter()
                .any(|&c| c == QUOTE || c == u16::from(b' ') || c == u16::from(b'\t'));
        if plain {
            line.extend(wide);
            continue;
        }
        line.push(QUOTE);
        let mut backslashes = 0;
        for c in wide {
            if c == BACKSLASH {
                backslashes += 1;
            } else {
                if c == QUOTE {
                    line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
                }
                backslashes = 0;
            }
            line.push(c);
        }
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_isolated_profile_cannot_launch_a_legacy_daemon() {
        let distro = "wisp-test-fast-0123456789abcdef0123456789abcdef";
        let launcher = DaemonLauncher::new(
            PathBuf::from("wispd"),
            InstanceArgs {
                endpoint: Some(format!("{distro}-control")),
                docker_pipe: Some(format!("{distro}-docker")),
                distro: Some(distro.into()),
            },
        );
        assert_eq!(launcher.args().last().unwrap(), "--fast-profile");
    }

    #[test]
    fn finds_the_daemon_next_to_the_app() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            DaemonLauncher::next_to(dir.path(), InstanceArgs::default()),
            None,
        );

        std::fs::write(dir.path().join(DAEMON_EXE), b"").unwrap();
        let launcher = DaemonLauncher::next_to(dir.path(), InstanceArgs::default()).unwrap();
        assert_eq!(launcher.program(), dir.path().join(DAEMON_EXE));
        assert!(launcher.args().is_empty());
    }

    /// GH-194.
    #[test]
    fn a_launched_daemon_gets_the_whole_instance() {
        let launcher = DaemonLauncher::new(
            PathBuf::from("wispd"),
            InstanceArgs {
                endpoint: Some("wisp-test-review".to_owned()),
                docker_pipe: Some("wisp-test-review-docker".to_owned()),
                distro: Some("wisp-test-review".to_owned()),
            },
        );
        assert_eq!(
            launcher.args(),
            [
                "--endpoint",
                "wisp-test-review",
                "--docker-pipe",
                "wisp-test-review-docker",
                "--distro",
                "wisp-test-review",
            ],
        );
        let pipe_only = InstanceArgs {
            docker_pipe: Some("wisp-test-pipe".to_owned()),
            ..InstanceArgs::default()
        };
        assert_eq!(pipe_only.to_args(), ["--docker-pipe", "wisp-test-pipe"]);
    }

    #[tokio::test]
    async fn without_a_launcher_a_missing_daemon_is_reported() {
        let endpoint =
            Endpoint::named(&format!("wisp-test-launch-{}", std::process::id())).unwrap();
        let err = connect_or_launch(&endpoint, PeerInfo::new("test"), None, LAUNCH_WAIT)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, LaunchError::NoDaemon), "{err}");
        assert_eq!(err.code(), ErrorCode::IpcUnavailable);
    }

    #[cfg(windows)]
    #[test]
    fn arguments_are_quoted_for_the_c_runtime() {
        let line = command_line(
            Path::new(r"C:\Program Files\Wisp\wispd.exe"),
            &[
                "--endpoint",
                "a b",
                r#"say "hi""#,
                r"C:\dir with space\",
                r"back\slash",
                "",
            ]
            .map(OsStr::new),
        );
        assert_eq!(
            String::from_utf16(&line).unwrap(),
            r#""C:\Program Files\Wisp\wispd.exe" --endpoint "a b" "say \"hi\"" "C:\dir with space\\" back\slash """#,
        );
    }

    /// GH-82: run as `out=$(wisp start)`, the caller must return while the launched process
    /// keeps running. This test runs itself again as that caller, with its output captured.
    #[cfg(windows)]
    #[test]
    fn a_launched_process_does_not_keep_the_callers_output_open() {
        const CALLER: &str = "WISP_TEST_LAUNCH_CALLER";
        const NAME: &str =
            "launcher::tests::a_launched_process_does_not_keep_the_callers_output_open";
        if std::env::var_os(CALLER).is_some() {
            let ping =
                PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\PING.EXE");
            let pid = spawn_detached(&ping, &["-n", "10", "127.0.0.1"].map(OsStr::new)).unwrap();
            println!("launched {pid}");
            return;
        }
        let started = std::time::Instant::now();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CALLER, "1")
            .output()
            .unwrap();
        let elapsed = started.elapsed();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let pid = stdout
            .lines()
            .find_map(|line| line.split_once("launched "))
            .map(|(_, pid)| pid.trim().to_owned());
        if let Some(pid) = &pid {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", pid, "/F"])
                .output();
        }
        assert!(output.status.success(), "{output:?}");
        assert!(pid.is_some(), "{stdout}");
        assert!(
            elapsed < Duration::from_secs(5),
            "the caller's captured output stayed open for {elapsed:?}, until the child ended",
        );
    }

    /// GH-93: a daemon that kept the caller's directory as its own would keep that folder from
    /// being deleted for as long as it runs.
    #[cfg(windows)]
    #[test]
    fn a_launched_process_runs_in_its_own_directory() {
        let caller = tempfile::tempdir().unwrap();
        let out = caller.path().join("cwd.txt");
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\cmd.exe");
        spawn_detached(
            &cmd,
            &[OsStr::new("/c"), OsStr::new("cd>"), out.as_os_str()],
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let cwd = loop {
            if let Ok(text) = std::fs::read_to_string(&out)
                && text.ends_with('\n')
            {
                break text;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cmd.exe wrote nothing",
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(
            cwd.trim()
                .eq_ignore_ascii_case(cmd.parent().unwrap().to_str().unwrap()),
            "{cwd}",
        );
    }

    #[tokio::test]
    async fn a_launcher_that_cannot_spawn_is_reported() {
        let endpoint =
            Endpoint::named(&format!("wisp-test-launch-spawn-{}", std::process::id())).unwrap();
        let launcher = DaemonLauncher::new(
            PathBuf::from("does-not-exist-wispd"),
            InstanceArgs::default(),
        );
        let err = connect_or_launch(
            &endpoint,
            PeerInfo::new("test"),
            Some(&launcher),
            LAUNCH_WAIT,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, LaunchError::Spawn { .. }), "{err}");
    }
}
