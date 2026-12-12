//! Keep the test daemon's real install and reset path, including every reimport.
//! Only the temporary archive gets a launcher, never the distribution artifact.
use std::{fs::File, io::Write, path::Path};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use sha2::{Digest, Sha256};
use tar::{Archive, Builder, Header};

pub(super) fn rootfs() -> Option<Vec<u8>> {
    let path = std::env::var_os("WISP_TEST_OFFLINE_ROOTFS")?;
    let expected = std::env::var("WISP_TEST_OFFLINE_SHA256").unwrap();
    let data = std::fs::read(path).unwrap();
    let actual: String = Sha256::digest(&data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(
        actual,
        expected.to_ascii_lowercase(),
        "rootfs checksum mismatch",
    );
    Some(data)
}

const AGENT: &str = "usr/local/bin/wisp-agent";
const REAL: &str = "usr/local/bin/wisp-agent.real";
const LAUNCH: &[u8] =
    b"#!/bin/sh\nexec /usr/bin/unshare -n /usr/local/bin/wisp-agent.real \"$@\"\n";

pub(super) fn append(out: &mut Builder<impl Write>, path: &str, data: &[u8]) {
    let mut header = Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(data.len() as u64);
    out.append_data(&mut header, path, data).unwrap();
}

pub(super) fn isolate(source: &Path, dest: &Path) {
    let mut archive = Archive::new(GzDecoder::new(File::open(source).unwrap()));
    let file = File::create_new(dest).unwrap();
    let mut out = Builder::new(GzEncoder::new(file, Compression::fast()));
    let mut found = false;
    for item in archive.entries().unwrap().raw(true) {
        let entry = item.unwrap();
        let path = entry.path().unwrap();
        let path = path.strip_prefix(".").unwrap_or(&path);
        assert_ne!(path, Path::new(REAL));
        let mut header = entry.header().clone();
        if path == Path::new(AGENT) {
            assert!(!found && header.entry_type().is_file());
            found = true;
            header.set_path(REAL).unwrap();
            header.set_cksum();
        }
        out.append(&header, entry).unwrap();
    }
    assert!(found, "missing bundled wisp-agent");
    append(&mut out, AGENT, LAUNCH);
    out.into_inner().unwrap().finish().unwrap();
}

#[test]
fn wraps_only_the_test_agent_and_preserves_its_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let src = temp.path().join("original.tar.gz");
    let dst = temp.path().join("isolated.tar.gz");
    let mut build = Builder::new(GzEncoder::new(
        File::create_new(&src).unwrap(),
        Compression::fast(),
    ));
    append(&mut build, "./usr/local/bin/wisp-agent", b"actual agent");
    append(&mut build, "etc/wisp-release", b"release");
    build.into_inner().unwrap().finish().unwrap();
    let original = std::fs::read(&src).unwrap();
    isolate(&src, &dst);
    assert_eq!(std::fs::read(src).unwrap(), original);
    let mut archive = Archive::new(GzDecoder::new(File::open(dst).unwrap()));
    let mut items = archive.entries().unwrap();
    for (name, bytes) in [
        (REAL, &b"actual agent"[..]),
        ("etc/wisp-release", b"release"),
        (AGENT, LAUNCH),
    ] {
        let mut item = items.next().unwrap().unwrap();
        assert_eq!(item.path().unwrap().as_ref(), Path::new(name));
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut item, &mut data).unwrap();
        assert_eq!(data, bytes);
    }
    assert!(items.next().is_none());
}
