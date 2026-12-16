use std::{
    io,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{
    io::AsyncRead,
    net::UnixStream,
    process::{Child, Command},
    time::{Instant, sleep, timeout},
};
use wisp_agent_proto::{LogSource, Versions, daemon::CONTAINERD_SOCKET};

use super::{
    docker,
    oom::{self, OomTarget},
    sys,
};
use crate::{
    daemon_file::{ValidateError, Validator},
    log::Logger,
    supervisor::{BoxFuture, ChildProcess, Component, ExitInfo, Launcher},
};

const BIN_DIR: &str = "/usr/local/bin";
const ENGINE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const FAST_NFT_DIR: &str = "/usr/local/libexec/wisp-fast";
const READY_POLL: Duration = Duration::from_millis(10);
const ENGINE_ENV: [(&str, &str); 3] =
    [("PATH", ENGINE_PATH), ("HOME", "/root"), ("TMPDIR", "/tmp")];
const CONTAINERD_OOM_SCORE_ADJ: i32 = -999;
const DOCKERD_OOM_SCORE_ADJ: i32 = -500;
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(30);

/// `dockerd --validate --config-file <candidate>`, with the engine's environment.
pub struct DockerdValidator;

impl Validator for DockerdValidator {
    async fn validate(&self, config_file: &Path) -> Result<(), ValidateError> {
        let output = Command::new(format!("{BIN_DIR}/{}", Component::Dockerd.name()))
            .arg("--validate")
            .arg("--config-file")
            .arg(config_file)
            .env_clear()
            .envs(ENGINE_ENV)
            .current_dir("/")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let output = timeout(VALIDATE_TIMEOUT, output)
            .await
            .map_err(|_| ValidateError::Run(io::ErrorKind::TimedOut.into()))?
            .map_err(ValidateError::Run)?;
        if output.status.success() {
            Ok(())
        } else {
            Err(ValidateError::rejected(
                output.status,
                &output.stderr,
                &output.stdout,
            ))
        }
    }

    fn identity(&self) -> Option<String> {
        use std::os::unix::fs::MetadataExt;
        let path = format!("{BIN_DIR}/{}", Component::Dockerd.name());
        let meta = std::fs::metadata(&path).ok()?;
        Some(format!(
            "{path} dev {} ino {} size {} mtime {}.{} ctime {}.{}",
            meta.dev(),
            meta.ino(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        ))
    }
}

pub struct EngineLauncher {
    logger: Logger,
    daemon_json: PathBuf,
    fast_crun: bool,
    fast_nft: bool,
}

impl EngineLauncher {
    pub fn new(logger: Logger, daemon_json: PathBuf) -> Self {
        Self {
            logger,
            daemon_json,
            fast_crun: false,
            fast_nft: false,
        }
    }

    pub(super) fn with_fast_crun(mut self, enabled: bool) -> Self {
        self.fast_crun = enabled;
        self
    }

    pub(super) fn with_fast_nft(mut self, enabled: bool) -> Self {
        self.fast_nft = enabled;
        self
    }

    fn command(&self, component: Component) -> Command {
        let mut command = Command::new(format!("{BIN_DIR}/{}", component.name()));
        if component == Component::Dockerd {
            command.arg("--config-file").arg(&self.daemon_json);
        }
        command
            .env_clear()
            .envs(ENGINE_ENV)
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        if self.fast_nft && component == Component::Dockerd {
            // Only Moby resolves nft here. The ordinary CLI remains installed
            // at /usr/sbin/nft and handles every other invocation.
            command.env("PATH", format!("{FAST_NFT_DIR}:{ENGINE_PATH}"));
            command.env("WISP_FAST_NFT", "1");
        }
        if self.fast_crun {
            match component {
                // Moby's integrated BuildKit chooses its own OCI command.
                Component::Dockerd => {
                    command.env("DOCKER_BUILDKIT_RUNC_COMMAND", "/usr/local/bin/crun");
                }
                // Only the Fast shim may retire a proven-empty private leaf.
                Component::Containerd => {
                    command.env("WISP_FAST_SHIM_DELETE", "1");
                }
            }
        }
        command
    }

    fn forward<R>(&self, source: LogSource, output: Option<R>)
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let Some(output) = output else {
            return;
        };
        let logger = self.logger.clone();
        tokio::spawn(async move { logger.forward_output(source, output).await });
    }
}

impl Launcher for EngineLauncher {
    type Child = EngineChild;

    fn spawn(&mut self, component: Component) -> io::Result<EngineChild> {
        if component == Component::Containerd {
            remove_stale_socket(&self.logger);
        }
        let mut child = self.command(component).spawn()?;
        let (source, score) = match component {
            Component::Containerd => (LogSource::Containerd, CONTAINERD_OOM_SCORE_ADJ),
            Component::Dockerd => (LogSource::Dockerd, DOCKERD_OOM_SCORE_ADJ),
        };
        if let Some(pid) = child.id()
            && let Err(e) = oom::set_score_adj(OomTarget::Pid(pid), score)
        {
            self.logger.warn(format!(
                "cannot set oom_score_adj of {} ({pid}): {e}",
                component.name(),
            ));
        }
        self.forward(source, child.stdout.take());
        self.forward(source, child.stderr.take());
        self.logger.info(format!(
            "started {} (pid {})",
            component.name(),
            child.id().unwrap_or_default(),
        ));
        Ok(EngineChild { child })
    }

    fn wait_ready(&self, component: Component) -> BoxFuture<io::Result<()>> {
        let logger = self.logger.clone();
        let started = Instant::now();
        Box::pin(async move {
            loop {
                let ready = match component {
                    Component::Containerd => UnixStream::connect(CONTAINERD_SOCKET).await.map(drop),
                    Component::Dockerd => docker::ping().await,
                };
                if ready.is_ok() {
                    logger.info(format!(
                        "{} answers {} ms after its start",
                        component.name(),
                        started.elapsed().as_millis(),
                    ));
                    return Ok(());
                }
                sleep(READY_POLL).await;
            }
        })
    }

    fn versions(&self) -> BoxFuture<Versions> {
        Box::pin(docker::versions(env!("CARGO_PKG_VERSION")))
    }
}

/// dockerd starts beside containerd and retries its dial only while the socket is missing; a
/// stale socket would send it into gRPC's one-second backoff.
fn remove_stale_socket(logger: &Logger) {
    match std::fs::remove_file(CONTAINERD_SOCKET) {
        Ok(()) => logger.info(format!("removed a stale {CONTAINERD_SOCKET}")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => logger.warn(format!("cannot remove {CONTAINERD_SOCKET}: {e}")),
    }
}

pub struct EngineChild {
    child: Child,
}

impl ChildProcess for EngineChild {
    fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    async fn wait(&mut self) -> io::Result<ExitInfo> {
        let status = self.child.wait().await?;
        Ok(match (status.code(), status.signal()) {
            (Some(code), _) => ExitInfo::Code(code),
            (None, Some(signal)) => ExitInfo::Signal(signal),
            _ => ExitInfo::Unknown,
        })
    }

    fn terminate(&mut self) -> io::Result<()> {
        match self.child.id() {
            Some(pid) => sys::kill(pid, libc::SIGTERM),
            None => Ok(()),
        }
    }

    fn kill(&mut self) -> io::Result<()> {
        self.child.start_kill()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_firewall_path_is_private_to_the_opted_in_dockerd() {
        for enabled in [false, true] {
            let (logger, _rx) = Logger::new(true);
            let launcher = EngineLauncher::new(logger, PathBuf::from("/etc/docker/daemon.json"))
                .with_fast_nft(enabled);
            for component in [Component::Containerd, Component::Dockerd] {
                let command = launcher.command(component);
                let env = command
                    .as_std()
                    .get_envs()
                    .filter_map(|(k, v)| Some((k, v?)))
                    .collect::<std::collections::BTreeMap<_, _>>();
                let private = enabled && component == Component::Dockerd;
                let expected = if private {
                    format!("{FAST_NFT_DIR}:{ENGINE_PATH}")
                } else {
                    ENGINE_PATH.to_owned()
                };
                assert_eq!(
                    env[std::ffi::OsStr::new("PATH")],
                    std::ffi::OsStr::new(&expected),
                );
                assert_eq!(
                    env.get(std::ffi::OsStr::new("WISP_FAST_NFT")).copied(),
                    private.then_some(std::ffi::OsStr::new("1")),
                );
                assert!(!env.contains_key(std::ffi::OsStr::new("WISP_FAST_SHIM_DELETE")));
            }
        }
    }

    #[test]
    fn fast_crun_passes_each_override_only_to_its_intended_process() {
        for enabled in [false, true] {
            let (logger, _rx) = Logger::new(true);
            let launcher = EngineLauncher::new(logger, PathBuf::from("/etc/docker/daemon.json"))
                .with_fast_crun(enabled);
            for component in [Component::Containerd, Component::Dockerd] {
                let expected = (enabled && component == Component::Dockerd)
                    .then_some(std::ffi::OsStr::new("/usr/local/bin/crun"));
                let command = launcher.command(component);
                let value = |key: &str| {
                    command.as_std().get_envs().find_map(
                        |(name, item)| {
                            if name == key { item } else { None }
                        },
                    )
                };
                assert_eq!(value("DOCKER_BUILDKIT_RUNC_COMMAND"), expected);
                assert_eq!(
                    value("WISP_FAST_SHIM_DELETE"),
                    (enabled && component == Component::Containerd)
                        .then_some(std::ffi::OsStr::new("1")),
                );
            }
        }
    }
}
