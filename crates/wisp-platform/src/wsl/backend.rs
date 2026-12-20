use std::{fs::File, io::Seek, path::PathBuf, sync::Arc};

use tokio::sync::OnceCell;
use tracing::{info, warn};
use wisp_core::Paths;

use super::{
    DistroName, WslAnchor, WslDisk,
    bundle::{self, Image},
    cli, detect, fast_disk, lxss, park,
};
use crate::{
    disk::{DiskControl, SparseOutcome},
    engine::{AgentConnector, Backend, HostError, Launched, ParkedLaunch, Release},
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

fn verify_imported_release(expected: Release, text: &str) -> Result<(), HostError> {
    let found = Release::parse(text);
    if found.as_ref() == Some(&expected) {
        return Ok(());
    }
    Err(HostError::UpgradeMismatch {
        expected,
        found: found.map_or_else(|| "no release".to_owned(), |release| release.to_string()),
    })
}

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

    // Both the parked carrier and a direct launch after an install, upgrade or
    // restart must use the same private network.
    pub(super) fn launch_args(&self) -> Vec<String> {
        self.launch_args_with(Self::egress_setting)
    }

    /// The standard Alpine image also supports the release probe. Keep the
    /// separate launch for alternate agents and other test images.
    pub(super) fn can_park(&self) -> bool {
        self.distro.is_fast()
            || (!self.distro.is_test()
                && self.agent_program == AGENT_PROGRAM
                && self.agent_args == ["serve"])
    }

    fn egress_setting() -> Option<String> {
        std::env::var("WISP_FAST_EGRESS").ok()
    }

    pub(super) fn launch_args_with(&self, egress: impl FnOnce() -> Option<String>) -> Vec<String> {
        let mut args = self.agent_args.clone();
        if self.distro.is_fast() {
            args.push("--fast-network".to_owned());
            if egress().as_deref() == Some("1") {
                args.push("--fast-egress".to_owned());
            }
        }
        args
    }
}

/// Runs the engine in its own WSL 2 distro (ADR-002, ADR-010).
pub struct WslBackend<C> {
    config: WslBackendConfig,
    connector: C,
    image: OnceCell<Option<Arc<Image>>>,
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

    fn use_fast_disk(&self) -> bool {
        self.config.distro.is_fast() && wisp_core::paths::fast_disk()
    }

    async fn standard_image(&self) -> Result<Option<Arc<Image>>, HostError> {
        let path = self.config.bundle.clone();
        let read = || async move {
            if !path.is_file() {
                return Ok(None);
            }
            let file = path.clone();
            tokio::task::spawn_blocking(move || bundle::read_image(&file))
                .await
                .map_err(|e| HostError::BundleUnreadable {
                    path: path.clone(),
                    source: std::io::Error::other(e),
                })?
                .map(|image| Some(Arc::new(image)))
                .map_err(|source| HostError::BundleUnreadable { path, source })
        };
        self.image.get_or_try_init(read).await.cloned()
    }

    // Keep warm starts on the release peek. Before changing an installation,
    // pin the same archive through validation and extraction, even if a local
    // build replaces the bundle after the daemon starts.
    async fn fast_archive(&self, disk_upgrade: bool) -> Result<(File, Arc<Image>), HostError> {
        let expected = self.bundled_release().await?;
        let path = self.config.bundle.clone();
        let egress = WslBackendConfig::egress_setting().as_deref() == Some("1");
        let (archive, image) = tokio::task::spawn_blocking(move || {
            let mut archive = fast_disk::open_archive(&path, disk_upgrade)?;
            let image = bundle::read_fast_image(&archive, egress)?;
            archive.rewind()?;
            Ok((archive, image))
        })
        .await
        .map_err(std::io::Error::other)
        .and_then(|result| result)
        .map_err(|source| HostError::BundleUnreadable {
            path: self.config.bundle.clone(),
            source,
        })?;
        if image.release() != expected {
            return Err(HostError::BundleUnreadable {
                path: self.config.bundle.clone(),
                source: std::io::Error::other(
                    "the Wisp Fast image release changed during startup. Restart the daemon",
                ),
            });
        }
        Ok((archive, Arc::new(image)))
    }

