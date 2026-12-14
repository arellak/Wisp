use std::{collections::BTreeSet, fs::File, io::Read, path::Path};

use anyhow::{Context, ensure};
use flate2::read::GzDecoder;

use super::notices::ApkPackage;
use crate::{arch::Arch, distro};

const APK_DB: &str = "lib/apk/db/installed";
const AGENT: &str = "usr/local/bin/wisp-agent";
const RUNTIME: &str = "usr/local/bin/containerd-shim-wisp-v2";
const MAX_MEMBER_BYTES: u64 = 32 * 1024 * 1024;

/// A prebuilt distro can bypass build-distro. Verify both bundled executables
/// and read the package list from the actual archive in one pass.
pub fn packages_in_tarball(tarball: &Path, arch: Arch) -> anyhow::Result<Vec<ApkPackage>> {
    let file = File::open(tarball).with_context(|| format!("cannot open {}", tarball.display()))?;
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let entries = archive
        .entries()
        .with_context(|| format!("cannot read {}", tarball.display()))?;
    let mut packages = None;
    let mut binaries = BTreeSet::new();
    for entry in entries {
        let mut entry = entry.with_context(|| format!("cannot read {}", tarball.display()))?;
        let path = entry.path_bytes();
        let Ok(path) = std::str::from_utf8(&path) else {
            continue;
        };
        let member = match path.trim_start_matches("./") {
            APK_DB => APK_DB,
            AGENT => AGENT,
            RUNTIME => RUNTIME,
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
            ensure!(binaries.insert(member), "duplicate {member}");
            ensure!(
                entry.header().mode()? & 0o111 != 0,
                "{member} is not executable",
            );
            distro::check_agent(arch, &bytes)
                .with_context(|| format!("invalid {member} for {}", arch.label()))?;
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
    for binary in [AGENT, RUNTIME] {
        ensure!(
            binaries.contains(binary),
            "{} has no {binary}",
            tarball.display(),
        );
    }
    packages.with_context(|| format!("{} has no {APK_DB}", tarball.display()))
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

    fn check(arch: Arch, members: &[Member<'_>]) -> anyhow::Result<Vec<ApkPackage>> {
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
            header.set_cksum();
            builder.append(&header, body).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        packages_in_tarball(&path, arch)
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
                    let mut members = [db, agent(bytes), runtime(&valid)];
                    if agent_first {
                        members.reverse();
                    }
                    check(arch, &members)
                };
                let packages = check_pair(db, &valid).unwrap();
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
        assert!(check(arch, &[dotted, ARM_DB, runtime(&elf)]).is_ok());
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
        let missing_db = check(arch, &[valid, runtime(&elf)]).unwrap_err();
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
        assert!(check(arch, &[dotted, agent(&elf), X64_DB]).is_ok());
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
}
