use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, bail, ensure};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Versions {
    pub distro: Distro,
    pub alpine: Alpine,
    pub moby: Moby,
    pub apk: Apk,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Distro {
    pub version: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alpine {
    pub version: String,
    pub minirootfs: Artifact,
    pub repositories: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Moby {
    pub version: String,
    pub bundle: Artifact,
    pub binaries: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub url: String,
    pub sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apk {
    pub packages: BTreeMap<String, String>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, String>,
}

impl Artifact {
    pub fn file_name(&self) -> &str {
        self.url.rsplit('/').next().unwrap_or(&self.url)
    }

    fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.url.starts_with("https://"),
            "{} is not an https URL",
            self.url,
        );
        ensure!(
            is_safe_word(self.file_name()),
            "{} has no usable file name",
            self.url,
        );
        ensure!(
            self.sha256.len() == 64
                && self
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "sha256 of {} must be 64 lowercase hex digits",
            self.url,
        );
        Ok(())
    }
}

impl Apk {
    pub fn requests(&self) -> Vec<String> {
        self.packages
            .iter()
            .map(|(name, version)| format!("{name}={version}"))
            .collect()
    }

    /// Every package the build must add, in `apk info -v` form.
    pub fn expected(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .packages
            .iter()
            .chain(&self.dependencies)
            .map(|(name, version)| format!("{name}-{version}"))
            .collect();
        all.sort();
        all
    }
}

impl Versions {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let versions: Self = toml::from_str(text)?;
        versions.validate()?;
        Ok(versions)
    }

    /// Values end up unquoted in setup.sh word lists, so they must not contain shell syntax.
    fn validate(&self) -> anyhow::Result<()> {
        self.alpine.minirootfs.validate()?;
        self.moby.bundle.validate()?;
        let words = [
            &self.distro.version,
            &self.alpine.version,
            &self.moby.version,
        ]
        .into_iter()
        .chain(&self.moby.binaries)
        .chain(self.apk.packages.iter().flat_map(|(k, v)| [k, v]))
        .chain(self.apk.dependencies.iter().flat_map(|(k, v)| [k, v]));
        for word in words {
            if !is_safe_word(word) {
                bail!("{word:?} may only contain ASCII letters, digits and . _ + -");
            }
        }
        for repo in &self.alpine.repositories {
            ensure!(
                repo.starts_with("https://") && !repo.contains(char::is_whitespace),
                "apk repository {repo:?} must be an https URL",
            );
        }
        ensure!(!self.moby.binaries.is_empty(), "moby.binaries is empty");
        ensure!(!self.apk.packages.is_empty(), "apk.packages is empty");
        Ok(())
    }
}

fn is_safe_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::workspace_root;

    #[test]
    fn repository_versions_file_is_valid() {
        let versions = Versions::load(&workspace_root().join("distro/versions.toml")).unwrap();
        assert!(versions.moby.binaries.iter().any(|b| b == "dockerd"));
        assert!(versions.apk.packages.contains_key("iptables"));
        assert!(
            versions
                .moby
                .bundle
                .file_name()
                .contains(&versions.moby.version),
        );
    }

    #[test]
    fn expected_packages_are_sorted_name_version_pairs() {
        let apk: Apk = toml::from_str(
            "[packages]\nxz = \"5-r0\"\n[dependencies]\nxz-libs = \"5-r0\"\nabc = \"1-r1\"\n",
        )
        .unwrap();
        assert_eq!(apk.requests(), ["xz=5-r0"]);
        assert_eq!(apk.expected(), ["abc-1-r1", "xz-5-r0", "xz-libs-5-r0"]);
    }

    #[test]
    fn rejects_shell_syntax() {
        let text = std::fs::read_to_string(workspace_root().join("distro/versions.toml"))
            .unwrap()
            .replace("pigz = \"2.8-r1\"", "pigz = \"2.8-r1; rm -rf /\"");
        assert!(Versions::parse(&text).is_err());
    }

    #[test]
    fn rejects_bad_hashes() {
        let artifact = Artifact {
            url: "https://example.org/a.tgz".to_owned(),
            sha256: "ABC".to_owned(),
        };
        assert!(artifact.validate().is_err());
    }
}
