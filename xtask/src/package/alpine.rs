use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

use anyhow::{Context, ensure};
use flate2::read::GzDecoder;

use super::notices::ApkPackage;
use crate::{
    arch::Arch,
    distro,
    download::{sha256_file, sha256_reader},
    util::workspace_root,
};

const APK_DB: &str = "lib/apk/db/installed";
const AGENT: &str = "usr/local/bin/wisp-agent";
const RUNTIME: &str = "usr/local/bin/containerd-shim-wisp-v2";
const CRUN_SHIM: &str = "usr/local/bin/containerd-shim-wisp-crun-v2";
const LAUNCHER: &[u8] =
    include_bytes!("../../../distro/rootfs/usr/local/bin/containerd-shim-wisp-crun-v2");
const CRUN: &str = "usr/local/bin/crun";
const SLIRP: &str = "usr/local/bin/slirp4netns";
const FAST_NFT: &str = "usr/local/libexec/wisp-fast/nft";
const MAX_MEMBER_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug)]
pub struct Contents {
    pub packages: Vec<ApkPackage>,
    pub has_egress: bool,
    binaries: BTreeMap<&'static str, String>,
}

impl Contents {
    fn check_standard(&self) -> anyhow::Result<()> {
        ensure!(
            !self.binaries.contains_key(FAST_NFT),
            "{FAST_NFT} must only be packaged in the offline Fast bundle with --with-fast",
        );
        Ok(())
    }

    fn check_offline_inventory(&self, fast: &Self) -> anyhow::Result<()> {
        self.check_standard()?;
        ensure!(
            !self.has_egress && !fast.has_egress,
            "--with-fast requires the standard and offline Fast builds without slirp4netns",
        );
        ensure!(
            fast.binaries.contains_key(FAST_NFT),
            "--with-fast requires {FAST_NFT} in the Fast guest",
        );
        ensure!(
            self.packages == fast.packages,
            "the Fast APK inventory differs from the standard distro's third-party notices",
        );
        Ok(())
    }

    pub(super) fn check_guest_build(&self, dir: &Path) -> anyhow::Result<()> {
        for member in [AGENT, RUNTIME] {
            let path = dir.join(
                Path::new(member)
                    .file_name()
                    .context("missing binary name")?,
            );
            ensure!(
                self.binaries[member] == sha256_file(&path)?,
                "{member} differs from {}",
                path.display(),
            );
        }
        if let Some(digest) = self.binaries.get(FAST_NFT) {
            let path = dir.join("wisp-fast-nft");
            ensure!(
                *digest == sha256_file(&path)?,
                "{FAST_NFT} differs from {}",
                path.display(),
            );
        }
        Ok(())
    }
}

/// A prebuilt distro can bypass build-distro. Verify the bundled executables
/// and read the package list from the actual archive in one pass.
pub fn packages_in_tarball(tarball: &Path, arch: Arch) -> anyhow::Result<Contents> {
    let standard = pinned_tarball(tarball, arch)?;
    standard.check_standard()?;
    Ok(standard)
}

pub(super) fn fast_packages_in_tarball(
    tarball: &Path,
    standard: &Contents,
) -> anyhow::Result<Contents> {
    let fast = pinned_tarball(tarball, Arch::X64)?;
    standard.check_offline_inventory(&fast)?;
    Ok(fast)
}

fn pinned_tarball(tarball: &Path, arch: Arch) -> anyhow::Result<Contents> {
    let pins = distro::versions::Versions::for_arch(&workspace_root(), arch)?;
    inspect_tarball(
        tarball,
        arch,
        &pins.crun.binary.sha256,
        &pins.slirp4netns.binary.sha256,
    )
}

