use std::{io, os::unix::process::ExitStatusExt, path::PathBuf, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    net::UnixStream,
    process::{Child, Command},
    time::sleep,
};
use wisp_agent_proto::{LogSource, Versions};

use super::{docker, oom, sys};
use crate::{
    daemon_json::CONTAINERD_SOCKET,
    log::Logger,
    logfmt,
    supervisor::{BoxFuture, ChildProcess, Component, ExitInfo, Launcher},
};

const BIN_DIR: &str = "/usr/local/bin";
const READY_POLL: Duration = Duration::from_millis(50);
const ENGINE_ENV: [(&str, &str); 3] = [
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
    ("HOME", "/root"),
    ("TMPDIR", "/tmp"),
];
const CONTAINERD_OOM_SCORE_ADJ: i32 = -999;
const DOCKERD_OOM_SCORE_ADJ: i32 = -500;

pub struct EngineLauncher {
    logger: Logger,
    daemon_json: PathBuf,
}

impl EngineLauncher {
    pub fn new(logger: Logger, daemon_json: PathBuf) -> Self {
        Self {
            logger,
            daemon_json,
        }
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
        tokio::spawn(async move {
            let mut lines = BufReader::new(output).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                logger.forward(logfmt::parse(source, &line));
            }
        });
    }
}

impl Launcher for EngineLauncher {
    type Child = EngineChild;

    fn spawn(&mut self, component: Component) -> io::Result<EngineChild> {
        let mut child = self.command(component).spawn()?;
        let (source, score) = match component {
            Component::Containerd => (LogSource::Containerd, CONTAINERD_OOM_SCORE_ADJ),
            Component::Dockerd => (LogSource::Dockerd, DOCKERD_OOM_SCORE_ADJ),
        };
        if let Some(pid) = child.id()
            && let Err(e) = oom::set_score_adj(&pid.to_string(), score)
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
        Box::pin(async move {
            loop {
                let ready = match component {
                    Component::Containerd => UnixStream::connect(CONTAINERD_SOCKET).await.map(drop),
                    Component::Dockerd => docker::ping().await,
                };
                if ready.is_ok() {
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
