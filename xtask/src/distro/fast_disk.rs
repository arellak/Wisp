//! Optional x64 Fast disk. All format and conversion work is on disposable guest files.
use std::{
    fmt::Write as _,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, ensure};

use super::{Output, check_interrupted, stage::append_bytes, step, wsl_builder::upload};
use crate::{
    download::{Artifact, fetch, sha256_file},
    util::{output, run_status},
    wsl::{self, User},
};

const STAGE_DIR: &str = "/var/tmp/wisp-fast-disk";

// qemu-img and its dependencies from the signed Alpine 3.23 x86_64 indexes.
// Extracted separately after export, so the distro's apk pins and package set stay intact.
fn tools() -> anyhow::Result<Vec<Artifact>> {
    include_str!("fast_disk.sha256")
        .lines()
        .map(|line| {
            let (sha, path) = line.split_once("  ").context("invalid Fast disk pin")?;
            let (channel, file) = path.split_once('/').context("missing APK channel")?;
            ensure!(
                matches!(channel, "main" | "community")
                    && !file.contains('/')
                    && file.ends_with(".apk"),
                "invalid Fast disk package {path}",
            );
            let pin = Artifact {
                url: format!("https://dl-cdn.alpinelinux.org/alpine/v3.23/{channel}/x86_64/{file}"),
                sha256: sha.to_owned(),
            };
            pin.validate()?;
            Ok(pin)
        })
        .collect()
}

pub(super) struct Builder {
    packages: Vec<(Artifact, PathBuf)>,
    vhdx: Output,
    pair: Output,
}

impl Builder {
    pub(super) fn prepare(cache: &Path, dir: &Path, stem: &str) -> anyhow::Result<Self> {
        step("fetch pinned Fast disk conversion tools");
        let mut packages = Vec::new();
        for pin in tools()? {
            check_interrupted()?;
            let path = fetch(&pin, cache)?;
            packages.push((pin, path));
        }
        Ok(Self {
            packages,
            vhdx: Output::new(dir, stem, "vhdx"),
            pair: Output::new(dir, stem, "vhdx.sha256"),
        })
    }

    fn write_inputs(&self, writer: impl Write, tarball: &Path, sha: &str) -> anyhow::Result<()> {
        let mut tar = tar::Builder::new(writer);
        tar.mode(tar::HeaderMode::Deterministic);
        let mut sums = format!("{sha}  rootfs.tar.gz\n");
        tar.append_path_with_name(tarball, "rootfs.tar.gz")?;
        for (pin, path) in &self.packages {
            tar.append_path_with_name(path, pin.file_name())?;
            writeln!(sums, "{}  {}", pin.sha256, pin.file_name())?;
        }
        append_bytes(&mut tar, "inputs.sha256", sums.as_bytes())?;
        append_bytes(&mut tar, "build.sh", include_bytes!("fast_disk.sh"))?;
        tar.into_inner()?.flush()?;
        Ok(())
    }

    pub(super) fn build(self, guest: &str, tarball: &Path, sha: &str) -> anyhow::Result<Image> {
        check_interrupted()?;
        step("stage the normalized Fast tarball and conversion tools");
        let unpack = format!("mkdir -m 700 {STAGE_DIR} && tar -xf - -C {STAGE_DIR}");
        upload(guest, &unpack, |stdin| {
            self.write_inputs(stdin, tarball, sha)
        })?;
        check_interrupted()?;

        step("create and check a 128 GiB dynamic Fast Commit disk");
        let expected = output(wsl::exec(
            guest,
            User::Root,
            "/bin/sh",
            &[format!("{STAGE_DIR}/build.sh")],
        )?)?;
        check_interrupted()?;

        step("stream the checked VHDX and verify its SHA256");
        let image = Image {
            vhdx: self.vhdx,
            pair: self.pair,
        };
        image.vhdx.discard_new();
        image.pair.discard_new();
        let file = File::create_new(&image.vhdx.new)?;
        let mut cat = wsl::exec(
            guest,
            User::Root,
            "/bin/cat",
            &[format!("{STAGE_DIR}/image.vhdx")],
        )?;
        cat.stdout(file.try_clone()?);
        ensure!(run_status(cat)?, "failed to stream VHDX from {guest}");
        file.sync_all()?;
        drop(file);
        check_interrupted()?;
        image.verify(sha, &expected)?;
        Ok(image)
    }
}