fn inspect_tarball(
    tarball: &Path,
    arch: Arch,
    crun_pin: &str,
    slirp_pin: &str,
) -> anyhow::Result<Contents> {
    let file = File::open(tarball).with_context(|| format!("cannot open {}", tarball.display()))?;
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let entries = archive
        .entries()
        .with_context(|| format!("cannot read {}", tarball.display()))?;
    let mut packages = None;
    let mut binaries = BTreeMap::new();
    let mut legacy_launcher = false;
    for entry in entries {
        let mut entry = entry.with_context(|| format!("cannot read {}", tarball.display()))?;
        let path = entry.path_bytes();
        let Ok(path) = std::str::from_utf8(&path) else {
            continue;
        };
        // Match the Fast bundle reader's handling of leading dots and slashes.
        let member = match path.trim_start_matches("./").trim_matches('/') {
            APK_DB => APK_DB,
            AGENT => AGENT,
            RUNTIME => RUNTIME,
            CRUN_SHIM => CRUN_SHIM,
            CRUN => CRUN,
            SLIRP => SLIRP,
            FAST_NFT => FAST_NFT,
            _ => continue,
        };
        ensure!(
            entry.header().entry_type().is_file(),
            "{member} must be a regular file",
        );
        ensure!(
            entry.size() <= MAX_MEMBER_BYTES,
            "{member} exceeds {MAX_MEMBER_BYTES} bytes",
        );
        let mut bytes = vec![0; usize::try_from(entry.size())?];
        entry
            .read_exact(&mut bytes)
            .with_context(|| format!("cannot read {member}"))?;
        if member != APK_DB {
            let (_, actual) = sha256_reader(bytes.as_slice())?;
            ensure!(
                binaries.insert(member, actual.clone()).is_none(),
                "duplicate {member}",
            );
            ensure!(
                entry.header().mode()? & 0o111 != 0,
                "{member} is not executable",
            );
            if member == CRUN_SHIM && bytes == LAUNCHER {
                legacy_launcher = true;
                continue;
            }
            if member == FAST_NFT {
                ensure!(
                    arch == Arch::X64
                        && entry.header().mode()? == 0o755
                        && entry.header().uid()? == 0
                        && entry.header().gid()? == 0,
                    "{member} requires x64 and a root-owned 0755 executable",
                );
                // This helper uses musl's dynamic loader to open Alpine's libnftables.
                distro::check_fast_nft(&bytes).with_context(|| format!("invalid {member}"))?;
                continue;
            }
            distro::check_agent(arch, &bytes)
                .with_context(|| format!("invalid {member} for {}", arch.label()))?;
            let expected = match member {
                CRUN => Some(crun_pin),
                SLIRP => Some(slirp_pin),
                _ => None,
            };
            if let Some(expected) = expected {
                ensure!(
                    actual == expected,
                    "{member} differs from its {} SHA256 pin",
                    arch.label(),
                );
            }
            continue;
        }
        ensure!(packages.is_none(), "duplicate {APK_DB}");
        let text = std::str::from_utf8(&bytes)
            .with_context(|| format!("{APK_DB} in {} is not UTF-8", tarball.display()))?;
        let machine = match arch {
            Arch::X64 => "A:x86_64",
            Arch::Arm64 => "A:aarch64",
        };
        ensure!(
            text.lines().any(|line| line == machine),
            "{} does not contain Alpine packages for {}",
            tarball.display(),
            arch.label(),
        );
        packages = Some(parse_installed(text));
    }
    for binary in [AGENT, RUNTIME, CRUN, CRUN_SHIM] {
        ensure!(
            binaries.contains_key(binary),
            "{} has no {binary}",
            tarball.display(),
        );
    }
    // setup.sh installs the same ELF under both names for argv[0] dispatch,
    // or the pinned shell launcher for an older prebuilt shim.
    ensure!(
        legacy_launcher || binaries[CRUN_SHIM] == binaries[RUNTIME],
        "{CRUN_SHIM} differs from {RUNTIME}",
    );
    ensure!(
        !(binaries.contains_key(FAST_NFT) && binaries.contains_key(SLIRP)),
        "{FAST_NFT} is restricted to the offline Fast profile",
    );
    Ok(Contents {
        packages: packages.with_context(|| format!("{} has no {APK_DB}", tarball.display()))?,
        has_egress: binaries.contains_key(SLIRP),
        binaries,
    })
}

