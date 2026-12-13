use std::path::PathBuf;

use tokio::sync::OnceCell;
use tracing::{info, warn};
use wisp_core::Paths;

use super::{
    DistroName, WslAnchor, WslDisk,
    bundle::{self, Image},
    cli, detect, lxss,
};
use crate::{
    disk::{DiskControl, SparseOutcome},
    engine::{AgentConnector, Backend, HostError, Launched, Release},
};

pub const BUNDLE_FILE: &str = "wisp-distro.tar.gz";
pub const AGENT_PROGRAM: &str = "/usr/local/bin/wisp-agent";

const READ_RELEASE: &str = "cat /etc/wisp-release 2>/dev/null || true";
const READ_FILES: &str = "cat /usr/lib/wisp/image-files 2>/dev/null || true";
/// Unpacks the new image over the old one. Only paths in the image are written, so the engine
/// data stays; excluding its directories is a second guard. The other excludes are mounted by
/// WSL at boot and cannot be replaced (`/init` is busy). The release file is written last, on
/// its own, so an interrupted upgrade still looks outdated and runs again.
pub const UPGRADE_EXTRACT: &str = "set -eu; tar -xzpf - -C / \
    --exclude ./etc/wisp-release \
    --exclude ./var/lib/docker --exclude ./var/lib/containerd \
    --exclude ./init --exclude ./dev --exclude ./proc --exclude ./sys --exclude ./run \
    --exclude ./mnt --exclude ./tmp --exclude ./usr/lib/wsl";
/// Reads stale paths from stdin, deepest first: files and links go, directories only when empty.
const REMOVE_STALE: &str = "set -u; while IFS= read -r p; do \
    if [ -d \"$p\" ] && [ ! -L \"$p\" ]; then rmdir \"$p\" 2>/dev/null || true; \
    else rm -f \"$p\"; fi; done";
const WRITE_FILES: &str = "set -eu; mkdir -p /usr/lib/wisp; \
    cat > /usr/lib/wisp/image-files.tmp; mv -f /usr/lib/wisp/image-files.tmp /usr/lib/wisp/image-files";
const WRITE_RELEASE: &str =
    "set -eu; cat > /etc/wisp-release.tmp; mv -f /etc/wisp-release.tmp /etc/wisp-release";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslBackendConfig {
    pub distro: DistroName,
    pub install_dir: PathBuf,
    pub bundle: PathBuf,
    pub agent_program: String,
    pub agent_args: Vec<String>,
}

impl WslBackendConfig {
    pub fn new(distro: DistroName, paths: &Paths) -> Result<Self, super::MoveError> {
        Ok(Self {
            install_dir: super::relocation::resolve_install_dir(paths, &distro, true)?,
            distro,
            bundle: paths.resources_dir.join(BUNDLE_FILE),
            agent_program: AGENT_PROGRAM.to_owned(),
            agent_args: vec!["serve".to_owned()],
        })
    }
}

/// Runs the engine in its own WSL 2 distro (ADR-002, ADR-010).
pub struct WslBackend<C> {
    config: WslBackendConfig,
    connector: C,
    image: OnceCell<Option<Image>>,
    release: OnceCell<Option<Release>>,
}

impl<C: AgentConnector> WslBackend<C> {
    pub fn new(config: WslBackendConfig, connector: C) -> Self {
        Self {
            config,
            connector,
            image: OnceCell::new(),
            release: OnceCell::new(),
        }
    }

    pub fn config(&self) -> &WslBackendConfig {
        &self.config
    }

    async fn image(&self) -> Result<Option<&Image>, HostError> {
        let path = self.config.bundle.clone();
        let image = self
            .image
            .get_or_try_init(|| async move {
                if !path.is_file() {
                    return Ok(None);
                }
                let read = path.clone();
                tokio::task::spawn_blocking(move || bundle::read_image(&read))
                    .await
                    .map_err(|e| HostError::BundleUnreadable {
                        path: path.clone(),
                        source: std::io::Error::other(e),
                    })?
                    .map(Some)
                    .map_err(|source| HostError::BundleUnreadable { path, source })
            })
            .await?;
        Ok(image.as_ref())
    }

    async fn record_files(&self, image: &Image) -> Result<(), HostError> {
        let distro = &self.config.distro;
        let text = image.files_text().into_bytes();
        cli::exec_with_input(distro, "/bin/sh", &["-c", WRITE_FILES], text).await?;
        Ok(())
    }

