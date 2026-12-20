use std::{fs, path::Path};

use anyhow::{Context, ensure};
use wisp_platform::{engine::Release, wsl};

use super::{
    alpine::{self, Contents},
    stage::{DISTRO_FILE, Entry, InstallDir},
};
use crate::{arch::Arch, distro::versions::Versions, util::workspace_root};

const ARCHIVE: &str = "wisp-fast.tar.gz";
const MODULE: &str = "Wisp.Fast.psm1";

pub(super) fn inputs(root: &Path) -> anyhow::Result<[Entry; 4]> {
    let pins = Versions::for_arch(root, Arch::X64)?;
    let dir = root.join("dist/fast");
    let stem = format!("wisp-distro-{}", pins.distro.version);
    let entry = |name: &str, source| Entry {
        dir: InstallDir::Bin,
        name: name.to_owned(),
        source,
    };
    let files = [
        entry(ARCHIVE, dir.join(format!("{stem}.tar.gz"))),
        entry("wisp-fast.vhdx", dir.join(format!("{stem}.vhdx"))),
        entry(
            "wisp-fast.vhdx.sha256",
            dir.join(format!("{stem}.vhdx.sha256")),
        ),
        entry(MODULE, root.join("crates/wisp-cli/src/fast").join(MODULE)),
    ];
    for file in &files {
        ensure!(
            fs::symlink_metadata(&file.source).is_ok_and(|m| m.is_file() && m.len() > 0),
            "expected a regular file at {}, run `cargo xtask build-distro --fast-profile --fast-disk`",
            file.source.display(),
        );
    }
    Ok(files)
}

pub(super) fn verify(bin: &Path, target: &Path, standard: &Contents) -> anyhow::Result<()> {
    let archive = bin.join(ARCHIVE);
    let fast_release = wsl::verify_fast_disk_bundle(&archive)
        .context("invalid offline Fast archive or disk template")?;
    let standard_release = wsl::read_release(&bin.join(DISTRO_FILE))?
        .context("missing /etc/wisp-release in the standard archive")?;
    let pins = Versions::for_arch(&workspace_root(), Arch::X64)?;
    check_releases(&standard_release, &fast_release, &pins)?;

    let fast = alpine::fast_packages_in_tarball(&archive, standard)?;

    // Both builds advertise the Fast ABI. Check which Cargo profiles actually
    // produced the agent, shim and Fast helper before shipping both guests.
    let guest = target.join(Arch::X64.linux());
    standard.check_guest_build(&guest.join("release-agent"))?;
    fast.check_guest_build(&guest.join("release-agent-fast"))?;
    Ok(())
}