    async fn record_files(
        &self,
        image: &Image,
        imported: Option<Release>,
    ) -> Result<(), HostError> {
        let distro = &self.config.distro;
        let text = image.files_text().into_bytes();
        // A fresh fast import can confirm the release on this same invocation.
        // During upgrade the release is deliberately written after the file list.
        let script = if imported.is_some() {
            format!("{WRITE_FILES}; {READ_RELEASE}")
        } else {
            WRITE_FILES.to_owned()
        };
        let release = cli::exec_with_input(distro, "/bin/sh", &["-c", &script], text).await?;
        if let Some(expected) = imported {
            verify_imported_release(expected, &release)?;
        }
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
        // Supervisor may immediately boot a parked carrier after this check.
        if self.config.distro.is_fast() {
            let _ = self.bundled_release().await?;
        }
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
        let fast = self.config.distro.is_fast();
        let release = self
            .release
            .get_or_try_init(|| async move {
                if !path.is_file() {
                    if fast {
                        return Err(HostError::BundleMissing { path });
                    }
                    return Ok(None);
                }
                let read = path.clone();
                let release = tokio::task::spawn_blocking(move || bundle::peek_release(&read))
                    .await
                    .map_err(|e| HostError::BundleUnreadable {
                        path: path.clone(),
                        source: std::io::Error::other(e),
                    })?
                    .map_err(|source| HostError::BundleUnreadable {
                        path: path.clone(),
                        source,
                    })?;
                if fast {
                    let egress = WslBackendConfig::egress_setting().as_deref() == Some("1");
                    bundle::validate_fast_release(release.as_ref(), egress)
                        .map_err(|source| HostError::BundleUnreadable { path, source })?;
                }
                Ok(release)
            })
            .await?;
        Ok(release.clone())
    }

    async fn installed_release(&self) -> Result<Option<Release>, HostError> {
        let text = cli::exec(&self.config.distro, "/bin/sh", &["-c", READ_RELEASE]).await?;
        Ok(Release::parse(&text))
    }