    async fn remove_stale(&self, image: &Image) -> Result<(), HostError> {
        let distro = &self.config.distro;
        let previous = cli::exec(distro, "/bin/sh", &["-c", READ_FILES]).await?;
        if previous.trim().is_empty() {
            warn!("the installed image has no file list; files it dropped stay in place");
            return Ok(());
        }
        let stale = image.stale(&previous);
        if stale.is_empty() {
            return Ok(());
        }
        info!(count = stale.len(), "removing files the new image dropped");
        let input = stale.iter().fold(String::new(), |mut text, path| {
            text.push_str(path);
            text.push('\n');
            text
        });
        cli::exec_with_input(distro, "/bin/sh", &["-c", REMOVE_STALE], input.into_bytes()).await?;
        Ok(())
    }

    pub fn disk(&self) -> WslDisk {
        WslDisk::new(self.config.distro.clone(), self.config.install_dir.clone())
    }

    /// Sparse mode lets fstrim and online discard return freed blocks to Windows (GH-35).
    async fn ensure_sparse(&self) {
        match self.disk().ensure_sparse().await {
            Ok(SparseOutcome::AlreadySparse) => {}
            Ok(outcome) => info!(?outcome, "the distro disk is sparse now"),
            Err(e) => warn!(error = %e, "cannot switch the distro disk to sparse"),
        }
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
        if lxss::ensure_managed(&self.config.distro, &self.config.install_dir).is_ok() {
            return Ok(true);
        }
        if !cli::is_registered(&self.config.distro).await? {
            return Ok(false);
        }
        lxss::ensure_managed(&self.config.distro, &self.config.install_dir)?;
        Ok(true)
    }

    async fn bundled_release(&self) -> Result<Option<Release>, HostError> {
        let path = self.config.bundle.clone();
        let release = self
            .release
            .get_or_try_init(|| async move {
                if !path.is_file() {
                    return Ok(None);
                }
                let read = path.clone();
                tokio::task::spawn_blocking(move || bundle::peek_release(&read))
                    .await
                    .map_err(|e| HostError::BundleUnreadable {
                        path: path.clone(),
                        source: std::io::Error::other(e),
                    })?
                    .map_err(|source| HostError::BundleUnreadable { path, source })
            })
            .await?;
        Ok(release.clone())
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
        self.ensure_sparse().await;
        if let Some(image) = self.image().await?
            && let Err(e) = self.record_files(image).await
        {
            warn!(error = %e, "cannot record the image's file list");
        }
        Ok(())
    }

    async fn verify_replacement(&self) -> Result<(), HostError> {
        let path = self.config.bundle.clone();
        let image = path.clone();
        tokio::task::spawn_blocking(move || bundle::read_release(&image))
            .await
            .map_err(|_| HostError::NoReplacement)?
            .map_err(|source| HostError::BundleUnreadable { path, source })?
            .ok_or(HostError::NoReplacement)?;
        Ok(())
    }

    async fn remove_installation(&self) -> Result<(), HostError> {
        let distro = &self.config.distro;
        if cli::is_running(distro).await? {
            return Err(HostError::EngineBusy);
        }
        cli::unregister_managed(distro, &self.config.install_dir).await?;
        Ok(())
    }

    async fn upgrade(&self) -> Result<(), HostError> {
        let distro = &self.config.distro;
        let tarball = self.bundle_file()?;
        let image = self
            .image()
            .await?
            .ok_or_else(|| HostError::BundleMissing {
                path: self.config.bundle.clone(),
            })?;
        let release = image
            .release_text
            .clone()
            .ok_or_else(|| HostError::BundleUnreadable {
                path: self.config.bundle.clone(),
                source: std::io::Error::other("the image has no /etc/wisp-release"),
            })?;
        cli::terminate(distro).await?;
        cli::exec_with_stdin(distro, "/bin/sh", &["-c", UPGRADE_EXTRACT], tarball).await?;
        self.remove_stale(image).await?;
        self.record_files(image).await?;
        cli::exec_with_input(
            distro,
            "/bin/sh",
            &["-c", WRITE_RELEASE],
            release.into_bytes(),
        )
        .await?;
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
        cli::terminate(&self.config.distro).await?;
        Ok(())
    }
}
