use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
};

use flate2::read::GzDecoder;

use crate::engine::Release;

pub const RELEASE_PATH: &str = "/etc/wisp-release";
/// The image's file list, recorded in the guest at install and upgrade so the next upgrade can
/// remove what the new image dropped.
pub const FILES_PATH: &str = "/usr/lib/wisp/image-files";

/// Never removed by an upgrade: engine data, and paths WSL mounts or owns at boot.
const KEEP: &[&str] = &[
    "/var/lib/docker",
    "/var/lib/containerd",
    "/init",
    "/dev",
    "/proc",
    "/sys",
    "/run",
    "/mnt",
    "/tmp",
    "/usr/lib/wsl",
    RELEASE_PATH,
    FILES_PATH,
];

/// What a distro tarball from `cargo xtask build-distro` contains.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Image {
    pub release_text: Option<String>,
    pub files: BTreeSet<String>,
}

impl Image {
    pub fn release(&self) -> Option<Release> {
        self.release_text.as_deref().and_then(Release::parse)
    }

    pub fn files_text(&self) -> String {
        self.files.iter().fold(String::new(), |mut text, path| {
            text.push_str(path);
            text.push('\n');
            text
        })
    }

    /// Paths listed in the previous image's file list that this image no longer has, deepest
    /// first so directories empty before they are removed.
    pub fn stale(&self, previous: &str) -> Vec<String> {
        let mut stale: Vec<String> = previous
            .lines()
            .filter_map(guest_path)
            .filter(|path| !self.files.contains(path) && !kept(path))
            .collect();
        stale.sort();
        stale.dedup();
        stale.reverse();
        stale
    }
}

