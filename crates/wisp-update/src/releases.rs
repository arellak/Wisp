//! Fetching a manifest (signature first) and downloading its installer (hash checked before
//! the file gets its final name).

use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use semver::Version;
use sha2::{Digest, Sha256};
use tracing::info;
use wisp_core::config::UpdateChannel;

use crate::{
    HttpClient, UpdateError, UpdateKey, hex,
    manifest::{Installer, MAX_MANIFEST_BYTES, Manifest},
    signature::{MAX_SIGNATURE_BYTES, ManifestSignature},
    source::ReleaseSource,
};

/// An installer whose bytes matched the signed manifest when it was downloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedInstaller {
    pub path: PathBuf,
    pub installer: Installer,
}

impl VerifiedInstaller {
    /// Hashes the file again, right before it runs: the cache is a plain directory.
    pub fn recheck(&self) -> Result<(), UpdateError> {
        verify_file(&self.path, &self.installer)
    }
}

/// Release lookups; blocking. wispd's tests replace it.
pub trait Releases: Send + Sync + 'static {
    /// The newest release of the channel, signature and contents checked.
    fn latest(&self, channel: UpdateChannel) -> Result<Manifest, UpdateError>;

    /// The manifest of one release, for a downgrade to it.
    fn release(&self, version: &Version) -> Result<Manifest, UpdateError>;

    /// Downloads the installer into `dir` and checks it against the manifest.
    fn download(&self, installer: &Installer, dir: &Path)
    -> Result<VerifiedInstaller, UpdateError>;
}

#[derive(Debug, Clone)]
pub struct GithubReleases {
    client: HttpClient,
    key: UpdateKey,
}

impl GithubReleases {
    pub fn new(key: UpdateKey) -> Self {
        Self::with_client(HttpClient::new(ReleaseSource::github()), key)
    }

    pub fn with_client(client: HttpClient, key: UpdateKey) -> Self {
        Self { client, key }
    }

    fn manifest(&self, url: &str) -> Result<Manifest, UpdateError> {
        let bytes = self.client.get(url, MAX_MANIFEST_BYTES)?;
        let signature = self
            .client
            .get(&ReleaseSource::signature_url(url), MAX_SIGNATURE_BYTES)?;
        self.key
            .verify(&bytes, &ManifestSignature::parse(&signature)?)?;
        Manifest::parse(&bytes, self.client.source())
    }
}

impl Releases for GithubReleases {
    fn latest(&self, channel: UpdateChannel) -> Result<Manifest, UpdateError> {
        self.manifest(&self.client.source().manifest_url(channel))
    }

    fn release(&self, version: &Version) -> Result<Manifest, UpdateError> {
        let manifest = self.manifest(&self.client.source().tagged_manifest_url(version))?;
        if manifest.version != *version {
            return Err(UpdateError::VersionMismatch {
                expected: version.to_string(),
                found: manifest.version.to_string(),
            });
        }
        Ok(manifest)
    }

    fn download(
        &self,
        installer: &Installer,
        dir: &Path,
    ) -> Result<VerifiedInstaller, UpdateError> {
        fs::create_dir_all(dir).map_err(|e| UpdateError::io(dir, e))?;
        let path = dir.join(installer.cache_name());
        if verify_file(&path, installer).is_ok() {
            info!(path = %path.display(), "the installer is already downloaded");
            return Ok(VerifiedInstaller {
                path,
                installer: installer.clone(),
            });
        }
        let partial = dir.join(format!("{}.part", installer.cache_name()));
        let result = self.fetch_into(installer, &partial);
        if let Err(e) = result {
            let _ = fs::remove_file(&partial);
            return Err(e);
        }
        fs::rename(&partial, &path).map_err(|e| UpdateError::io(&path, e))?;
        info!(path = %path.display(), size = installer.size, "downloaded and verified the installer");
        Ok(VerifiedInstaller {
            path,
            installer: installer.clone(),
        })
    }
}

impl GithubReleases {
    fn fetch_into(&self, installer: &Installer, partial: &Path) -> Result<(), UpdateError> {
        let file = File::create(partial).map_err(|e| UpdateError::io(partial, e))?;
        let mut out = HashingWriter::new(BufWriter::new(file));
        let size = self
            .client
            .download(&installer.url, installer.size, &mut out)?;
        let (writer, digest) = out.finish();
        writer
            .into_inner()
            .map_err(|e| UpdateError::io(partial, e.into_error()))?
            .sync_all()
            .map_err(|e| UpdateError::io(partial, e))?;
        check(installer, size, &digest)
    }
}

/// Hashes the file and compares size and SHA256 with the manifest.
pub fn verify_file(path: &Path, installer: &Installer) -> Result<(), UpdateError> {
    let file = File::open(path).map_err(|e| UpdateError::io(path, e))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|e| UpdateError::io(path, e))?;
        if read == 0 {
            break;
        }
        size += read as u64;
        hasher.update(&buffer[..read]);
    }
    check(installer, size, &hex::encode(&hasher.finalize()))
}