pub(super) struct Image {
    vhdx: Output,
    pair: Output,
}

impl Image {
    fn verify(&self, tar_sha: &str, expected: &str) -> anyhow::Result<()> {
        let disk_sha = sha256_file(&self.vhdx.new)?;
        ensure!(
            expected.trim_end() == format!("{disk_sha}  image.vhdx"),
            "VHDX SHA256 differs from the verified guest image",
        );
        let mut pair = File::create_new(&self.pair.new)?;
        writeln!(pair, "{tar_sha} {disk_sha}")?;
        pair.sync_all()?;
        Ok(())
    }

    pub(super) fn publish(self) -> anyhow::Result<()> {
        self.vhdx.publish()?;
        // The installer accepts a disk only when both hashes in this last file match.
        self.pair.publish()?;
        println!("vhdx      {}", self.vhdx.path.display());
        println!("hashes    {}", self.pair.path.display());
        Ok(())
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        self.vhdx.discard_new();
        self.pair.discard_new();
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs};

    use super::*;

    #[test]
    fn conversion_tool_pins_are_unique_and_exclude_strace() {
        let pins = tools().unwrap();
        let names: BTreeSet<_> = pins.iter().map(Artifact::file_name).collect();
        assert_eq!(names.len(), pins.len());
        assert_eq!(names.len(), 21);
        assert!(names.iter().any(|name| name.starts_with("qemu-img-")));
        assert!(names.iter().all(|name| !name.starts_with("strace-")));
    }

    fn candidate(dir: &Path) -> Image {
        let image = Image {
            vhdx: Output::new(dir, "bundle", "vhdx"),
            pair: Output::new(dir, "bundle", "vhdx.sha256"),
        };
        fs::write(&image.vhdx.new, "disk").unwrap();
        image
    }

    #[test]
    fn matching_stream_publishes_exactly_one_digest_pair() {
        let dir = tempfile::tempdir().unwrap();
        let image = candidate(dir.path());
        let tar = "a".repeat(64);
        let disk = sha256_file(&image.vhdx.new).unwrap();
        image
            .verify(&tar, &format!("{disk}  image.vhdx\n"))
            .unwrap();
        assert!(!image.vhdx.path.exists());
        assert!(!image.pair.path.exists());
        image.publish().unwrap();
        assert_eq!(fs::read(dir.path().join("bundle.vhdx")).unwrap(), b"disk");
        assert_eq!(
            fs::read_to_string(dir.path().join("bundle.vhdx.sha256")).unwrap(),
            format!("{tar} {disk}\n"),
        );
    }

    #[test]
    fn damaged_or_interrupted_stream_keeps_the_previous_pair() {
        let dir = tempfile::tempdir().unwrap();
        for damaged in [true, false] {
            let image = candidate(dir.path());
            fs::write(&image.vhdx.path, "old disk").unwrap();
            fs::write(&image.pair.path, "old hashes").unwrap();
            let disk = sha256_file(&image.vhdx.new).unwrap();
            if damaged {
                fs::write(&image.vhdx.new, "partial").unwrap();
            }
            let result = image.verify(&"a".repeat(64), &format!("{disk}  image.vhdx\n"));
            assert_eq!(result.is_err(), damaged);
            // Even a verified image can be interrupted before publish().
            drop(image);
            assert!(!dir.path().join("bundle.vhdx.new").exists());
            assert!(!dir.path().join("bundle.vhdx.sha256.new").exists());
            assert_eq!(
                fs::read(dir.path().join("bundle.vhdx")).unwrap(),
                b"old disk",
            );
            assert_eq!(
                fs::read(dir.path().join("bundle.vhdx.sha256")).unwrap(),
                b"old hashes",
            );
        }
    }
}
