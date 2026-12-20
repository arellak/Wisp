//! Link the optional nft frontend to the same musl as /usr/sbin/nft.
//! The supervisor and OCI shim remain fully static.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;

use super::check_fast_nft;
use crate::{
    arch::Arch,
    util::{cargo, run_status, workspace_root},
};

const BIN: &str = "wisp-fast-nft";
const LOADER: &str = "lib/ld-musl-x86_64.so.1";

fn musl(reader: impl Read) -> Result<Vec<u8>> {
    let mut archive = tar::Archive::new(GzDecoder::new(reader));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        if path.strip_prefix(".").unwrap_or(&path) != Path::new(LOADER) {
            continue;
        }
        ensure!(
            entry.header().entry_type().is_file() && entry.size() <= 4 * 1024 * 1024,
            "expected the regular Alpine musl loader",
        );
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        ensure!(bytes.starts_with(b"\x7fELF"), "invalid Alpine musl loader");
        return Ok(bytes);
    }
    bail!("missing {LOADER} in the pinned Alpine rootfs")
}

pub(super) fn build(minirootfs: &Path, cache: &Path) -> Result<PathBuf> {
    // The pinned rootfs is already verified. Read its libc directly, without
    // installing an SDK or unpacking untrusted paths from the tar archive.
    let bytes = musl(fs::File::open(minirootfs)?).context("read target libc")?;
    let link = cache.join("build/fast-nft-link");
    fs::create_dir_all(&link)?;
    fs::write(link.join("libc.so"), bytes)?;
    // libloading requests -ldl. On musl the dynamic loader functions live
    // in the same pinned libc, with no separate runtime library.
    fs::write(link.join("libdl.a"), b"INPUT(-lc)\n")?;
    // rustc requests libgcc_s for a dynamically linked musl target. Resolve
    // the unwind symbols from the static libunwind in its self-contained kit.
    fs::write(link.join("libgcc_s.a"), b"INPUT(-lunwind)\n")?;
    let target = Arch::X64.linux();
    let profile = "release-agent-fast";
    let mut cmd = cargo();
    cmd.env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER", "rust-lld")
        .args([
            "rustc",
            "--locked",
            "--package",
            BIN,
            "--bin",
            BIN,
            "--profile",
            profile,
            "--target",
            target,
            "--jobs",
            "2",
            "--",
            "-C",
            "target-feature=-crt-static",
            "-C",
            "link-self-contained=yes",
            "-C",
            "link-arg=--dynamic-linker=/lib/ld-musl-x86_64.so.1",
            "-L",
        ])
        .arg(&link);
    ensure!(run_status(cmd)?, "cross-building {BIN} for {target} failed");
    let root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"));
    let path = root.join(target).join(profile).join(BIN);
    check_fast_nft(&fs::read(&path)?)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn archive(name: &str, bytes: &[u8]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        tar.append_data(&mut header, name, bytes).unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn only_the_pinned_rootfs_loader_path_can_supply_link_input() {
        let data = b"\x7fELFloader";
        assert_eq!(musl(&archive(LOADER, data)[..]).unwrap(), data);
        assert!(musl(&archive("tmp/libc.so", data)[..]).is_err());
        assert!(musl(&archive(LOADER, b"wrong type")[..]).is_err());
    }
}
