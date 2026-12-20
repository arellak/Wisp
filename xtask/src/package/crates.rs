use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use serde::Deserialize;

use super::notices::{Crate, NamedText};
use crate::util::{cargo, output};

#[derive(Debug, Deserialize)]
pub struct Metadata {
    pub packages: Vec<Package>,
    pub resolve: Option<Resolve>,
    pub target_directory: PathBuf,
}

#[derive(Debug, Deserialize)]
pub struct Package {
    pub id: String,
    pub name: String,
    pub version: String,
    pub license: Option<String>,
    pub license_file: Option<PathBuf>,
    pub manifest_path: PathBuf,
    pub source: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Resolve {
    pub nodes: Vec<Node>,
}

#[derive(Debug, Deserialize)]
pub struct Node {
    pub id: String,
    pub deps: Vec<NodeDep>,
}

#[derive(Debug, Deserialize)]
pub struct NodeDep {
    pub pkg: String,
    pub dep_kinds: Vec<DepKind>,
}

#[derive(Debug, Deserialize)]
pub struct DepKind {
    pub kind: Option<String>,
}

const MAX_LICENSE_BYTES: u64 = 512 * 1024;

pub fn metadata(target: Option<&str>) -> anyhow::Result<Metadata> {
    let mut cmd = cargo();
    cmd.args(["metadata", "--format-version", "1", "--locked"]);
    if let Some(target) = target {
        cmd.args(["--filter-platform", target]);
    }
    let text = output(cmd)?;
    serde_json::from_str(&text).context("cannot parse cargo metadata")
}

fn guest_programs(with_fast: bool) -> Vec<&'static str> {
    let mut guest = vec!["wisp-agent"];
    if with_fast {
        guest.push("wisp-fast-nft");
    }
    guest
}

/// The registry crates the shipped binaries link, with the license files each crate ships.
pub fn shipped_crates(arch: crate::arch::Arch, with_fast: bool) -> anyhow::Result<Vec<Crate>> {
    let mut found: BTreeMap<(String, String), Crate> = BTreeMap::new();
    let mut by_target: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    by_target.insert(arch.windows(), super::PACKAGES.to_vec());
    by_target.insert(arch.linux(), guest_programs(with_fast));
    for (target, roots) in by_target {
        let metadata = metadata(Some(target))?;
        for package in runtime_dependencies(&metadata, &roots)? {
            let key = (package.name.clone(), package.version.clone());
            if found.contains_key(&key) {
                continue;
            }
            found.insert(
                key,
                Crate {
                    name: package.name.clone(),
                    version: package.version.clone(),
                    license: package
                        .license
                        .clone()
                        .unwrap_or_else(|| "see the license file".to_owned()),
                    texts: license_texts(package)?,
                },
            );
        }
    }
    Ok(found.into_values().collect())
}

/// The registry packages reachable from `roots` through normal (not dev or build)
/// dependencies. Workspace and path packages are Wisp's own and are left out.
pub fn runtime_dependencies<'a>(
    metadata: &'a Metadata,
    roots: &[&str],
) -> anyhow::Result<Vec<&'a Package>> {
    let Some(resolve) = &metadata.resolve else {
        bail!("cargo metadata has no dependency graph");
    };
    let packages: BTreeMap<&str, &Package> = metadata
        .packages
        .iter()
        .map(|package| (package.id.as_str(), package))
        .collect();
    let nodes: BTreeMap<&str, &Node> = resolve
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();

    let mut pending: Vec<&str> = Vec::new();
    for root in roots {
        let Some(package) = metadata
            .packages
            .iter()
            .find(|package| package.name == *root && package.source.is_none())
        else {
            bail!("the workspace has no package {root}");
        };
        pending.push(&package.id);
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(node) = nodes.get(id) else {
            continue;
        };
        pending.extend(
            node.deps
                .iter()
                .filter(|dep| dep.dep_kinds.iter().any(|kind| kind.kind.is_none()))
                .map(|dep| dep.pkg.as_str()),
        );
    }
    let mut reachable: Vec<&Package> = seen
        .into_iter()
        .filter_map(|id| packages.get(id).copied())
        .filter(|package| package.source.is_some())
        .collect();
    reachable.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    Ok(reachable)
}

fn is_license_file(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "LICENSE",
        "LICENCE",
        "COPYING",
        "NOTICE",
        "COPYRIGHT",
        "UNLICENSE",
    ]
    .iter()
    .any(|prefix| upper.starts_with(prefix))
}

/// The license and notice files at the top of a crate, plus its `license-file`.
pub fn license_texts(package: &Package) -> anyhow::Result<Vec<NamedText>> {
    let Some(dir) = package.manifest_path.parent() else {
        return Ok(Vec::new());
    };
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
    let entries = fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_file() && name.to_str().is_some_and(is_license_file) {
            paths.insert(path);
        }
    }
    if let Some(file) = &package.license_file {
        let path = if file.is_absolute() {
            file.clone()
        } else {
            dir.join(file)
        };
        if path.is_file() {
            paths.insert(path);
        }
    }
    paths
        .into_iter()
        .map(|path| read_text(dir, &path))
        .collect()
}

