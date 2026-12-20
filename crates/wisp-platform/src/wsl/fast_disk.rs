//! A preformatted template is only a first-install input. Keep the original
//! tarball for normal upgrade and recovery, including on an existing disk.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use crate::engine::{HostError, Release};

pub(super) struct Template {
    pub path: PathBuf,
    // Keep write and delete sharing disabled through WSL's copy.
    _disk: File,
    bundle: File,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn check_install_dir(dir: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(dir)?.is_dir() || fs::read_dir(dir)?.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Fast disk import needs an empty install directory. Existing files were kept",
        ));
    }
    Ok(())
}

fn open(path: &Path) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid("expected a regular Fast disk input"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
        options.share_mode(FILE_SHARE_READ.0);
    }
    options.open(path)
}

fn digest(file: &mut File) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn checksums(path: &Path) -> io::Result<(String, String)> {
    let mut pair = String::new();
    open(&path.with_extension("vhdx.sha256"))?
        .take(131)
        .read_to_string(&mut pair)?;
    let Some((archive, disk)) = pair
        .strip_suffix('\n')
        .and_then(|line| line.split_once(' '))
    else {
        return Err(invalid("invalid Fast disk checksum file"));
    };
    if ![archive, disk].into_iter().all(|sha| {
        sha.len() == 64
            && sha
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }) {
        return Err(invalid("invalid Fast disk checksum file"));
    }
    Ok((archive.to_owned(), disk.to_owned()))
}

fn verified_archive(bundle: &Path, expected: &str) -> io::Result<File> {
    let mut file = open(bundle)?;
    if digest(&mut file)? != expected {
        return Err(invalid(
            "Fast archive checksum mismatch, rebuild the matching tarball and VHDX",
        ));
    }
    file.rewind()?;
    Ok(file)
}

/// Upgrades extract the tarball into an existing disk. Only first import
/// and full replacement require reading the VHDX template as well.
pub(super) fn open_archive(bundle: &Path, disk_upgrade: bool) -> io::Result<File> {
    if disk_upgrade {
        let (expected, _) = checksums(&disk_path(bundle))?;
        verified_archive(bundle, &expected)
    } else {
        open(bundle)
    }
}

fn verify(bundle: &Path, path: &Path) -> io::Result<Template> {
    let (archive_sha, disk_sha) = checksums(path)?;
    let mut disk = open(path)?;
    let mut signature = [0; 8];
    disk.read_exact(&mut signature)?;
    if &signature != b"vhdxfile" || !(2 << 20..=1 << 30).contains(&disk.metadata()?.len()) {
        return Err(invalid("expected a fresh Wisp Fast VHDX template"));
    }
    disk.rewind()?;
    let archive = verified_archive(bundle, &archive_sha)?;
    if digest(&mut disk)? != disk_sha {
        return Err(invalid(
            "Fast disk checksum mismatch, rebuild the matching tarball and VHDX",
        ));
    }
    Ok(Template {
        path: path.to_owned(),
        _disk: disk,
        bundle: archive,
    })
}

fn disk_path(bundle: &Path) -> PathBuf {
    bundle.with_extension("").with_extension("vhdx")
}

/// Check the offline template and tarball before packaging a trusted local
/// build. The sidecar detects corruption and stale pairs, not their origin.
pub fn verify_fast_disk_bundle(bundle: &Path) -> io::Result<Release> {
    let guard = verify(bundle, &disk_path(bundle))?;
    super::bundle::read_fast_image(&guard.bundle, false)?
        .release()
        .ok_or_else(|| invalid("missing Fast release"))
}

pub(super) async fn template(bundle: &Path) -> Result<Template, HostError> {
    let disk = disk_path(bundle);
    let source = bundle.to_owned();
    let target = disk.clone();
    tokio::task::spawn_blocking(move || verify(&source, &target))
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .map_err(|source| HostError::BundleUnreadable { path: disk, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leftover_disk_is_never_an_import_target() {
        let dir = tempfile::tempdir().unwrap();
        check_install_dir(dir.path()).unwrap();
        let existing = dir.path().join("ext4.vhdx");
        fs::write(&existing, b"keep").unwrap();
        assert!(check_install_dir(dir.path()).is_err());
        assert_eq!(fs::read(existing).unwrap(), b"keep");
    }

    #[test]
    fn upgrade_verifies_only_the_archive_and_pins_it_for_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let tar = dir.path().join("wisp-fast.tar.gz");
        let sums = dir.path().join("wisp-fast.vhdx.sha256");
        fs::write(&tar, b"upgrade").unwrap();
        assert!(open_archive(&tar, false).is_ok());
        assert!(open_archive(&tar, true).is_err());
        let sha = digest(&mut open(&tar).unwrap()).unwrap();
        let disk = "b".repeat(64);
        let pair = format!("{sha} {disk}\n");
        for bad in [
            format!("{sha}\n"),
            format!("{sha} {disk}"),
            format!("{sha} {}\n", "z".repeat(64)),
            format!("{pair}extra"),
            format!("{disk} {sha}\n"),
        ] {
            fs::write(&sums, bad).unwrap();
            assert!(open_archive(&tar, true).is_err());
        }
        fs::write(&sums, &pair).unwrap();
        // No VHDX exists. Upgrading a persistent guest never copies the template.
        let mut archive = open_archive(&tar, true).unwrap();
        #[cfg(windows)]
        {
            assert!(File::options().write(true).open(&tar).is_err());
            assert!(fs::rename(&tar, dir.path().join("other.tar.gz")).is_err());
        }
        let mut body = Vec::new();
        archive.read_to_end(&mut body).unwrap();
        assert_eq!(body.as_slice(), b"upgrade");
        drop(archive);
        fs::write(&tar, b"changed").unwrap();
        assert!(open_archive(&tar, true).is_err());
    }

    #[tokio::test]
    async fn only_a_complete_matching_archive_and_disk_can_be_imported() {
        let dir = tempfile::tempdir().unwrap();
        let tar = dir.path().join("wisp-distro-0.3.0.tar.gz");
        let disk = dir.path().join("wisp-distro-0.3.0.vhdx");
        let sums = dir.path().join("wisp-distro-0.3.0.vhdx.sha256");
        fs::write(&tar, b"example").unwrap();
        assert!(template(&tar).await.is_err());
        fs::write(&disk, b"vhdxfile").unwrap();
        File::options()
            .write(true)
            .open(&disk)
            .unwrap()
            .set_len(2 << 20)
            .unwrap();
        let valid = format!(
            "{} {}\n",
            digest(&mut open(&tar).unwrap()).unwrap(),
            digest(&mut open(&disk).unwrap()).unwrap(),
        );
        fs::write(&sums, &valid).unwrap();
        assert_eq!(template(&tar).await.unwrap().path, disk);
        assert!(verify_fast_disk_bundle(&tar).is_err());
        fs::write(&sums, format!("{valid}extra")).unwrap();
        assert!(template(&tar).await.is_err());
        fs::write(&sums, &valid).unwrap();
        fs::write(&tar, b"different").unwrap();
        assert!(template(&tar).await.is_err());
        fs::write(&tar, b"example").unwrap();
        File::options()
            .write(true)
            .open(&disk)
            .unwrap()
            .set_len((2 << 20) + 1)
            .unwrap();
        assert!(template(&tar).await.is_err());
        fs::write(&disk, b"broken").unwrap();
        assert!(template(&tar).await.is_err());
    }
}
