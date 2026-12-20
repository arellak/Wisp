use std::path::Path;

use anyhow::{Context, ensure};
use serde::Deserialize;

use super::{notices::NamedText, versions::InstallerVersions};
use crate::{
    distro::versions::Versions as DistroVersions,
    download::{Artifact, fetch},
    fetch_cli::versions::CliVersions,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThirdParty {
    pub component: Vec<Component>,
    pub license: Vec<LicensePin>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Component {
    pub name: String,
    pub pin: Pin,
    pub version: Option<String>,
    pub license: String,
    pub source: String,
    pub texts: Vec<TextPin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Pin {
    Docker,
    Compose,
    Buildx,
    CredentialHelpers,
    Moby,
    Crun,
    Slirp4netns,
    Wix,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextPin {
    pub name: String,
    pub url: String,
    pub sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LicensePin {
    pub id: String,
    pub url: String,
    pub sha256: String,
}

/// The versions the pins in cli/versions.toml, distro/versions.toml and installer/versions.toml
/// resolve to.
#[derive(Debug, Clone)]
pub struct Pins {
    pub docker: String,
    pub compose: String,
    pub buildx: String,
    pub credential_helpers: String,
    pub moby: String,
    pub crun: String,
    pub slirp4netns: String,
    pub wix: String,
}

impl Pins {
    pub fn load(root: &Path) -> anyhow::Result<Self> {
        let cli = CliVersions::load(&root.join("cli").join("versions.toml"))?;
        let distro = DistroVersions::load(&root.join("distro").join("versions.toml"))?;
        let installer = InstallerVersions::load(&root.join("installer").join("versions.toml"))?;
        Ok(Self {
            docker: cli.docker.version,
            compose: cli.compose.version,
            buildx: cli.buildx.version,
            credential_helpers: cli.credential_helpers.version,
            moby: distro.moby.version,
            crun: distro.crun.version,
            slirp4netns: distro.slirp4netns.version,
            wix: installer.wix.version,
        })
    }

    pub fn version(&self, pin: Pin) -> &str {
        match pin {
            Pin::Docker => &self.docker,
            Pin::Compose => &self.compose,
            Pin::Buildx => &self.buildx,
            Pin::CredentialHelpers => &self.credential_helpers,
            Pin::Moby => &self.moby,
            Pin::Crun => &self.crun,
            Pin::Slirp4netns => &self.slirp4netns,
            Pin::Wix => &self.wix,
        }
    }
}

impl Pin {
    fn label(self) -> &'static str {
        match self {
            Self::Docker => "the Docker CLI",
            Self::Compose => "Docker Compose",
            Self::Buildx => "Docker Buildx",
            Self::CredentialHelpers => "docker-credential-helpers",
            Self::Moby => "the Moby static bundle",
            Self::Crun => "the crun release",
            Self::Slirp4netns => "the optional slirp4netns release",
            Self::Wix => "the WiX Toolset",
        }
    }
}

impl Component {
    /// The version this component's license texts are pinned at.
    pub fn tag_version<'a>(&'a self, pins: &'a Pins) -> &'a str {
        self.version
            .as_deref()
            .unwrap_or_else(|| pins.version(self.pin))
    }

    pub fn version_label(&self, pins: &Pins) -> String {
        match &self.version {
            Some(version) => format!(
                "{version} (in {} {})",
                self.pin.label(),
                pins.version(self.pin),
            ),
            None => pins.version(self.pin).to_owned(),
        }
    }
}

impl ThirdParty {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))
    }

    /// Every license text must be an https download pinned at the component's version, so a
    /// version bump without new notices fails here.
    pub fn validate(&self, pins: &Pins) -> anyhow::Result<()> {
        for component in &self.component {
            ensure!(
                !component.texts.is_empty(),
                "{} has no license text",
                component.name,
            );
            let version = component.tag_version(pins);
            for text in &component.texts {
                artifact(&text.url, &text.sha256).validate()?;
                let matches_tag = match component.pin {
                    Pin::Crun => text.url.starts_with(&format!(
                        "https://raw.githubusercontent.com/containers/crun/{version}/",
                    )),
                    Pin::Slirp4netns => {
                        text.url
                            == format!(
                                "https://raw.githubusercontent.com/rootless-containers/slirp4netns/v{version}/COPYING",
                            )
                            && component.source
                                == format!(
                                    "https://github.com/rootless-containers/slirp4netns/archive/refs/tags/v{version}.tar.gz",
                                )
                    }
                    _ => {
                        text.url.contains(&format!("/v{version}/"))
                            || text.url.contains(&format!("-v{version}/"))
                    }
                };
                ensure!(
                    matches_tag,
                    "{} is not pinned at {} {version}",
                    text.url,
                    component.name,
                );
            }
        }
        for license in &self.license {
            artifact(&license.url, &license.sha256).validate()?;
        }
        Ok(())
    }
}

fn artifact(url: &str, sha256: &str) -> Artifact {
    Artifact {
        url: url.to_owned(),
        sha256: sha256.to_owned(),
    }
}

/// Fetches a pinned text into its own directory, since many share the file name `LICENSE`.
pub fn fetch_text(url: &str, sha256: &str, downloads: &Path) -> anyhow::Result<String> {
    let dir = downloads
        .join("licenses")
        .join(&sha256[..16.min(sha256.len())]);
    let path = fetch(&artifact(url, sha256), &dir)?;
    let bytes = std::fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn fetch_texts(texts: &[TextPin], downloads: &Path) -> anyhow::Result<Vec<NamedText>> {
    texts
        .iter()
        .map(|text| {
            Ok(NamedText {
                name: text.name.clone(),
                text: fetch_text(&text.url, &text.sha256, downloads)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::workspace_root;

    #[test]
    fn repository_notices_match_the_pinned_versions() {
        let root = workspace_root();
        let pins = Pins::load(&root).unwrap();
        let third_party =
            ThirdParty::load(&root.join("installer").join("third-party.toml")).unwrap();
        third_party.validate(&pins).unwrap();
        let pinned: Vec<Pin> = third_party.component.iter().map(|c| c.pin).collect();
        for pin in [
            Pin::Docker,
            Pin::Compose,
            Pin::Buildx,
            Pin::CredentialHelpers,
            Pin::Moby,
            Pin::Crun,
            Pin::Slirp4netns,
            Pin::Wix,
        ] {
            assert!(pinned.contains(&pin), "{pin:?} has no notice");
        }
    }

    #[test]
    fn a_version_bump_without_new_texts_fails() {
        let root = workspace_root();
        let mut pins = Pins::load(&root).unwrap();
        pins.compose = "9.9.9".to_owned();
        let third_party =
            ThirdParty::load(&root.join("installer").join("third-party.toml")).unwrap();
        let err = third_party.validate(&pins).unwrap_err().to_string();
        assert!(err.contains("Docker Compose 9.9.9"), "{err}");
    }

    #[test]
    fn crun_notice_follows_its_independent_version() {
        let root = workspace_root();
        let mut pins = Pins::load(&root).unwrap();
        let third_party =
            ThirdParty::load(&root.join("installer").join("third-party.toml")).unwrap();
        pins.crun = "9.9.9".to_owned();
        let err = third_party.validate(&pins).unwrap_err().to_string();
        assert!(err.contains("crun 9.9.9"), "{err}");
    }

    #[test]
    fn egress_notice_follows_its_independent_version() {
        let root = workspace_root();
        let mut pins = Pins::load(&root).unwrap();
        let third_party =
            ThirdParty::load(&root.join("installer").join("third-party.toml")).unwrap();
        pins.slirp4netns = "9.9.9".to_owned();
        let err = third_party.validate(&pins).unwrap_err().to_string();
        assert!(err.contains("slirp4netns 9.9.9"), "{err}");
    }

    #[test]
    fn bundled_components_name_their_carrier() {
        let root = workspace_root();
        let pins = Pins::load(&root).unwrap();
        let third_party =
            ThirdParty::load(&root.join("installer").join("third-party.toml")).unwrap();
        let runc = third_party
            .component
            .iter()
            .find(|c| c.name == "runc")
            .unwrap();
        assert_eq!(
            runc.version_label(&pins),
            format!("1.5.3 (in the Moby static bundle {})", pins.moby),
        );
    }
}