fn read_text(dir: &Path, path: &Path) -> anyhow::Result<NamedText> {
    let size = fs::metadata(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .len();
    if size > MAX_LICENSE_BYTES {
        bail!(
            "{} is larger than {MAX_LICENSE_BYTES} bytes",
            path.display(),
        );
    }
    let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let name = path
        .strip_prefix(dir)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    Ok(NamedText {
        name,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn include_the_firewall_helpers_dependencies_only_when_shipped() {
        assert_eq!(guest_programs(false), ["wisp-agent"]);
        assert_eq!(guest_programs(true), ["wisp-agent", "wisp-fast-nft"]);
    }

    fn metadata_json() -> String {
        serde_json::json!({
            "target_directory": "C:/w/target",
            "packages": [
                {"id": "app", "name": "wispd", "version": "0.1.0", "license": "GPL-3.0-or-later", "license_file": null, "manifest_path": "C:/w/crates/wispd/Cargo.toml", "source": null},
                {"id": "core", "name": "wisp-core", "version": "0.1.0", "license": "GPL-3.0-or-later", "license_file": null, "manifest_path": "C:/w/crates/wisp-core/Cargo.toml", "source": null},
                {"id": "serde", "name": "serde", "version": "1.0.0", "license": "MIT OR Apache-2.0", "license_file": null, "manifest_path": "C:/r/serde/Cargo.toml", "source": "registry+https://github.com/rust-lang/crates.io-index"},
                {"id": "cc", "name": "cc", "version": "1.2.0", "license": "MIT OR Apache-2.0", "license_file": null, "manifest_path": "C:/r/cc/Cargo.toml", "source": "registry+https://github.com/rust-lang/crates.io-index"},
                {"id": "tempfile", "name": "tempfile", "version": "3.0.0", "license": "MIT OR Apache-2.0", "license_file": null, "manifest_path": "C:/r/tempfile/Cargo.toml", "source": "registry+https://github.com/rust-lang/crates.io-index"},
                {"id": "itoa", "name": "itoa", "version": "1.0.0", "license": "MIT OR Apache-2.0", "license_file": null, "manifest_path": "C:/r/itoa/Cargo.toml", "source": "registry+https://github.com/rust-lang/crates.io-index"}
            ],
            "resolve": {"nodes": [
                {"id": "app", "deps": [
                    {"pkg": "core", "dep_kinds": [{"kind": null}]},
                    {"pkg": "cc", "dep_kinds": [{"kind": "build"}]},
                    {"pkg": "tempfile", "dep_kinds": [{"kind": "dev"}]}
                ]},
                {"id": "core", "deps": [{"pkg": "serde", "dep_kinds": [{"kind": "dev"}, {"kind": null}]}]},
                {"id": "serde", "deps": [{"pkg": "itoa", "dep_kinds": [{"kind": null}]}]},
                {"id": "cc", "deps": []},
                {"id": "tempfile", "deps": []},
                {"id": "itoa", "deps": []}
            ]}
        })
        .to_string()
    }

    #[test]
    fn follows_normal_dependencies_only() {
        let metadata: Metadata = serde_json::from_str(&metadata_json()).unwrap();
        let names: Vec<&str> = runtime_dependencies(&metadata, &["wispd"])
            .unwrap()
            .iter()
            .map(|package| package.name.as_str())
            .collect();
        assert_eq!(names, ["itoa", "serde"]);
    }

    #[test]
    fn an_unknown_root_is_an_error() {
        let metadata: Metadata = serde_json::from_str(&metadata_json()).unwrap();
        assert!(runtime_dependencies(&metadata, &["nope"]).is_err());
    }

    #[test]
    fn picks_license_and_notice_files() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "LICENSE-MIT",
            "license-apache",
            "NOTICE",
            "README.md",
            "COPYING.txt",
        ] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        fs::create_dir(dir.path().join("LICENSES")).unwrap();
        fs::create_dir(dir.path().join("legal")).unwrap();
        fs::write(dir.path().join("legal").join("terms.txt"), "terms").unwrap();
        let package = Package {
            id: "x".to_owned(),
            name: "x".to_owned(),
            version: "1.0.0".to_owned(),
            license: None,
            license_file: Some(PathBuf::from("legal/terms.txt")),
            manifest_path: dir.path().join("Cargo.toml"),
            source: Some("registry".to_owned()),
        };
        let mut names: Vec<String> = license_texts(&package)
            .unwrap()
            .into_iter()
            .map(|text| text.name)
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "COPYING.txt",
                "LICENSE-MIT",
                "NOTICE",
                "legal/terms.txt",
                "license-apache"
            ],
        );
    }
}
