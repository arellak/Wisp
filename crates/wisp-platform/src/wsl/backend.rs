use std::path::PathBuf;

use tokio::sync::OnceCell;
use tracing::{info, warn};
use wisp_core::Paths;

use super::{DistroName, WslAnchor, bundle, cli, detect};
use crate::engine::{AgentConnector, Backend, HostError, Launched, Release};

pub const BUNDLE_FILE: &str = "wisp-distro.tar.gz";
pub const AGENT_PROGRAM: &str = "/usr/local/bin/wisp-agent";

const READ_RELEASE: &str = "cat /etc/wisp-release 2>/dev/null || true";
/// Unpacks the new image over the old one. Only paths in the image are written, so the engine
/// data stays; excluding its directories is a second guard. The other excludes are mounted by
/// WSL at boot and cannot be replaced (`/init` is busy).
const UPGRADE: &str = "set -eu; tar -xzpf - -C / \
    --exclude ./var/lib/docker --exclude ./var/lib/containerd \
    --exclude ./init --exclude ./dev --exclude ./proc --exclude ./sys --exclude ./run \
    --exclude ./mnt --exclude ./tmp --exclude ./usr/lib/wsl";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslBackendConfig {
    pub distro: DistroName,
    pub install_dir: PathBuf,
    pub bundle: PathBuf,
    pub agent_program: String,
    pub agent_args: Vec<String>,
}

impl WslBackendConfig {
    pub fn new(distro: DistroName, paths: &Paths) -> Self {
        Self {
            distro,
            install_dir: paths.distro_dir(),
            bundle: paths.resources_dir.join(BUNDLE_FILE),
            agent_program: AGENT_PROGRAM.to_owned(),
            agent_args: vec!["serve".to_owned()],
        }
    }
}

/// Runs the engine in its own WSL 2 distro (ADR-002, ADR-010).
pub struct WslBackend<C> {
    config: WslBackendConfig,
    connector: C,
    bundled: OnceCell<Option<Release>>,
}

impl<C: AgentConnector> WslBackend<C> {
    pub fn new(config: WslBackendConfig, connector: C) -> Self {
        Self {
            config,
            connector,
            bundled: OnceCell::new(),
        }
    }

    pub fn config(&self) -> &WslBackendConfig {
        &self.config
    }

    fn bundle_file(&self) -> Result<std::fs::File, HostError> {
        let path = &self.config.bundle;
        std::fs::File::open(path).map_err(|source| match source.kind() {
            std::io::ErrorKind::NotFound => HostError::BundleMissing { path: path.clone() },
            _ => HostError::BundleUnreadable {
                path: path.clone(),
                source,
            },
        })
    }
}

impl<C: AgentConnector> Backend for WslBackend<C> {
    type Link = C::Link;
    type Anchor = WslAnchor;

    async fn preflight(&self) -> Result<(), HostError> {
        let info = detect::detect().await?;
        info!(
            wsl = %info.version.wsl,
            kernel = info.version.kernel.as_deref(),
            "WSL detected",
        );
        for problem in info.problems() {
            warn!(problem = %problem, "WSL problem");
        }
        info.ensure_usable().map_err(HostError::from)
    }

    async fn is_installed(&self) -> Result<bool, HostError> {
        Ok(cli::is_registered(&self.config.distro).await?)
    }

    async fn bundled_release(&self) -> Result<Option<Release>, HostError> {
        let path = self.config.bundle.clone();
        self.bundled
            .get_or_try_init(|| async move {
                if !path.is_file() {
                    return Ok(None);
                }
                let read = path.clone();
                tokio::task::spawn_blocking(move || bundle::read_release(&read))
                    .await
                    .map_err(|e| HostError::BundleUnreadable {
                        path: path.clone(),
                        source: std::io::Error::other(e),
                    })?
                    .map_err(|source| HostError::BundleUnreadable { path, source })
            })
            .await
            .cloned()
    }

    async fn installed_release(&self) -> Result<Option<Release>, HostError> {
        let text = cli::exec(&self.config.distro, "/bin/sh", &["-c", READ_RELEASE]).await?;
        Ok(Release::parse(&text))
    }

    async fn install(&self) -> Result<(), HostError> {
        let distro = &self.config.distro;
        let dir = &self.config.install_dir;
        drop(self.bundle_file()?);
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|source| HostError::Io {
                path: dir.clone(),
                source,
            })?;
        info!(distro = %distro, dir = %dir.display(), "importing the engine distro");
        cli::import(distro, dir, &self.config.bundle).await?;
        if let Err(e) = cli::set_sparse(distro).await {
            warn!(error = %e, "cannot switch the distro disk to sparse");
        }
        Ok(())
    }

    async fn upgrade(&self) -> Result<(), HostError> {
        let distro = &self.config.distro;
        let image = self.bundle_file()?;
        cli::terminate(distro).await?;
        cli::exec_with_stdin(distro, "/bin/sh", &["-c", UPGRADE], image).await?;
        cli::terminate(distro).await?;
        Ok(())
    }

    async fn launch(&self) -> Result<Launched<C::Link, WslAnchor>, HostError> {
        let (anchor, io) = WslAnchor::spawn(
            &self.config.distro,
            &self.config.agent_program,
            &self.config.agent_args,
        )?;
        Ok(Launched {
            link: self.connector.connect(io),
            anchor,
        })
    }

    async fn halt(&self) -> Result<(), HostError> {
        Ok(cli::terminate(&self.config.distro).await?)
    }
}