    async fn park(&self) -> Result<Option<ParkedLaunch<'_, C::Link, WslAnchor>>, HostError> {
        if !self.config.can_park() {
            return Ok(None);
        }
        park::launch(&self.config, &self.connector).await.map(Some)
    }

    async fn install(&self) -> Result<(), HostError> {
        let distro = &self.config.distro;
        let dir = &self.config.install_dir;
        let checked = if distro.is_fast() {
            Some(self.fast_archive(false).await?)
        } else {
            drop(self.bundle_file()?);
            None
        };
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|source| HostError::Io {
                path: dir.clone(),
                source,
            })?;
        info!(distro = %distro, dir = %dir.display(), "importing the engine distro");
        if self.use_fast_disk() {
            let disk = fast_disk::template(&self.config.bundle).await?;
            fast_disk::check_install_dir(dir).map_err(|source| HostError::Io {
                path: dir.clone(),
                source,
            })?;
            cli::import_disk(distro, dir, &disk).await?;
        } else {
            cli::import(distro, dir, &self.config.bundle).await?;
            self.ensure_sparse().await;
        }
        if let Some((_archive, image)) = checked {
            return self.record_files(&image, image.release()).await;
        }
        if let Some(image) = self.standard_image().await?
            && let Err(e) = self.record_files(&image, None).await
        {
            warn!(error = %e, "cannot record the image's file list");
        }
        Ok(())
    }

    async fn verify_replacement(&self) -> Result<(), HostError> {
        if self.config.distro.is_fast() {
            let _checked = self.fast_archive(false).await?;
            if self.use_fast_disk() {
                fast_disk::template(&self.config.bundle).await?;
            }
            return Ok(());
        }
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
        let (tarball, image) = if distro.is_fast() {
            self.fast_archive(self.use_fast_disk()).await?
        } else {
            let tarball = self.bundle_file()?;
            let image = self
                .standard_image()
                .await?
                .ok_or_else(|| HostError::BundleMissing {
                    path: self.config.bundle.clone(),
                })?;
            (tarball, image)
        };
        let release = image
            .release_text
            .clone()
            .ok_or_else(|| HostError::BundleUnreadable {
                path: self.config.bundle.clone(),
                source: std::io::Error::other("the image has no /etc/wisp-release"),
            })?;
        cli::terminate(distro).await?;
        cli::exec_with_stdin(distro, "/bin/sh", &["-c", UPGRADE_EXTRACT], tarball).await?;
        self.remove_stale(&image).await?;
        self.record_files(&image, None).await?;
        cli::exec_with_input(
            distro,
            "/bin/sh",
            &["-c", WRITE_RELEASE],
            release.into_bytes(),
        )
        .await?;
        // The supervisor reads back /etc/wisp-release and terminates this
        // guest once. Terminating it here would boot it again just to verify.
        Ok(())
    }

    async fn launch(&self) -> Result<Launched<C::Link, WslAnchor>, HostError> {
        let (anchor, io) = WslAnchor::spawn(
            &self.config.distro,
            &self.config.agent_program,
            &self.config.launch_args(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fast_disk_upgrade_returns_the_verified_tarball_rewound_for_extraction() {
        use std::{fs, io::Read};

        use sha2::{Digest, Sha256};

        use crate::engine::{AgentSettings, CarrierConnector};

        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle::tests::upgrade_fixture(dir.path());
        let sums = dir.path().join("distro.vhdx.sha256");
        let bytes = fs::read(&bundle).unwrap();
        let config = WslBackendConfig {
            distro: DistroName::new("wisp-test-fast-0123456789abcdef0123456789abcdef").unwrap(),
            install_dir: dir.path().join("guest"),
            bundle,
            agent_program: String::new(),
            agent_args: Vec::new(),
        };
        let fast = WslBackend::new(config, CarrierConnector::new(AgentSettings::default()));
        assert!(fast.fast_archive(false).await.is_ok());
        assert!(fast.fast_archive(true).await.is_err());
        let sha: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        fs::write(&sums, format!("{sha} {}\n", "a".repeat(64))).unwrap();
        let (mut file, image) = fast.fast_archive(true).await.unwrap();
        assert_eq!(image.release(), fast.bundled_release().await.unwrap());
        let mut stdin = Vec::new();
        file.read_to_end(&mut stdin).unwrap();
        assert_eq!(stdin, bytes);
        drop(file);
        fs::write(&sums, format!("{} {sha}\n", "a".repeat(64))).unwrap();
        assert!(matches!(
            fast.fast_archive(true).await,
            Err(HostError::BundleUnreadable { .. }),
        ));
    }

    #[test]
    fn two_fast_bundles_from_one_dirty_commit_still_compare_payloads() {
        let stamp = "WISP_DISTRO_VERSION=0.3.0\nBUILD_COMMIT=a-dirty\n";
        let first = format!("{stamp}PAYLOAD_SHA256={}\n", "a".repeat(64));
        let second = format!("{stamp}PAYLOAD_SHA256={}\n", "b".repeat(64));
        let expected = Release::parse(&second).unwrap();
        assert!(matches!(
            verify_imported_release(expected, &first),
            Err(HostError::UpgradeMismatch { .. }),
        ));
    }

    #[test]
    fn a_fresh_fast_import_needs_the_entire_expected_release_before_launch() {
        let wanted = "WISP_DISTRO_VERSION=0.1.0\nBUILD_COMMIT=a\nBUILD_DATE=x\n";
        let expected = Release::parse(wanted).unwrap();
        assert!(verify_imported_release(expected.clone(), wanted).is_ok());
        for actual in [
            "",
            "WISP_DISTRO_VERSION=0.1.0\n",
            "WISP_DISTRO_VERSION=0.1.0\nBUILD_COMMIT=a\nBUILD_DATE=y\n",
        ] {
            assert!(matches!(
                verify_imported_release(expected.clone(), actual),
                Err(HostError::UpgradeMismatch { .. }),
            ));
        }
    }
}