fn kept(path: &str) -> bool {
    KEEP.iter().any(|keep| {
        path == *keep
            || path
                .strip_prefix(keep)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// `./usr/bin/x` and `usr/bin/x/` become `/usr/bin/x`; the root, relative escapes and names the
/// guest scripts cannot carry are dropped.
fn guest_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start_matches("./").trim_matches('/');
    if trimmed.is_empty()
        || trimmed.contains(['\n', '\r', '\0'])
        || trimmed
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    Some(format!("/{trimmed}"))
}

pub fn read_image(tarball: &Path) -> io::Result<Image> {
    scan(File::open(tarball)?, None)
}

const FAST_PROGRAMS: &[&str] = &[
    "/usr/local/bin/wisp-agent",
    "/usr/local/bin/containerd",
    "/usr/local/bin/containerd-shim-runc-v2",
    "/usr/local/bin/containerd-shim-wisp-v2",
    "/usr/local/bin/containerd-shim-wisp-crun-v2",
    "/usr/local/bin/dockerd",
    "/usr/local/bin/runc",
    "/usr/local/bin/crun",
];
const SLIRP: &str = "/usr/local/bin/slirp4netns";
const FAST_NFT: &str = "/usr/local/libexec/wisp-fast/nft";

pub(super) fn read_fast_image(file: &File, egress: bool) -> io::Result<Image> {
    scan(file, Some(egress))
}

fn scan(file: impl Read, fast: Option<bool>) -> io::Result<Image> {
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let mut image = Image::default();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.into_owned();
        let Some(path) = guest_path(&name.to_string_lossy()) else {
            if fast.is_some() && !matches!(name.to_str(), Some("." | "./" | "/")) {
                return Err(io::Error::other("invalid path in Fast image"));
            }
            continue;
        };
        if fast.is_some() {
            let nft = path == FAST_NFT;
            let program = FAST_PROGRAMS.contains(&path.as_str()) || path == SLIRP || nft;
            let header = entry.header();
            if (program || path == RELEASE_PATH)
                && (image.files.contains(&path)
                    || !header.entry_type().is_file()
                    || entry.size() == 0
                    || (program && header.mode()? & 0o111 == 0)
                    || (nft
                        && (header.mode()? != 0o755 || header.uid()? != 0 || header.gid()? != 0)))
            {
                return Err(io::Error::other(format!("invalid Fast image entry {path}")));
            }
        }
        if path == RELEASE_PATH {
            if entry.size() > 64 * 1024 {
                return Err(io::Error::other("oversized release metadata"));
            }
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            image.release_text = Some(text);
        }
        image.files.insert(path);
    }
    if let Some(egress) = fast {
        let release = image.release();
        validate_fast_release(release.as_ref(), egress)?;
        let nft = release
            .as_ref()
            .is_some_and(|r| r.get("WISP_FAST_NFT") == Some("1"));
        for path in FAST_PROGRAMS
            .iter()
            .copied()
            .chain(egress.then_some(SLIRP))
            .chain(nft.then_some(FAST_NFT))
        {
            if !image.files.contains(path) {
                return Err(io::Error::other(format!("Fast image is missing {path}")));
            }
        }
        // The tar iterator stops on the first zero header. Consume the
        // second block and padding so the decoder verifies its gzip trailer.
        let mut reader = archive.into_inner();
        let mut bytes = [0; 8192];
        let mut remaining = 0u64;
        loop {
            let n = reader.read(&mut bytes)?;
            if n == 0 {
                break;
            }
            if bytes[..n].iter().any(|b| *b != 0) {
                return Err(io::Error::other("unexpected data after Fast archive"));
            }
            remaining += n as u64;
        }
        if remaining < 512 || !remaining.is_multiple_of(512) {
            return Err(io::Error::other("incomplete Fast archive trailer"));
        }
    }
    Ok(image)
}

/// Reads only up to `/etc/wisp-release`. The tarball is sorted by path, so this skips the
/// large `/usr` tree that a full read decompresses on every daemon start (GH-289).
pub fn peek_release(tarball: &Path) -> io::Result<Option<Release>> {
    let file = File::open(tarball)?;
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    for entry in archive.entries()? {
        let mut entry = entry?;
        if guest_path(&entry.path()?.to_string_lossy()).as_deref() == Some(RELEASE_PATH) {
            if entry.size() > 64 * 1024 {
                return Err(io::Error::other("oversized release metadata"));
            }
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            return Ok(Release::parse(&text));
        }
    }
    Ok(None)
}

/// Fast is an opt-in guest ABI. A valid release from a different setup must
/// never trigger a replacement of the fast guest, even on a version match.
pub(super) fn validate_fast_release(release: Option<&Release>, egress: bool) -> io::Result<()> {
    let invalid = |message: &'static str| io::Error::new(io::ErrorKind::InvalidData, message);
    let release = release
        .filter(|release| !release.version().is_empty())
        .ok_or_else(|| invalid("the image has no valid /etc/wisp-release"))?;
    if release.get("WISP_FAST_PROFILE") != Some("1") {
        return Err(invalid(
            "expected a Wisp Fast image with WISP_FAST_PROFILE=1",
        ));
    }
    if release.get("CRUN_VERSION").is_none_or(str::is_empty) {
        return Err(invalid("the Wisp Fast image is missing CRUN_VERSION"));
    }
    if let Some(marker) = release.get("WISP_FAST_NFT")
        && (marker != "1" || egress || release.get("SLIRP4NETNS_VERSION").is_some())
    {
        return Err(invalid("invalid offline Wisp Fast nft helper marker"));
    }
    if !release
        .get("PAYLOAD_SHA256")
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(invalid("the Wisp Fast image has an invalid PAYLOAD_SHA256"));
    }
    if egress && release.get("SLIRP4NETNS_VERSION").is_none_or(str::is_empty) {
        return Err(invalid(
            "egress requires a Wisp Fast image built with --fast-egress",
        ));
    }
    Ok(())
}

/// Reads `/etc/wisp-release` out of a distro tarball, and checks that the whole tarball reads.
pub fn read_release(tarball: &Path) -> io::Result<Option<Release>> {
    read_image(tarball).map(|image| image.release())
}

