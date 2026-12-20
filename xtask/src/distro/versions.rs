use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, bail, ensure};
use serde::Deserialize;

use crate::{arch::Arch, download::Artifact, util::is_safe_word};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Versions {
    pub distro: Distro,
    pub alpine: Alpine,
    pub moby: Moby,
    pub crun: StaticBinary,
    pub slirp4netns: StaticBinary,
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
pub struct StaticBinary {
    pub version: String,
    pub binary: Artifact,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apk {
    pub packages: BTreeMap<String, String>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, String>,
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
    pub fn for_arch(root: &Path, arch: Arch) -> anyhow::Result<Self> {
        let mut versions = Self::load(&root.join("distro/versions.toml"))?;
        if arch == Arch::Arm64 {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Pins {
                minirootfs: Artifact,
                bundle: Artifact,
                crun: Artifact,
                slirp4netns: Artifact,
            }
            let pins: Pins = toml::from_str(include_str!("../../../distro/arm64.toml"))?;
            versions.alpine.minirootfs = pins.minirootfs;
            versions.moby.bundle = pins.bundle;
            versions.crun.binary = pins.crun;
            versions.slirp4netns.binary = pins.slirp4netns;
            versions.validate(arch)?;
            for (artifact, version) in [
                (&versions.alpine.minirootfs, &versions.alpine.version),
                (&versions.moby.bundle, &versions.moby.version),
            ] {
                ensure!(
                    artifact.url.contains("/aarch64/") && artifact.file_name().contains(version),
                    "{} does not match ARM64 pin {version}",
                    artifact.url,
                );
            }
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
        versions.validate(Arch::X64)?;
        Ok(versions)
    }

    /// Values end up unquoted in setup.sh word lists, so they must not contain shell syntax.
    fn validate(&self, arch: Arch) -> anyhow::Result<()> {
        self.alpine.minirootfs.validate()?;
        self.moby.bundle.validate()?;
        self.crun.binary.validate()?;
        let version = &self.crun.version;
        let machine = match arch {
            Arch::X64 => "amd64",
            Arch::Arm64 => "arm64",
        };
        let expected = format!(
            "https://github.com/containers/crun/releases/download/{version}/crun-{version}-linux-{machine}-disable-systemd",
        );
        ensure!(
            self.crun.binary.url == expected,
            "expected the pinned crun {version} binary for {machine} at {expected}",
        );
        self.slirp4netns.binary.validate()?;
        let version = &self.slirp4netns.version;
        let machine = match arch {
            Arch::X64 => "x86_64",
            Arch::Arm64 => "aarch64",
        };
        let expected = format!(
            "https://github.com/rootless-containers/slirp4netns/releases/download/v{version}/slirp4netns-{machine}",
        );
        ensure!(
            self.slirp4netns.binary.url == expected,
            "expected the pinned slirp4netns {version} binary for {machine} at {expected}",
        );
        let words = [
            &self.distro.version,
            &self.alpine.version,
            &self.moby.version,
            &self.crun.version,
            &self.slirp4netns.version,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::workspace_root;

    #[test]
    fn arm64_root_and_engine_match_the_version_pins() {
        let arm = Versions::for_arch(&workspace_root(), crate::arch::Arch::Arm64).unwrap();
        assert!(arm.alpine.minirootfs.url.contains("/aarch64/"));
        assert!(arm.moby.bundle.url.contains("/aarch64/"));
        assert!(arm.crun.binary.file_name().contains("-linux-arm64-"));
        assert_eq!(arm.slirp4netns.binary.file_name(), "slirp4netns-aarch64");
    }

    #[test]
    fn optional_egress_pin_requires_the_upstream_release_for_the_target() {
        let source = include_str!("../../../distro/versions.toml");
        let pins = Versions::parse(source).unwrap();
        let binary = &pins.slirp4netns.binary;
        for bad in [
            source.replace("slirp4netns-x86_64", "slirp4netns-aarch64"),
            source.replace(&binary.sha256, "not-a-sha256"),
            source.replace(
                &format!("/download/v{}/", pins.slirp4netns.version),
                "/download/v0.0.0/",
            ),
        ] {
            assert!(Versions::parse(&bad).is_err());
        }
    }

    #[test]
    fn crun_must_match_the_release_and_target() {
        let path = workspace_root().join("distro/versions.toml");
        let source = std::fs::read_to_string(path).unwrap();
        let valid = Versions::parse(&source).unwrap();
        let binary = &valid.crun.binary;
        for bad in [
            source.replace("-linux-amd64-", "-linux-arm64-"),
            source.replace(&binary.sha256, "not-a-sha256"),
            source.replace(
                &format!("/download/{}/", valid.crun.version),
                "/download/0.0/",
            ),
        ] {
            assert!(Versions::parse(&bad).is_err());
        }
    }

    fn check_arm64_archive(path: &Path, mut wanted: Vec<String>) -> anyhow::Result<()> {
        use std::{fs::File, io::Read};
        let reader = flate2::read::GzDecoder::new(File::open(path)?);
        for entry in tar::Archive::new(reader).entries()? {
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().replace('\\', "/");
            let name = name.strip_prefix("./").unwrap_or(&name);
            let Some(index) = wanted.iter().position(|w| w == name) else {
                continue;
            };
            let mut header = [0; 20];
            entry.read_exact(&mut header)?;
            ensure!(
                &header[..6] == b"\x7fELF\x02\x01" && header[18..] == [0xb7, 0],
                "{name} is not a little-endian AArch64 ELF64 binary",
            );
            eprintln!("AArch64: {name}");
            wanted.swap_remove(index);
        }
        ensure!(
            wanted.is_empty(),
            "missing binaries in {}: {wanted:?}",
            path.display(),
        );
        Ok(())
    }

    #[test]
    #[ignore = "downloads the pinned ARM64 inputs without running them"]
    fn arm64_archive_machines() -> anyhow::Result<()> {
        use crate::download::fetch;
        let root = workspace_root();
        let arm = Versions::for_arch(&root, Arch::Arm64)?;
        let cache = Arch::Arm64.dir(root.join(".cache")).join("downloads");
        let alpine = fetch(&arm.alpine.minirootfs, &cache)?;
        check_arm64_archive(&alpine, vec!["bin/busybox".to_owned()])?;
        let engine = fetch(&arm.moby.bundle, &cache)?;
        let binaries = arm
            .moby
            .binaries
            .iter()
            .map(|name| format!("docker/{name}"))
            .collect();
        check_arm64_archive(&engine, binaries)?;
        for component in [&arm.crun, &arm.slirp4netns] {
            let path = fetch(&component.binary, &cache)?;
            crate::distro::check_agent(Arch::Arm64, &std::fs::read(path)?)?;
        }
        Ok(())
    }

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
}
