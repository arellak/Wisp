//! `latest.json`, the release manifest. It is trusted only after its signature checked out, and
//! even then every field is validated: the installer must be a release asset of arellak/Wisp.

use std::fmt;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{UpdateError, hex, source::ReleaseSource};

pub const SCHEMA: u32 = 1;
/// More than a manifest ever needs; a larger download is refused.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_NOTES_CHARS: usize = 16 * 1024;
pub const MAX_INSTALLER_BYTES: u64 = 4 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arch {
    X64,
    Arm64,
}

impl Arch {
    pub fn current() -> Self {
        if cfg!(target_arch = "aarch64") {
            Self::Arm64
        } else {
            Self::X64
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::X64 => "x64",
            Self::Arm64 => "arm64",
        }
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub version: Version,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// The oldest engine distro this release's wispd can drive. Its own image replaces an older
    /// one at the next engine start (GH-24).
    pub min_distro_version: Version,
    pub installers: Vec<Installer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installer {
    pub arch: Arch,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

impl Installer {
    pub fn file_name(&self) -> &str {
        self.url.rsplit('/').next().unwrap_or_default()
    }

    /// The name a download is kept under: the file name with the start of the SHA256. The MSI
    /// version drops a pre-release suffix, so a pre-release and its release share a file name,
    /// and a downgrade between them must not replace the package it removes (GH-197).
    pub fn cache_name(&self) -> String {
        let name = self.file_name();
        let digest = self.sha256.get(..16).unwrap_or(&self.sha256);
        match name.rsplit_once('.') {
            Some((stem, extension)) => format!("{stem}-{digest}.{extension}"),
            None => format!("{name}-{digest}"),
        }
    }
}

impl Manifest {
    /// Parses and validates a manifest whose signature was checked.
    pub fn parse(bytes: &[u8], source: &ReleaseSource) -> Result<Self, UpdateError> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|e| UpdateError::InvalidManifest(e.to_string()))?;
        manifest.validate(source)?;
        Ok(manifest)
    }

    pub fn validate(&self, source: &ReleaseSource) -> Result<(), UpdateError> {
        let invalid = |message: String| Err(UpdateError::InvalidManifest(message));
        if self.schema != SCHEMA {
            return invalid(format!(
                "schema {} is not {SCHEMA}; a newer Wisp may read it",
                self.schema,
            ));
        }
        if self.notes.chars().count() > MAX_NOTES_CHARS {
            return invalid(format!(
                "the release notes are longer than {MAX_NOTES_CHARS} characters",
            ));
        }
        if self.installers.is_empty() {
            return invalid("it lists no installer".to_owned());
        }
        for (index, installer) in self.installers.iter().enumerate() {
            if self.installers[..index]
                .iter()
                .any(|other| other.arch == installer.arch)
            {
                return invalid(format!("it lists two installers for {}", installer.arch));
            }
            source.check_asset(&installer.url)?;
            if !installer.file_name().to_ascii_lowercase().ends_with(".msi") {
                return invalid(format!("{} is not an MSI", installer.url));
            }
            if !hex::is_sha256(&installer.sha256) {
                return invalid(format!(
                    "the sha256 of {} is not 64 lowercase hex digits",
                    installer.url,
                ));
            }
            if installer.size == 0 || installer.size > MAX_INSTALLER_BYTES {
                return invalid(format!(
                    "the size of {} is not between 1 and {MAX_INSTALLER_BYTES} bytes",
                    installer.url,
                ));
            }
        }
        Ok(())
    }

    pub fn installer(&self, arch: Arch) -> Result<&Installer, UpdateError> {
        self.installers
            .iter()
            .find(|installer| installer.arch == arch)
            .ok_or_else(|| UpdateError::NoInstaller {
                version: self.version.to_string(),
                arch: arch.to_string(),
            })
    }

    pub fn to_json(&self) -> Result<Vec<u8>, UpdateError> {
        let mut bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| UpdateError::InvalidManifest(e.to_string()))?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn sample(source: &ReleaseSource, version: &str, sha256: &str, size: u64) -> Manifest {
        let version = Version::parse(version).unwrap();
        Manifest {
            schema: SCHEMA,
            notes: "Fixes".to_owned(),
            min_distro_version: Version::new(0, 1, 0),
            installers: vec![Installer {
                arch: Arch::X64,
                url: source.asset_url(&format!("v{version}"), &format!("Wisp-{version}-x64.msi")),
                sha256: sha256.to_owned(),
                size,
            }],
            version,
        }
    }

    fn github() -> ReleaseSource {
        ReleaseSource::github()
    }

    #[test]
    fn parses_what_the_release_tooling_writes() {
        let json = br#"{
          "schema": 1,
          "version": "0.2.0",
          "notes": "Auto-update",
          "min_distro_version": "0.1.0",
          "installers": [
            {
              "arch": "x64",
              "url": "https://github.com/arellak/Wisp/releases/download/v0.2.0/Wisp-0.2.0-x64.msi",
              "sha256": "4bf2f1e5b2dbc0e7a0f22f1e6b2d0e6f4c3b2a19087f6e5d4c3b2a1908f7e6d5",
              "size": 123456789
            }
          ],
          "published_by": "a field a newer release may add"
        }"#;
        let manifest = Manifest::parse(json, &github()).unwrap();
        assert_eq!(manifest.version, Version::new(0, 2, 0));
        assert_eq!(manifest.min_distro_version, Version::new(0, 1, 0));
        let installer = manifest.installer(Arch::X64).unwrap();
        assert_eq!(installer.file_name(), "Wisp-0.2.0-x64.msi");
        assert_eq!(installer.size, 123_456_789);
        assert!(matches!(
            manifest.installer(Arch::Arm64),
            Err(UpdateError::NoInstaller { .. }),
        ));
    }

