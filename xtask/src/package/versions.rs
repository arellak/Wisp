use std::path::Path;

use anyhow::{Context, ensure};
use serde::Deserialize;

use crate::{download::Artifact, util::is_safe_word};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallerVersions {
    pub wix: Wix,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wix {
    pub version: String,
    pub tool: Artifact,
    pub ui: Artifact,
    pub util: Artifact,
}

impl Wix {
    pub fn packages(&self) -> [&Artifact; 3] {
        [&self.tool, &self.ui, &self.util]
    }
}

impl InstallerVersions {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let versions: Self = toml::from_str(text)?;
        let wix = &versions.wix;
        ensure!(
            is_safe_word(&wix.version),
            "wix.version {:?} may only contain ASCII letters, digits and . _ + -",
            wix.version,
        );
        for package in wix.packages() {
            package.validate()?;
            ensure!(
                package
                    .file_name()
                    .ends_with(&format!(".{}.nupkg", wix.version)),
                "{} is not a {} .nupkg",
                package.url,
                wix.version,
            );
        }
        Ok(versions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::workspace_root;

    fn repository_text() -> String {
        std::fs::read_to_string(workspace_root().join("installer/versions.toml")).unwrap()
    }

    #[test]
    fn repository_versions_file_is_valid() {
        let versions = InstallerVersions::parse(&repository_text()).unwrap();
        assert_eq!(versions.wix.tool.file_name(), "wix.5.0.2.nupkg");
    }

    #[test]
    fn rejects_a_package_of_another_version() {
        let text = repository_text().replace("wix.5.0.2.nupkg", "wix.6.0.0.nupkg");
        assert!(InstallerVersions::parse(&text).is_err());
    }
}
