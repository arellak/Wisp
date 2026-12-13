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
    let file = File::open(tarball)?;
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let mut image = Image::default();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let Some(path) = guest_path(&entry.path()?.to_string_lossy()) else {
            continue;
        };
        if path == RELEASE_PATH {
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            image.release_text = Some(text);
        }
        image.files.insert(path);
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
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            return Ok(Release::parse(&text));
        }
    }
    Ok(None)
}

/// Reads `/etc/wisp-release` out of a distro tarball, and checks that the whole tarball reads.
pub fn read_release(tarball: &Path) -> io::Result<Option<Release>> {
    read_image(tarball).map(|image| image.release())
}

#[cfg(test)]
mod tests {
    use flate2::{Compression, write::GzEncoder};

    use super::*;

    fn tarball(dir: &Path, entries: &[(&str, &str)]) -> std::path::PathBuf {
        let path = dir.join("distro.tar.gz");
        let gz = GzEncoder::new(File::create(&path).unwrap(), Compression::fast());
        let mut builder = tar::Builder::new(gz);
        for (name, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, content.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap();
        path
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
