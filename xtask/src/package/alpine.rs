use std::{fs::File, io::Read, path::Path};

use anyhow::{Context, bail};
use flate2::read::GzDecoder;

use super::notices::ApkPackage;

const APK_DB: &str = "lib/apk/db/installed";

/// The packages recorded in the distro tarball's apk database, sorted by name.
pub fn packages_in_tarball(
    tarball: &Path,
    arch: crate::arch::Arch,
) -> anyhow::Result<Vec<ApkPackage>> {
    let file = File::open(tarball).with_context(|| format!("cannot open {}", tarball.display()))?;
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let entries = archive
        .entries()
        .with_context(|| format!("cannot read {}", tarball.display()))?;
    for entry in entries {
        let mut entry = entry.with_context(|| format!("cannot read {}", tarball.display()))?;
        let path = entry.path()?.to_string_lossy().into_owned();
        if path.trim_start_matches("./") != APK_DB {
            continue;
        }
        let mut text = String::new();
        entry
            .read_to_string(&mut text)
            .with_context(|| format!("{APK_DB} in {} is not UTF-8", tarball.display()))?;
        let machine = match arch {
            crate::arch::Arch::X64 => "A:x86_64",
            crate::arch::Arch::Arm64 => "A:aarch64",
        };
        anyhow::ensure!(
            text.lines().any(|line| line == machine),
            "{} does not contain Alpine packages for {}",
            tarball.display(),
            arch.label(),
        );
        return Ok(parse_installed(&text));
    }
    bail!("{} has no {APK_DB}", tarball.display())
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

    #[test]
    fn finds_the_database_in_a_tarball() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("distro.tar.gz");
        let file = File::create(&path).unwrap();
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            file,
            flate2::Compression::fast(),
        ));
        let body = b"P:tini\nV:0.19.0-r3\nA:aarch64\nL:MIT\no:tini\n\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "./lib/apk/db/installed", &body[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
        assert!(packages_in_tarball(&path, crate::arch::Arch::X64).is_err());
        let packages = packages_in_tarball(&path, crate::arch::Arch::Arm64).unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name, "tini");
    }
}
