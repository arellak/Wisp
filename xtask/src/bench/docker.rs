use std::{
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};

pub const SHORT: Duration = Duration::from_secs(120);
pub const LONG: Duration = Duration::from_secs(1800);

/// The bundled docker CLI against one engine, with a docker config of its own.
pub struct Docker {
    exe: PathBuf,
    host: String,
    config: PathBuf,
}

/// Runs a command, killing its process tree after `limit`.
pub fn run_limited(mut cmd: Command, limit: Duration) -> anyhow::Result<Output> {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot start {:?}", cmd.get_program()))?;
    let pid = child.id();
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(child.wait_with_output());
    });
    match finished.recv_timeout(limit) {
        Ok(output) => Ok(output?),
        Err(_) => {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            bail!("{:?} did not finish within {limit:?}", cmd.get_program())
        }
    }
}

pub fn checked(what: &str, output: Output) -> anyhow::Result<String> {
    if !output.status.success() {
        bail!(
            "{what} failed ({}): {}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim(),
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

impl Docker {
    /// Copies the bundled plugins into `config/cli-plugins`, so the CLI never reads the user's
    /// docker config.
    pub fn new(dist: &Path, pipe: &str, config: PathBuf) -> anyhow::Result<Self> {
        let plugins = config.join("cli-plugins");
        std::fs::create_dir_all(&plugins)
            .with_context(|| format!("cannot create {}", plugins.display()))?;
        for plugin in ["docker-buildx.exe", "docker-compose.exe"] {
            std::fs::copy(dist.join("cli-plugins").join(plugin), plugins.join(plugin))
                .with_context(|| format!("cannot copy {plugin}"))?;
        }
        Ok(Self {
            exe: dist.join("bin").join("docker.exe"),
            host: format!("npipe:////./pipe/{pipe}"),
            config,
        })
    }

    pub fn config(&self) -> &Path {
        &self.config
    }

    pub fn command<S: AsRef<std::ffi::OsStr>>(&self, args: &[S]) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args(args)
            .env("DOCKER_HOST", &self.host)
            .env("DOCKER_CONFIG", &self.config)
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_API_VERSION")
            .env_remove("BUILDX_BUILDER")
            .env_remove("BUILDKIT_HOST")
            .env_remove("COMPOSE_PROJECT_NAME")
            .env_remove("COMPOSE_FILE");
        cmd
    }

    pub fn run<S: AsRef<std::ffi::OsStr>>(
        &self,
        args: &[S],
        limit: Duration,
    ) -> anyhow::Result<String> {
        let what = format!(
            "docker {}",
            args.iter()
                .map(|a| a.as_ref().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" "),
        );
        checked(&what, run_limited(self.command(args), limit)?)
    }

    pub fn timed<S: AsRef<std::ffi::OsStr>>(
        &self,
        args: &[S],
        limit: Duration,
    ) -> anyhow::Result<Duration> {
        let started = Instant::now();
        self.run(args, limit)?;
        Ok(started.elapsed())
    }

    pub fn ping(&self) -> anyhow::Result<String> {
        self.run(
            &[
                "version",
                "--format",
                "{{.Server.Version}}|{{.Server.Platform.Name}}",
            ],
            SHORT,
        )
        .map(|text| text.trim().to_owned())
    }
}
