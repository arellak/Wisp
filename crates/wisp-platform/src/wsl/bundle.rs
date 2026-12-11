use std::{
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
};

use flate2::read::GzDecoder;

use crate::engine::Release;

const RELEASE_PATH: &str = "etc/wisp-release";

/// Reads `/etc/wisp-release` out of a distro tarball, as written by `cargo xtask build-distro`.
pub fn read_release(tarball: &Path) -> io::Result<Option<Release>> {
    let file = File::open(tarball)?;
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        let path = path.to_string_lossy();
        if path.trim_start_matches("./") != RELEASE_PATH {
            continue;
        }
        let mut text = String::new();
        entry.read_to_string(&mut text)?;
        return Ok(Release::parse(&text));
    }
    Ok(None)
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
    }

    #[test]
    fn a_tarball_without_release_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = tarball(dir.path(), &[("etc/hostname", "localhost\n")]);
        assert_eq!(read_release(&path).unwrap(), None);
    }

    #[test]
    fn a_missing_tarball_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_release(&dir.path().join("nope.tar.gz")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