/// Parses apk's `installed` database: blank-line separated records of `X:value` lines.
pub fn parse_installed(text: &str) -> Vec<ApkPackage> {
    let mut packages: Vec<ApkPackage> = text
        .split("\n\n")
        .filter_map(|record| {
            let field = |key: &str| {
                record
                    .lines()
                    .find_map(|line| line.strip_prefix(key))
                    .map(str::to_owned)
            };
            let name = field("P:")?;
            Some(ApkPackage {
                origin: field("o:").unwrap_or_else(|| name.clone()),
                version: field("V:").unwrap_or_default(),
                license: field("L:").unwrap_or_else(|| "unknown".to_owned()),
                name,
            })
        })
        .collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    packages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_name_version_license_and_origin() {
        let db = "C:Q1abc=\nP:musl\nV:1.2.5-r10\nA:x86_64\nL:MIT\no:musl\nF:lib\nR:ld-musl-x86_64.so.1\n\n\
                  C:Q1def=\nP:busybox-binsh\nV:1.37.0-r30\nL:GPL-2.0-only\no:busybox\n\n\
                  P:nolicense\nV:1\n\n";
        let packages = parse_installed(db);
        assert_eq!(
            packages,
            [
                ApkPackage {
                    name: "busybox-binsh".to_owned(),
                    version: "1.37.0-r30".to_owned(),
                    license: "GPL-2.0-only".to_owned(),
                    origin: "busybox".to_owned(),
                },
                ApkPackage {
                    name: "musl".to_owned(),
                    version: "1.2.5-r10".to_owned(),
                    license: "MIT".to_owned(),
                    origin: "musl".to_owned(),
                },
                ApkPackage {
                    name: "nolicense".to_owned(),
                    version: "1".to_owned(),
                    license: "unknown".to_owned(),
                    origin: "nolicense".to_owned(),
                },
            ],
        );
    }

    type Member<'a> = (&'a str, tar::EntryType, u32, &'a [u8]);
    const ARM_DB: Member<'static> = (
        "./lib/apk/db/installed",
        tar::EntryType::Regular,
        0o644,
        b"P:tini\nV:0.19.0-r3\nA:aarch64\nL:MIT\no:tini\n\n",
    );
    const X64_DB: Member<'static> = (
        APK_DB,
        tar::EntryType::Regular,
        0o644,
        b"P:tini\nV:0.19.0-r3\nA:x86_64\nL:MIT\no:tini\n\n",
    );

    fn agent(bytes: &[u8]) -> Member<'_> {
        (AGENT, tar::EntryType::Regular, 0o755, bytes)
    }

    fn runtime(bytes: &[u8]) -> Member<'_> {
        (RUNTIME, tar::EntryType::Regular, 0o755, bytes)
    }

    fn crun(bytes: &[u8]) -> Member<'_> {
        (CRUN, tar::EntryType::Regular, 0o755, bytes)
    }

    fn fast_nft(bytes: &[u8]) -> Member<'_> {
        (FAST_NFT, tar::EntryType::Regular, 0o755, bytes)
    }

    fn check(arch: Arch, members: &[Member<'_>]) -> anyhow::Result<Contents> {
        let launcher = (CRUN_SHIM, tar::EntryType::Regular, 0o755, LAUNCHER);
        let mut members = members.to_vec();
        members.push(launcher);
        inspect(arch, &members)
    }

    fn inspect(arch: Arch, members: &[Member<'_>]) -> anyhow::Result<Contents> {
        inspect_with_owner(arch, members, 0, 0)
    }

    fn inspect_with_owner(
        arch: Arch,
        members: &[Member<'_>],
        uid: u64,
        gid: u64,
    ) -> anyhow::Result<Contents> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("distro.tar.gz");
        let file = File::create(&path).unwrap();
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            file,
            flate2::Compression::fast(),
        ));
        for &(name, kind, mode, body) in members {
            let mut header = tar::Header::new_gnu();
            // Preserve a leading "./" so aliases are tested on every platform.
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(kind);
            header.set_size(body.len() as u64);
            header.set_mode(mode);
            header.set_uid(uid);
            header.set_gid(gid);
            header.set_cksum();
            builder.append(&header, body).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        let (_, expected) = sha256_reader(distro::agent_fixture(arch).as_slice()).unwrap();
        inspect_tarball(&path, arch, &expected, &expected)
    }

    #[test]
    fn packaged_agent_and_apk_architecture_must_both_match_in_either_order() {
        for (arch, db, other, wrong_db) in [
            (Arch::Arm64, ARM_DB, Arch::X64, X64_DB),
            (Arch::X64, X64_DB, Arch::Arm64, ARM_DB),
        ] {
            let valid = distro::agent_fixture(arch);
            let wrong = distro::agent_fixture(other);
            for agent_first in [false, true] {
                let check_pair = |db: Member<'_>, bytes: &[u8]| {
                    let mut members = [db, agent(bytes), runtime(&valid), crun(&valid)];
                    if agent_first {
                        members.reverse();
                    }
                    check(arch, &members)
                };
                let contents = check_pair(db, &valid).unwrap();
                assert!(!contents.has_egress);
                let packages = contents.packages;
                assert_eq!(packages.len(), 1);
                assert_eq!(packages[0].name, "tini");
                let err = check_pair(db, &wrong).unwrap_err();
                assert!(err.to_string().contains(AGENT));
                let err = check_pair(wrong_db, &valid).unwrap_err();
                assert!(err.to_string().contains("Alpine packages"));
            }
        }
    }

    #[test]
    fn oversized_agent_is_rejected_before_reading_the_body() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("distro.tar.gz");
        let mut header = tar::Header::new_gnu();
        header.set_path(AGENT).unwrap();
        header.set_mode(0o755);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(MAX_MEMBER_BYTES + 1);
        header.set_cksum();
        let mut archive = flate2::write::GzEncoder::new(
            File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        archive.write_all(header.as_bytes()).unwrap();
        archive.finish().unwrap();
        let err = packages_in_tarball(&path, Arch::Arm64).unwrap_err();
        assert!(err.to_string().contains("exceeds"), "{err}");
    }

    #[test]
    fn packaged_agent_must_be_a_unique_executable_regular_file() {
        let arch = Arch::Arm64;
        let elf = distro::agent_fixture(arch);
        let valid = agent(&elf);
        let mut dotted = valid;
        dotted.0 = "./usr/local/bin/wisp-agent";
        assert!(check(arch, &[dotted, ARM_DB, runtime(&elf), crun(&elf)]).is_ok());
        for invalid in [
            agent(b"not an ELF"),
            agent(&elf[..elf.len() - 1]),
            (AGENT, tar::EntryType::Regular, 0o644, elf.as_slice()),
            (AGENT, tar::EntryType::Symlink, 0o777, &[][..]),
        ] {
            let err = check(arch, &[ARM_DB, invalid]).unwrap_err();
            assert!(err.to_string().contains(AGENT), "{err}");
        }
        let missing = check(arch, &[ARM_DB]).unwrap_err();
        assert!(missing.to_string().contains(AGENT));
        let duplicate = check(arch, &[valid, ARM_DB, dotted]).unwrap_err();
        assert!(duplicate.to_string().contains("duplicate"));
        let missing_db = check(arch, &[valid, runtime(&elf), crun(&elf)]).unwrap_err();
        assert!(missing_db.to_string().contains(APK_DB));
        let duplicate_db = check(arch, &[ARM_DB, valid, ARM_DB]).unwrap_err();
        assert!(duplicate_db.to_string().contains("duplicate"));
    }

    #[test]
    fn packaged_runtime_is_required_unique_executable_and_native() {
        let arch = Arch::X64;
        let elf = distro::agent_fixture(arch);
        let wrong = distro::agent_fixture(Arch::Arm64);
        let valid = runtime(&elf);
        let mut dotted = valid;
        dotted.0 = "./usr/local/bin/containerd-shim-wisp-v2";
        assert!(check(arch, &[dotted, agent(&elf), X64_DB, crun(&elf)]).is_ok());
        for invalid in [
            runtime(&wrong),
            runtime(b"not an ELF"),
            (RUNTIME, tar::EntryType::Regular, 0o644, elf.as_slice()),
            (RUNTIME, tar::EntryType::Symlink, 0o777, &[][..]),
        ] {
            let err = check(arch, &[agent(&elf), X64_DB, invalid]).unwrap_err();
            assert!(err.to_string().contains(RUNTIME), "{err}");
        }
        let missing = check(arch, &[X64_DB, agent(&elf)]).unwrap_err();
        assert!(missing.to_string().contains(RUNTIME));
        let duplicate = check(arch, &[agent(&elf), valid, X64_DB, dotted]).unwrap_err();
        assert!(duplicate.to_string().contains("duplicate"));
    }

    #[test]
    fn optional_egress_must_match_its_architecture_and_pin() {
        let arch = Arch::X64;
        let elf = distro::agent_fixture(arch);
        let base = [agent(&elf), X64_DB, runtime(&elf), crun(&elf)];
        let slirp = (SLIRP, tar::EntryType::Regular, 0o755, elf.as_slice());
        let mut members = base.to_vec();
        members.push(slirp);
        assert!(check(arch, &members).unwrap().has_egress);
        members.push(slirp);
        let duplicate = check(arch, &members).unwrap_err();
        assert!(duplicate.to_string().contains("duplicate"));
        let mut tampered = elf.clone();
        tampered.push(0);
        let wrong = distro::agent_fixture(Arch::Arm64);
        for invalid in [
            (SLIRP, tar::EntryType::Regular, 0o755, wrong.as_slice()),
            (SLIRP, tar::EntryType::Regular, 0o755, tampered.as_slice()),
            (SLIRP, tar::EntryType::Regular, 0o644, elf.as_slice()),
            (SLIRP, tar::EntryType::Symlink, 0o777, &[][..]),
        ] {
            let mut members = base.to_vec();
            members.push(invalid);
            let err = check(arch, &members).unwrap_err();
            assert!(err.to_string().contains(SLIRP), "{err}");
        }
    }

    #[test]
    fn fast_nft_requires_a_unique_root_owned_x64_dynamic_executable() {
        let arch = Arch::X64;
        let elf = distro::agent_fixture(arch);
        let helper = distro::fast_nft_fixture();
        let valid = fast_nft(&helper);
        let mut dotted = valid;
        dotted.0 = "./usr/local/libexec/wisp-fast/nft";
        let base = [agent(&elf), X64_DB, runtime(&elf), crun(&elf)];
        let mut members = base.to_vec();
        members.push(dotted);
        check(arch, &members).unwrap();
        for invalid in [
            fast_nft(&elf),
            (FAST_NFT, tar::EntryType::Regular, 0o644, helper.as_slice()),
            (FAST_NFT, tar::EntryType::Regular, 0o777, helper.as_slice()),
            (FAST_NFT, tar::EntryType::Symlink, 0o777, &[][..]),
        ] {
            let err = check(arch, &[invalid]).unwrap_err();
            assert!(err.to_string().contains(FAST_NFT), "{err}");
        }
        let err = check(Arch::Arm64, &[valid]).unwrap_err();
        assert!(err.to_string().contains(FAST_NFT), "{err}");
        for (uid, gid) in [(1, 0), (0, 1)] {
            let err = inspect_with_owner(arch, &[valid], uid, gid).unwrap_err();
            assert!(err.to_string().contains(FAST_NFT), "{err}");
        }
        members.push(valid);
        let err = check(arch, &members).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");
        let mut absolute = valid;
        absolute.0 = "/usr/local/libexec/wisp-fast/nft";
        let err = check(arch, &[valid, absolute]).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");
        // The helper's dynamic ELF exception does not extend to the agent.
        let err = check(arch, &[agent(&helper)]).unwrap_err();
        assert!(err.to_string().contains(AGENT), "{err}");
    }

    #[test]
    fn offline_fast_requires_the_same_apk_notices_and_no_egress_helper() {
        let arch = Arch::X64;
        let elf = distro::agent_fixture(arch);
        let helper = distro::fast_nft_fixture();
        let base = [agent(&elf), X64_DB, runtime(&elf), crun(&elf)];
        let standard = check(arch, &base).unwrap();
        let mut members = base.to_vec();
        members.push(fast_nft(&helper));
        let mut fast = check(arch, &members).unwrap();
        standard.check_standard().unwrap();
        assert!(fast.check_standard().is_err());
        standard.check_offline_inventory(&fast).unwrap();
        assert!(standard.check_offline_inventory(&standard).is_err());
        assert!(fast.check_offline_inventory(&fast).is_err());
        let mut members = base.to_vec();
        members.push((SLIRP, tar::EntryType::Regular, 0o755, &elf));
        let egress = check(arch, &members).unwrap();
        assert!(standard.check_offline_inventory(&egress).is_err());
        assert!(egress.check_offline_inventory(&fast).is_err());
        members.push(fast_nft(&helper));
        let err = check(arch, &members).unwrap_err();
        assert!(err.to_string().contains(FAST_NFT), "{err}");
        fast.packages[0].license = "different".to_owned();
        assert!(standard.check_offline_inventory(&fast).is_err());
    }

    #[test]
    fn guest_binaries_must_match_the_selected_local_profile() {
        let arch = Arch::X64;
        let elf = distro::agent_fixture(arch);
        let helper = distro::fast_nft_fixture();
        let mut members = vec![agent(&elf), X64_DB, runtime(&elf), crun(&elf)];
        let contents = check(arch, &members).unwrap();
        members.push(fast_nft(&helper));
        let fast = check(arch, &members).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path();
        let agent = build.join("wisp-agent");
        let shim = build.join("containerd-shim-wisp-v2");
        std::fs::write(&agent, &elf).unwrap();
        assert!(contents.check_guest_build(build).is_err());
        std::fs::write(&shim, &elf).unwrap();
        contents.check_guest_build(build).unwrap();
        let nft = build.join("wisp-fast-nft");
        assert!(fast.check_guest_build(build).is_err());
        std::fs::write(&nft, &helper).unwrap();
        fast.check_guest_build(build).unwrap();
        std::fs::write(&nft, "other profile").unwrap();
        assert!(fast.check_guest_build(build).is_err());
        for path in [agent, shim] {
            std::fs::write(&path, "other profile").unwrap();
            assert!(contents.check_guest_build(build).is_err());
            std::fs::write(&path, &elf).unwrap();
        }
    }

    #[test]
    fn crun_alias_must_be_the_pinned_launcher_or_the_same_native_shim() {
        let arch = Arch::X64;
        let elf = distro::agent_fixture(arch);
        let mut other = elf.clone();
        other.push(1);
        for (alias, valid) in [
            (LAUNCHER, true),
            (elf.as_slice(), true),
            (other.as_slice(), false),
            (&b"#!/bin/false\n"[..], false),
        ] {
            let shim = (CRUN_SHIM, tar::EntryType::Regular, 0o755, alias);
            let mut members = [agent(&elf), X64_DB, runtime(&elf), crun(&elf), shim];
            for _ in 0..2 {
                let result = inspect(arch, &members);
                assert_eq!(result.is_ok(), valid, "{result:?}");
                members.reverse();
            }
        }
    }

    #[test]
    fn prebuilt_distro_requires_the_pinned_crun_binary() {
        let arch = Arch::X64;
        let elf = distro::agent_fixture(arch);
        let wrong = distro::agent_fixture(Arch::Arm64);
        let mut tampered = elf.clone();
        tampered.push(0);
        let base = [agent(&elf), X64_DB, runtime(&elf)];
        let missing = check(arch, &base).unwrap_err();
        assert!(missing.to_string().contains(CRUN));
        for invalid in [
            crun(&wrong),
            crun(&tampered),
            (CRUN, tar::EntryType::Regular, 0o644, elf.as_slice()),
            (CRUN, tar::EntryType::Symlink, 0o777, &[][..]),
        ] {
            let mut members = base.to_vec();
            members.push(invalid);
            let err = check(arch, &members).unwrap_err();
            assert!(err.to_string().contains(CRUN), "{err}");
        }
        let mut members = base.to_vec();
        members.push(crun(&elf));
        let mut alias = crun(&elf);
        alias.0 = "./usr/local/bin/crun";
        members.push(alias);
        let duplicate = check(arch, &members).unwrap_err();
        assert!(duplicate.to_string().contains("duplicate"));
    }
}