#[cfg(test)]
pub(super) mod tests {
    use flate2::{Compression, write::GzEncoder};

    use super::*;

    fn tarball(dir: &Path, entries: &[(&str, &str)]) -> std::path::PathBuf {
        tarball_with_nft(dir, entries, 0o755, 0, 0, tar::EntryType::Regular)
    }

    fn tarball_with_nft(
        dir: &Path,
        entries: &[(&str, &str)],
        mode: u32,
        uid: u64,
        gid: u64,
        kind: tar::EntryType,
    ) -> std::path::PathBuf {
        let path = dir.join("distro.tar.gz");
        let gz = GzEncoder::new(File::create(&path).unwrap(), Compression::fast());
        let mut builder = tar::Builder::new(gz);
        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(if name.contains("/bin/") { 0o755 } else { 0o644 });
            if guest_path(name).as_deref() == Some(FAST_NFT) {
                header.set_mode(mode);
                header.set_uid(uid);
                header.set_gid(gid);
                header.set_entry_type(kind);
            }
            header.set_cksum();
            builder
                .append_data(&mut header, name, content.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    fn fast_image(path: &Path, egress: bool) -> io::Result<Image> {
        read_fast_image(&File::open(path)?, egress)
    }

    #[test]
    fn finds_the_release_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = tarball(
            dir.path(),
            &[
                ("./bin/busybox", "elf"),
                (
                    "./etc/wisp-release",
                    "WISP_DISTRO_VERSION=0.2.0\nBUILD_COMMIT=abc\n",
                ),
            ],
        );
        let release = read_release(&path).unwrap().unwrap();
        assert_eq!(release.to_string(), "0.2.0 (abc)");
        assert_eq!(peek_release(&path).unwrap(), Some(release));
    }

    fn fast_release() -> String {
        format!(
            "WISP_DISTRO_VERSION=0.3.0\nWISP_FAST_PROFILE=1\nCRUN_VERSION=1.27\nPAYLOAD_SHA256={}\n",
            "aF23".repeat(16),
        )
    }

    fn fast_entries(release: &str) -> Vec<(&str, &str)> {
        let mut files = vec![("etc/wisp-release", release)];
        for binary in FAST_PROGRAMS {
            files.push((binary.trim_start_matches('/'), "program"));
        }
        if release.contains("SLIRP4NETNS_VERSION=") {
            files.push((SLIRP.trim_start_matches('/'), "program"));
        }
        files
    }

    pub(in crate::wsl) fn upgrade_fixture(dir: &Path) -> std::path::PathBuf {
        let release = fast_release();
        tarball(dir, &fast_entries(&release))
    }

    #[test]
    fn full_fast_scan_rejects_missing_programs_duplicate_markers_and_truncated_gzip() {
        let dir = tempfile::tempdir().unwrap();
        let release = fast_release() + "SLIRP4NETNS_VERSION=1.3.8\n";
        let mut files = fast_entries(&release);
        let path = tarball(dir.path(), &files);
        fast_image(&path, true).unwrap();
        let mut data = std::fs::read(&path).unwrap();
        data.truncate(data.len() - 3);
        std::fs::write(&path, data).unwrap();
        assert!(fast_image(&path, true).is_err());
        files.push(("./etc/wisp-release", &release));
        assert!(fast_image(&tarball(dir.path(), &files), false).is_err());
        let _ = files.pop();
        let _ = files.pop();
        let path = tarball(dir.path(), &files);
        assert!(fast_image(&path, true).is_err());
        assert!(fast_image(&path, false).is_ok());
        let _ = files.pop();
        assert!(fast_image(&tarball(dir.path(), &files), false).is_err());
    }

    #[test]
    fn only_a_marked_fast_guest_requires_a_unique_root_owned_nft_helper() {
        use tar::EntryType::{Regular, Symlink};

        let dir = tempfile::tempdir().unwrap();
        let legacy = fast_release();
        let marked = legacy.clone() + "WISP_FAST_NFT=1\n";
        let mut files = fast_entries(&legacy);
        fast_image(&tarball(dir.path(), &files), false).unwrap();
        files[0].1 = &marked;
        let missing = tarball(dir.path(), &files);
        assert!(fast_image(&missing, false).is_err());
        read_image(&missing).unwrap();
        files.push((FAST_NFT.trim_start_matches('/'), "program"));
        fast_image(&tarball(dir.path(), &files), false).unwrap();
        for (mode, uid, gid, kind) in [
            (0o644, 0, 0, Regular),
            (0o777, 0, 0, Regular),
            (0o755, 1, 0, Regular),
            (0o755, 0, 1, Regular),
            (0o755, 0, 0, Symlink),
        ] {
            let path = tarball_with_nft(dir.path(), &files, mode, uid, gid, kind);
            assert!(fast_image(&path, false).is_err());
        }
        files.push(("./usr/local/libexec/wisp-fast/nft", "duplicate"));
        assert!(fast_image(&tarball(dir.path(), &files), false).is_err());
        let _ = files.pop();
        files.last_mut().unwrap().1 = "";
        assert!(fast_image(&tarball(dir.path(), &files), false).is_err());
    }

    #[test]
    fn fast_requires_its_profile_runtime_and_complete_payload_digest() {
        let valid = fast_release();
        let digest = "aF23".repeat(16);
        assert!(validate_fast_release(Release::parse(&valid).as_ref(), false).is_ok());
        for invalid in [
            String::new(),
            "WISP_DISTRO_VERSION=0.3.0\n".to_owned(),
            valid.replace("0.3.0", ""),
            valid.replace("WISP_FAST_PROFILE=1\n", ""),
            valid.replace("WISP_FAST_PROFILE=1", "WISP_FAST_PROFILE=2"),
            format!("{valid}WISP_FAST_NFT=2\n"),
            format!("{valid}WISP_FAST_NFT=1\nSLIRP4NETNS_VERSION=1.3.8\n"),
            valid.replace("CRUN_VERSION=1.27\n", ""),
            valid.replace("1.27", "  "),
            valid.replace(&format!("PAYLOAD_SHA256={digest}\n"), ""),
            valid.replace(&digest, &"a".repeat(63)),
            valid.replace(&digest, &"f".repeat(65)),
            valid.replace(&digest, &"g".repeat(64)),
        ] {
            assert!(
                validate_fast_release(Release::parse(&invalid).as_ref(), false).is_err(),
                "{invalid:?}",
            );
        }
    }

    #[test]
    fn egress_requires_the_optional_helper_but_offline_can_use_either_image() {
        for (extra, supported) in [
            ("", false),
            ("SLIRP4NETNS_VERSION=  \n", false),
            ("SLIRP4NETNS_VERSION=1.3.8\n", true),
        ] {
            let release = Release::parse(&(fast_release() + extra));
            assert!(validate_fast_release(release.as_ref(), false).is_ok());
            assert_eq!(
                validate_fast_release(release.as_ref(), true).is_ok(),
                supported,
            );
        }
    }

    #[tokio::test]
    async fn fast_rechecks_the_archive_before_replacing_a_disk_without_touching_wsl() {
        use crate::{
            engine::{AgentSettings, Backend, CarrierConnector, HostError},
            wsl::{DistroName, WslBackend, WslBackendConfig},
        };

        let dir = tempfile::tempdir().unwrap();
        let valid = fast_release() + "SLIRP4NETNS_VERSION=1.3.8\n";
        let bundle = tarball(dir.path(), &fast_entries(&valid));
        let config = WslBackendConfig {
            distro: DistroName::new("wisp-test-fast-0123456789abcdef0123456789abcdef").unwrap(),
            install_dir: dir.path().join("guest"),
            bundle,
            agent_program: String::new(),
            agent_args: Vec::new(),
        };
        let connector = CarrierConnector::new(AgentSettings::default());
        let fast = WslBackend::new(config.clone(), connector.clone());
        assert_eq!(
            fast.bundled_release().await.unwrap(),
            Release::parse(&valid),
        );
        fast.verify_replacement().await.unwrap();

        let other = "WISP_DISTRO_VERSION=0.3.0\n";
        let _ = tarball(dir.path(), &[("etc/wisp-release", other)]);
        assert!(matches!(
            fast.verify_replacement().await,
            Err(HostError::BundleUnreadable { .. }),
        ));
        let fresh = WslBackend::new(config.clone(), connector.clone());
        assert!(matches!(
            fresh.bundled_release().await,
            Err(HostError::BundleUnreadable { .. }),
        ));
        let ordinary = WslBackend::new(
            WslBackendConfig {
                distro: DistroName::default(),
                ..config
            },
            connector,
        );
        assert_eq!(
            ordinary.bundled_release().await.unwrap(),
            Release::parse(other),
        );
    }

    #[test]
    fn peeking_stops_at_the_release_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = tarball(
            dir.path(),
            &[
                (
                    "./etc/wisp-release",
                    "WISP_DISTRO_VERSION=0.2.0
BUILD_COMMIT=abc
",
                ),
                ("./usr/bin/dockerd", "elf"),
            ],
        );
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - 20);
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_release(&path).is_err(), "a full read sees the damage");
        assert_eq!(
            peek_release(&path).unwrap().unwrap().to_string(),
            "0.2.0 (abc)",
        );
        assert_eq!(
            peek_release(&dir.path().join("none.tar.gz"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound,
        );
    }

    #[test]
    fn a_tarball_without_release_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = tarball(dir.path(), &[("etc/hostname", "localhost\n")]);
        assert_eq!(read_release(&path).unwrap(), None);
    }

    #[test]
    fn lists_the_image_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = tarball(
            dir.path(),
            &[
                ("./usr/bin/old-tool", "elf"),
                ("usr/local/bin/wisp-agent", "elf"),
                ("./etc/wisp-release", "WISP_DISTRO_VERSION=0.2.0\n"),
            ],
        );
        let image = read_image(&path).unwrap();
        assert_eq!(
            image.files_text(),
            "/etc/wisp-release\n/usr/bin/old-tool\n/usr/local/bin/wisp-agent\n",
        );
        assert_eq!(image.release().unwrap().version(), "0.2.0");
    }

    #[test]
    fn stale_paths_are_what_the_new_image_dropped() {
        let image = Image {
            release_text: None,
            files: ["/usr", "/usr/bin", "/usr/bin/keep", "/etc", "/etc/new"]
                .map(str::to_owned)
                .into(),
        };
        let previous = "/usr\n/usr/bin\n/usr/bin/keep\n/usr/bin/gone\n/usr/share/old\n/usr/share/old/x\n/etc/wisp-release\n";
        assert_eq!(
            image.stale(previous),
            ["/usr/share/old/x", "/usr/share/old", "/usr/bin/gone"],
        );
    }

    #[test]
    fn engine_data_and_wsl_paths_are_never_stale() {
        let image = Image::default();
        let previous = [
            "/var/lib/docker",
            "/var/lib/docker/volumes/v/_data/file",
            "/var/lib/containerd/x",
            "/usr/lib/wsl/lib/libcuda.so",
            "/init",
            "/mnt/c",
            "/tmp/x",
            "/run/x",
            "/proc/1",
            "/etc/wisp-release",
            "/usr/lib/wisp/image-files",
            "/var/lib/dockerish",
            "/",
            "",
            "../etc/passwd",
            "/usr/../etc/shadow",
            "./usr/bin/gone",
        ]
        .join("\n");
        assert_eq!(
            image.stale(&previous),
            ["/var/lib/dockerish", "/usr/bin/gone"],
        );
    }

    #[test]
    fn a_missing_tarball_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_release(&dir.path().join("nope.tar.gz")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