fn check_releases(standard: &Release, fast: &Release, pins: &Versions) -> anyhow::Result<()> {
    ensure!(
        standard.get("WISP_FAST_NFT").is_none() && fast.get("WISP_FAST_NFT") == Some("1"),
        "expected WISP_FAST_NFT=1 in the offline Fast distro only",
    );
    for (name, release) in [("standard", standard), ("Fast", fast)] {
        for (field, expected) in [
            ("WISP_AGENT_VERSION", env!("CARGO_PKG_VERSION")),
            ("WISP_DISTRO_VERSION", pins.distro.version.as_str()),
            ("ALPINE_VERSION", pins.alpine.version.as_str()),
            ("MOBY_VERSION", pins.moby.version.as_str()),
            ("CRUN_VERSION", pins.crun.version.as_str()),
        ] {
            ensure!(
                release.get(field) == Some(expected),
                "expected {field}={expected} in the {name} distro",
            );
        }
        ensure!(
            release.get("SLIRP4NETNS_VERSION").is_none(),
            "unexpected egress helper in the {name} distro",
        );
    }
    let commit = standard
        .get("BUILD_COMMIT")
        .filter(|value| !matches!(*value, "" | "unknown"))
        .context("missing build commit in the standard distro")?;
    ensure!(
        fast.get("BUILD_COMMIT") == Some(commit),
        "the standard and Fast distros must come from the same commit",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::{run, stage, wxs};

    #[test]
    fn fast_is_opt_in_and_x64_only() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            let cli = crate::Cli::try_parse_from(
                ["xtask", "package"].into_iter().chain(args.iter().copied()),
            )
            .unwrap();
            let crate::Command::Package(args) = cli.command else {
                panic!("expected package arguments");
            };
            args
        };
        assert!(!parse(&[]).with_fast);
        assert!(parse(&["--with-fast"]).with_fast);
        let err = run(parse(&["--arch", "arm64", "--with-fast"])).unwrap_err();
        assert!(err.to_string().contains("requires --arch x64"));
    }

    #[test]
    fn fast_adds_the_module_and_matching_disk_files_alongside_the_standard_client() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("distro")).unwrap();
        fs::write(
            root.join("distro/versions.toml"),
            include_bytes!("../../../distro/versions.toml"),
        )
        .unwrap();
        let pins = Versions::for_arch(root, Arch::X64).unwrap();
        let stem = format!("wisp-distro-{}", pins.distro.version);
        fs::create_dir_all(root.join("dist/fast")).unwrap();
        fs::create_dir_all(root.join("crates/wisp-cli/src/fast")).unwrap();
        fs::write(
            root.join("crates/wisp-cli/src/fast/Wisp.Fast.psm1"),
            "module",
        )
        .unwrap();
        for ext in ["tar.gz", "vhdx", "vhdx.sha256"] {
            assert!(inputs(root).is_err());
            fs::write(root.join(format!("dist/fast/{stem}.{ext}")), ext).unwrap();
        }
        let stock = root.join(format!("dist/{stem}.tar.gz"));
        fs::write(&stock, "stock").unwrap();
        let mut bundles = vec![stage::distro(stock)];
        bundles.extend(inputs(root).unwrap());
        let entries = stage::plan(&stage::Sources {
            workspace: root.to_owned(),
            release: root.join("release"),
            cli: root.join("dist"),
            notices: root.join("notices.md"),
        });
        for entry in &entries {
            fs::create_dir_all(entry.source.parent().unwrap()).unwrap();
            fs::write(&entry.source, &entry.name).unwrap();
        }
        let stage = root.join("stage");
        stage::stage(&bundles, &stage).unwrap();
        stage::append(&entries, &stage).unwrap();
        let files = stage::scan(&stage).unwrap();
        let xml = wxs::render_files(&files).unwrap();
        assert!(xml.contains("Id=\"bin_Wisp.Fast.psm1\" Name=\"Wisp.Fast.psm1\""));
        for (path, expected) in [
            ("wisp-distro.tar.gz", "stock"),
            ("wisp-fast.tar.gz", "tar.gz"),
            ("wisp-fast.vhdx", "vhdx"),
            ("wisp-fast.vhdx.sha256", "vhdx.sha256"),
            ("Wisp.Fast.psm1", "module"),
            ("wisp.exe", "wisp.exe"),
            ("wispd.exe", "wispd.exe"),
            ("docker.exe", "docker.exe"),
            ("cli-plugins/docker-compose.exe", "docker-compose.exe"),
            ("cli-plugins/docker-buildx.exe", "docker-buildx.exe"),
        ] {
            let installed = stage.join("bin").join(path);
            assert_eq!(fs::read_to_string(&installed).unwrap(), expected);
            assert!(files.iter().any(|file| file.path == installed));
        }
        stage::stage(&bundles[..1], &stage).unwrap();
        assert_eq!(stage::scan(&stage).unwrap().len(), 1);
    }

    #[test]
    fn both_releases_must_match_the_build_and_offline_pins() {
        let pins = Versions::for_arch(&workspace_root(), Arch::X64).unwrap();
        let text = format!(
            "WISP_DISTRO_VERSION={}\nWISP_AGENT_VERSION={}\nALPINE_VERSION={}\n\
             MOBY_VERSION={}\nCRUN_VERSION={}\nBUILD_COMMIT=a123456789ab\n",
            pins.distro.version,
            env!("CARGO_PKG_VERSION"),
            pins.alpine.version,
            pins.moby.version,
            pins.crun.version,
        );
        let standard = Release::parse(&text).unwrap();
        let fast_text = format!("{text}WISP_FAST_NFT=1\n");
        let fast = Release::parse(&fast_text).unwrap();
        check_releases(&standard, &fast, &pins).unwrap();
        assert!(check_releases(&standard, &standard, &pins).is_err());
        assert!(check_releases(&fast, &fast, &pins).is_err());
        let disabled = Release::parse(&format!("{text}WISP_FAST_NFT=0\n")).unwrap();
        assert!(check_releases(&standard, &disabled, &pins).is_err());
        for key in [
            "WISP_DISTRO_VERSION",
            "WISP_AGENT_VERSION",
            "ALPINE_VERSION",
            "MOBY_VERSION",
            "CRUN_VERSION",
            "BUILD_COMMIT",
            "SLIRP4NETNS_VERSION",
        ] {
            let invalid_fast = Release::parse(&format!("{fast_text}{key}=other\n")).unwrap();
            let invalid_standard = Release::parse(&format!("{text}{key}=other\n")).unwrap();
            assert!(
                check_releases(&standard, &invalid_fast, &pins).is_err(),
                "{key}",
            );
            assert!(
                check_releases(&invalid_standard, &fast, &pins).is_err(),
                "{key}",
            );
        }
    }
}