    #[test]
    fn round_trips_through_json() {
        let manifest = sample(&github(), "1.2.3-beta.1", &"ab".repeat(32), 10);
        let bytes = manifest.to_json().unwrap();
        assert!(bytes.ends_with(b"}\n"));
        assert_eq!(Manifest::parse(&bytes, &github()).unwrap(), manifest);
    }

    #[test]
    fn invalid_manifests_are_rejected() {
        let good = sample(&github(), "0.2.0", &"ab".repeat(32), 10);
        type Tamper = Box<dyn Fn(&mut Manifest)>;
        let cases: Vec<(&str, Tamper)> = vec![
            ("schema", Box::new(|m| m.schema = 2)),
            ("no installer", Box::new(|m| m.installers.clear())),
            (
                "foreign host",
                Box::new(|m| m.installers[0].url = "https://evil.example/Wisp.msi".to_owned()),
            ),
            (
                "plain http",
                Box::new(|m| {
                    m.installers[0].url = m.installers[0].url.replace("https://", "http://");
                }),
            ),
            (
                "not an msi",
                Box::new(|m| {
                    m.installers[0].url = m.installers[0].url.replace(".msi", ".exe");
                }),
            ),
            (
                "uppercase sha256",
                Box::new(|m| m.installers[0].sha256 = "AB".repeat(32)),
            ),
            (
                "short sha256",
                Box::new(|m| m.installers[0].sha256 = "ab".repeat(31)),
            ),
            ("empty", Box::new(|m| m.installers[0].size = 0)),
            (
                "huge",
                Box::new(|m| m.installers[0].size = MAX_INSTALLER_BYTES + 1),
            ),
            (
                "duplicate arch",
                Box::new(|m| {
                    let copy = m.installers[0].clone();
                    m.installers.push(copy);
                }),
            ),
            (
                "long notes",
                Box::new(|m| m.notes = "x".repeat(MAX_NOTES_CHARS + 1)),
            ),
        ];
        for (name, tamper) in cases {
            let mut manifest = good.clone();
            tamper(&mut manifest);
            let bytes = manifest.to_json().unwrap();
            let err = Manifest::parse(&bytes, &github()).unwrap_err();
            assert!(err.is_rejection(), "{name}: {err}");
        }
    }

    #[test]
    fn malformed_json_is_rejected() {
        for json in [
            &b""[..],
            b"{",
            br#"{"schema":1}"#,
            br#"{"schema":1,"version":"two","min_distro_version":"0.1.0","installers":[]}"#,
        ] {
            assert!(matches!(
                Manifest::parse(json, &github()),
                Err(UpdateError::InvalidManifest(_)) | Err(UpdateError::UrlRejected { .. }),
            ));
        }
    }
}
