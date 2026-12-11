use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, bail};
use sha2::{Digest, Sha256};

use super::versions::Artifact;
use crate::util::run_status;

/// Downloads `artifact` into `dir` unless a copy with the pinned hash is already there.
pub fn fetch(artifact: &Artifact, dir: &Path) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let dest = dir.join(artifact.file_name());
    if dest.is_file() {
        if sha256_file(&dest)? == artifact.sha256 {
            println!("    cached {}", dest.display());
            return Ok(dest);
        }
        println!(
            "    {} has the wrong hash, downloading again",
            dest.display()
        );
    }

    let partial = dir.join(format!("{}.part", artifact.file_name()));
    println!("    downloading {}", artifact.url);
    let mut curl = Command::new("curl");
    curl.args([
        "--fail",
        "--location",
        "--proto",
        "=https",
        "--retry",
        "3",
        "--progress-bar",
        "--output",
    ])
    .arg(&partial)
    .arg(&artifact.url);
    if !run_status(curl).context("curl is needed to download the distro inputs")? {
        bail!("download of {} failed", artifact.url);
    }

    let actual = sha256_file(&partial)?;
    if actual != artifact.sha256 {
        std::fs::remove_file(&partial).ok();
        bail!(
            "sha256 mismatch for {}: distro/versions.toml pins {}, the download is {actual}",
            artifact.url,
            artifact.sha256,
        );
    }
    std::fs::rename(&partial, &dest)
        .with_context(|| format!("cannot move the download to {}", dest.display()))?;
    Ok(dest)
}

pub fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let (_, digest) =
        sha256_reader(file).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(digest)
}

/// Returns the number of bytes read and their SHA256 as lowercase hex.
pub fn sha256_reader(mut reader: impl Read) -> io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 1 << 16];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex(&hasher.finalize())))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_known_input() {
        let (len, digest) = sha256_reader(&b"abc"[..]).unwrap();
        assert_eq!(len, 3);
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
    }
}
