use std::path::{Component, Path};

use anyhow::{Context, ensure};
use serde::Deserialize;

use crate::{download::Artifact, util::is_safe_word};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliVersions {
    pub docker: ZippedTool,
    pub compose: Tool,
    pub buildx: Tool,
    #[serde(rename = "credential-helpers")]
    pub credential_helpers: Tool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub version: String,
    pub license: String,
    pub binary: Artifact,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZippedTool {
    pub version: String,
    pub license: String,
    pub archive: Artifact,
    pub member: String,
}

impl CliVersions {
    pub fn for_arch(root: &Path, arch: crate::arch::Arch) -> anyhow::Result<Self> {
        let mut versions = Self::load(&root.join("cli/versions.toml"))?;
        if arch == crate::arch::Arch::Arm64 {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Pins {
                docker: Artifact,
                compose: Artifact,
                buildx: Artifact,
                wincred: Artifact,
            }
            let pins: Pins = toml::from_str(include_str!("../../../cli/arm64.toml"))?;
            versions.docker.archive = pins.docker;
            versions.compose.binary = pins.compose;
            versions.buildx.binary = pins.buildx;
            versions.credential_helpers.binary = pins.wincred;
            versions.validate()?;
        }
        Ok(versions)
    }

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

    fn validate(&self) -> anyhow::Result<()> {
        check_pin(
            &self.docker.version,
            &self.docker.license,
            &self.docker.archive,
        )?;
        let member = Path::new(&self.docker.member);
        ensure!(
            !self.docker.member.is_empty()
                && member
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
            "docker.member {:?} must be a relative path inside the archive",
            self.docker.member,
        );
        for tool in [&self.compose, &self.buildx, &self.credential_helpers] {
            check_pin(&tool.version, &tool.license, &tool.binary)?;
        }
        Ok(())
    }
}

fn check_pin(version: &str, license: &str, artifact: &Artifact) -> anyhow::Result<()> {
    artifact.validate()?;
    ensure!(
        is_safe_word(version),
        "version {version:?} may only contain ASCII letters, digits and . _ + -",
    );
    ensure!(
        artifact.url.contains(version),
        "{} does not contain its pinned version {version}",
        artifact.url,
    );
    ensure!(
        !license.trim().is_empty(),
        "{} has no license",
        artifact.url,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::workspace_root;

    fn repository_text() -> String {
        std::fs::read_to_string(workspace_root().join("cli/versions.toml")).unwrap()
    }

    #[test]
    fn arm64_tools_match_the_shared_version_pins() {
        let v = CliVersions::for_arch(&workspace_root(), crate::arch::Arch::Arm64).unwrap();
        for artifact in [
            &v.docker.archive,
            &v.compose.binary,
            &v.buildx.binary,
            &v.credential_helpers.binary,
        ] {
            assert!(artifact.url.contains("aarch64") || artifact.url.contains("arm64"));
        }
    }

    #[test]
    fn repository_versions_file_is_valid() {
        let versions = CliVersions::parse(&repository_text()).unwrap();
        assert_eq!(versions.docker.member, "bin/docker.exe");
        assert!(
            versions
                .credential_helpers
                .binary
                .file_name()
                .starts_with("docker-credential-wincred-"),
        );
    }

    #[test]
    fn rejects_a_url_that_does_not_match_the_version() {
        let text = repository_text().replace("version = \"5.8.1\"", "version = \"5.9.0\"");
        assert!(CliVersions::parse(&text).is_err());
    }

    #[test]
    fn rejects_a_member_outside_the_archive() {
        let text = repository_text().replace("bin/docker.exe", "../docker.exe");
        assert!(CliVersions::parse(&text).is_err());
    }
}