fn check(installer: &Installer, size: u64, sha256: &str) -> Result<(), UpdateError> {
    if size != installer.size {
        return Err(UpdateError::SizeMismatch {
            expected: installer.size,
            actual: size,
        });
    }
    if sha256 != installer.sha256 {
        return Err(UpdateError::HashMismatch {
            expected: installer.sha256.clone(),
            actual: sha256.to_owned(),
        });
    }
    Ok(())
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> (W, String) {
        (self.inner, hex::encode(&self.hasher.finalize()))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SecretKey,
        http::tests::{FakeServer, Reply},
        manifest::tests::sample,
    };

    const MSI: &[u8] = b"pretend this is an MSI package";

    fn sha256(bytes: &[u8]) -> String {
        hex::encode(&Sha256::digest(bytes))
    }

    struct Release {
        server: FakeServer,
        key: SecretKey,
        manifest: Manifest,
    }

    impl Release {
        /// Publishes a signed manifest for `version` and its MSI as the latest release.
        fn publish(version: &str) -> Self {
            let server = FakeServer::start();
            let key = SecretKey::generate().unwrap();
            let manifest = sample(&server.source(), version, &sha256(MSI), MSI.len() as u64);
            let release = Self {
                server,
                key,
                manifest,
            };
            release.serve(&release.manifest.to_json().unwrap(), None);
            release.server.route(
                &release.manifest.installers[0].url,
                Reply::Body(MSI.to_vec()),
            );
            release
        }

        fn serve(&self, bytes: &[u8], signature: Option<String>) {
            let signature = signature.unwrap_or_else(|| self.key.sign(bytes).to_file());
            let source = self.server.source();
            let tag = format!("v{}", self.manifest.version);
            for url in [
                source.manifest_url(UpdateChannel::Stable),
                source.asset_url(&tag, "latest.json"),
            ] {
                self.server.route(&url, Reply::Body(bytes.to_vec()));
                self.server.route(
                    &ReleaseSource::signature_url(&url),
                    Reply::Body(signature.clone().into_bytes()),
                );
            }
        }

        fn client(&self) -> GithubReleases {
            GithubReleases::with_client(HttpClient::new(self.server.source()), self.key.public())
        }
    }

    #[test]
    fn a_signed_manifest_and_its_installer_are_accepted() {
        let release = Release::publish("0.2.0");
        let releases = release.client();
        let manifest = releases.latest(UpdateChannel::Stable).unwrap();
        assert_eq!(manifest, release.manifest);
        let dir = tempfile::tempdir().unwrap();
        let verified = releases
            .download(&manifest.installers[0], dir.path())
            .unwrap();
        assert_eq!(fs::read(&verified.path).unwrap(), MSI);
        let name = format!("Wisp-0.2.0-x64-{}.msi", &sha256(MSI)[..16]);
        assert_eq!(verified.path, dir.path().join(&name));
        verified.recheck().unwrap();
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no .part file is left",
        );

        let requests = release.server.requests().len();
        releases
            .download(&manifest.installers[0], dir.path())
            .unwrap();
        assert_eq!(
            release.server.requests().len(),
            requests,
            "a verified download is reused",
        );
    }

    #[test]
    fn a_tampered_manifest_is_rejected() {
        let release = Release::publish("0.2.0");
        let mut tampered = release.manifest.clone();
        tampered.installers[0].url = release
            .server
            .source()
            .asset_url("v0.2.0", "Wisp-evil-x64.msi");
        let original = release.manifest.to_json().unwrap();
        let signature = release.key.sign(&original).to_file();
        release.serve(&tampered.to_json().unwrap(), Some(signature));
        let err = release.client().latest(UpdateChannel::Stable).unwrap_err();
        assert!(matches!(err, UpdateError::BadSignature), "{err}");
        assert!(err.is_rejection());
    }

    #[test]
    fn a_manifest_signed_by_another_key_is_rejected() {
        let release = Release::publish("0.2.0");
        let bytes = release.manifest.to_json().unwrap();
        let foreign = SecretKey::generate().unwrap().sign(&bytes).to_file();
        release.serve(&bytes, Some(foreign));
        assert!(matches!(
            release.client().latest(UpdateChannel::Stable),
            Err(UpdateError::BadSignature),
        ));
    }

    #[test]
    fn a_missing_or_garbled_signature_is_rejected() {
        let release = Release::publish("0.2.0");
        release.serve(
            &release.manifest.to_json().unwrap(),
            Some("not a signature".to_owned()),
        );
        assert!(matches!(
            release.client().latest(UpdateChannel::Stable),
            Err(UpdateError::BadSignature),
        ));
        let url = ReleaseSource::signature_url(
            &release.server.source().manifest_url(UpdateChannel::Stable),
        );
        release.server.route(&url, Reply::Status(404));
        assert!(matches!(
            release.client().latest(UpdateChannel::Stable),
            Err(UpdateError::Status { status: 404, .. }),
        ));
    }

    #[test]
    fn a_signed_manifest_pointing_elsewhere_is_rejected() {
        let release = Release::publish("0.2.0");
        let mut foreign = release.manifest.clone();
        foreign.installers[0].url = "https://evil.example/Wisp-0.2.0-x64.msi".to_owned();
        let bytes = serde_json::to_vec(&foreign).unwrap();
        release.serve(&bytes, None);
        let err = release.client().latest(UpdateChannel::Stable).unwrap_err();
        assert!(matches!(err, UpdateError::UrlRejected { .. }), "{err}");
    }

    #[test]
    fn a_tampered_installer_is_rejected_and_removed() {
        let release = Release::publish("0.2.0");
        let installer = &release.manifest.installers[0];
        let mut evil = MSI.to_vec();
        evil[0] ^= 1;
        release
            .server
            .route(&installer.url, Reply::Body(evil.clone()));
        let dir = tempfile::tempdir().unwrap();
        let err = release
            .client()
            .download(installer, dir.path())
            .unwrap_err();
        assert!(matches!(err, UpdateError::HashMismatch { .. }), "{err}");
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());

        release
            .server
            .route(&installer.url, Reply::Body(MSI[1..].to_vec()));
        let err = release
            .client()
            .download(installer, dir.path())
            .unwrap_err();
        assert!(matches!(err, UpdateError::SizeMismatch { .. }), "{err}");

        let mut longer = MSI.to_vec();
        longer.push(b'!');
        release.server.route(&installer.url, Reply::Body(longer));
        let err = release
            .client()
            .download(installer, dir.path())
            .unwrap_err();
        assert!(matches!(err, UpdateError::TooLarge { .. }), "{err}");
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
    }

    #[test]
    fn an_installer_changed_after_the_download_fails_the_recheck() {
        let release = Release::publish("0.2.0");
        let dir = tempfile::tempdir().unwrap();
        let verified = release
            .client()
            .download(&release.manifest.installers[0], dir.path())
            .unwrap();
        let mut bytes = fs::read(&verified.path).unwrap();
        bytes[3] ^= 0x20;
        fs::write(&verified.path, bytes).unwrap();
        assert!(matches!(
            verified.recheck(),
            Err(UpdateError::HashMismatch { .. }),
        ));
        let replaced = release
            .client()
            .download(&release.manifest.installers[0], dir.path())
            .unwrap();
        replaced.recheck().unwrap();
    }

    /// GH-197: `Wisp-0.2.0-x64.msi` of 0.2.0-beta.1 and of 0.2.0.
    #[test]
    fn packages_that_share_a_file_name_are_kept_apart() {
        let release = Release::publish("0.2.0");
        let stable = release.manifest.installers[0].clone();
        let beta_bytes = b"the 0.2.0-beta.1 package".to_vec();
        let beta = Installer {
            url: release
                .server
                .source()
                .asset_url("v0.2.0-beta.1", "Wisp-0.2.0-x64.msi"),
            sha256: sha256(&beta_bytes),
            size: beta_bytes.len() as u64,
            ..stable.clone()
        };
        assert_eq!(beta.file_name(), stable.file_name());
        release
            .server
            .route(&beta.url, Reply::Body(beta_bytes.clone()));
        let dir = tempfile::tempdir().unwrap();
        let releases = release.client();
        let newer = releases.download(&stable, dir.path()).unwrap();
        let older = releases.download(&beta, dir.path()).unwrap();
        assert_ne!(newer.path, older.path);
        newer.recheck().unwrap();
        older.recheck().unwrap();
        assert_eq!(fs::read(&newer.path).unwrap(), MSI);
        assert_eq!(fs::read(&older.path).unwrap(), beta_bytes);
    }

    #[test]
    fn a_tagged_release_must_be_the_version_asked_for() {
        let release = Release::publish("0.2.0");
        let releases = release.client();
        assert_eq!(
            releases.release(&Version::new(0, 2, 0)).unwrap().version,
            Version::new(0, 2, 0),
        );
        let bytes = release.manifest.to_json().unwrap();
        let older = release
            .server
            .source()
            .tagged_manifest_url(&Version::new(0, 1, 0));
        release.server.route(&older, Reply::Body(bytes.clone()));
        release.server.route(
            &ReleaseSource::signature_url(&older),
            Reply::Body(release.key.sign(&bytes).to_file().into_bytes()),
        );
        assert!(matches!(
            releases.release(&Version::new(0, 1, 0)),
            Err(UpdateError::VersionMismatch { .. }),
        ));
    }
}
