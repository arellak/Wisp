//! A checksum manifest of a volume's tar stream: every entry's path, type, mode, owner, size,
//! link target, device numbers, extended attributes (`security.capability` among them) and
//! content hash. Two volumes with the same manifest hold the same data.
//!
//! Entry hashes are added up as 256-bit numbers, so the digest does not depend on the order
//! of the entries and memory stays constant however many files a volume holds.

use std::{
    fmt::Write as _,
    io::{self, Read},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const XATTR_PREFIX: &str = "SCHILY.xattr.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: u64,
    pub file_bytes: u64,
    /// SHA-256 over the sum of the entry hashes and the counts.
    pub digest: String,
}

impl std::fmt::Display for Manifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} entries, {} bytes, sha256:{}",
            self.entries,
            self.file_bytes,
            self.digest.get(..16).unwrap_or(&self.digest),
        )
    }
}

/// A multiset hash: the wrapping sum of SHA-256 values, as one 256-bit number.
#[derive(Debug, Default)]
struct EntrySum([u64; 4]);

impl EntrySum {
    fn add(&mut self, hash: &[u8]) {
        let mut carry = 0u128;
        for (limb, chunk) in self.0.iter_mut().zip(hash.rchunks(8)) {
            let mut bytes = [0u8; 8];
            bytes[8 - chunk.len()..].copy_from_slice(chunk);
            let total = u128::from(*limb) + u128::from(u64::from_be_bytes(bytes)) + carry;
            *limb = total as u64;
            carry = total >> 64;
        }
    }

    fn to_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (chunk, limb) in out.rchunks_mut(8).zip(self.0) {
            chunk.copy_from_slice(&limb.to_be_bytes());
        }
        out
    }
}

/// Reads a tar stream whose entries sit below `root` (as `GET /containers/{id}/archive`
/// names them) and returns its manifest. Modification times are left out: extraction
/// changes them for directories.
pub fn manifest_of<R: Read>(reader: R, root: &str) -> io::Result<Manifest> {
    let mut archive = tar::Archive::new(reader);
    let mut sum = EntrySum::default();
    let mut entries = 0u64;
    let mut file_bytes = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let xattrs = xattrs(&mut entry)?;
        let header = entry.header();
        let kind = header.entry_type();
        let path = entry.path()?.to_string_lossy().replace('\\', "/");
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .trim_matches('/')
            .to_owned();
        let mode = header.mode()? & 0o7777;
        let uid = header.uid()?;
        let gid = header.gid()?;
        let device = if kind.is_character_special() || kind.is_block_special() {
            format!(
                "{}:{}",
                header.device_major()?.unwrap_or(0),
                header.device_minor()?.unwrap_or(0),
            )
        } else {
            String::new()
        };
        let link = entry
            .link_name()?
            .map(|link| link.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = entry.size();
        let content = if kind.is_file() {
            file_bytes += size;
            let mut hasher = Sha256::new();
            io::copy(&mut entry, &mut HashWriter(&mut hasher))?;
            hex(&hasher.finalize())
        } else {
            String::new()
        };
        let kind = kind_name(kind);
        let line = format!(
            "{relative:?} {kind} {mode:o} {uid}:{gid} {size} {link:?} {device} {xattrs} {content}",
        );
        sum.add(&Sha256::digest(line.as_bytes()));
        entries += 1;
    }
    let mut hasher = Sha256::new();
    hasher.update(sum.to_bytes());
    hasher.update(entries.to_be_bytes());
    hasher.update(file_bytes.to_be_bytes());
    Ok(Manifest {
        entries,
        file_bytes,
        digest: hex(&hasher.finalize()),
    })
}

/// The entry's extended attributes from its PAX records, sorted, with hex values.
fn xattrs<R: Read>(entry: &mut tar::Entry<'_, R>) -> io::Result<String> {
    let Some(extensions) = entry.pax_extensions()? else {
        return Ok(String::new());
    };
    let mut found = Vec::new();
    for extension in extensions {
        let extension = extension?;
        let key = extension
            .key()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if let Some(name) = key.strip_prefix(XATTR_PREFIX) {
            found.push(format!("{name}={}", hex(extension.value_bytes())));
        }
    }
    found.sort();
    Ok(found.join(","))
}

fn kind_name(kind: tar::EntryType) -> &'static str {
    match kind {
        tar::EntryType::Regular | tar::EntryType::Continuous => "file",
        tar::EntryType::Directory => "dir",
        tar::EntryType::Symlink => "symlink",
        tar::EntryType::Link => "hardlink",
        tar::EntryType::Char => "char",
        tar::EntryType::Block => "block",
        tar::EntryType::Fifo => "fifo",
        _ => "other",
    }
}

struct HashWriter<'a>(&'a mut Sha256);

impl io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Feeds chunks from an async stream to a blocking reader such as [`manifest_of`].
pub struct ChunkReader {
    chunks: tokio::sync::mpsc::Receiver<bytes::Bytes>,
    current: bytes::Bytes,
}

impl ChunkReader {
    pub fn new(chunks: tokio::sync::mpsc::Receiver<bytes::Bytes>) -> Self {
        Self {
            chunks,
            current: bytes::Bytes::new(),
        }
    }
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.chunks.blocking_recv() {
                Some(chunk) => self.current = chunk,
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current.split_to(n));
        Ok(n)
    }
}

impl Drop for ChunkReader {
    fn drop(&mut self) {
        self.chunks.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    struct Spec {
        path: &'static str,
        mode: u32,
        uid: u64,
        data: &'static [u8],
        capability: Option<&'static [u8]>,
        device: Option<(u32, u32)>,
    }

    const fn file(path: &'static str, mode: u32, uid: u64, data: &'static [u8]) -> Spec {
        Spec {
            path,
            mode,
            uid,
            data,
            capability: None,
            device: None,
        }
    }

    fn archive(root: &str, specs: &[Spec]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for spec in specs {
            if let Some(capability) = spec.capability {
                builder
                    .append_pax_extensions([("SCHILY.xattr.security.capability", capability)])
                    .unwrap();
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(match (spec.path.ends_with('/'), spec.device) {
                (true, _) => tar::EntryType::Directory,
                (false, Some(_)) => tar::EntryType::Char,
                (false, None) => tar::EntryType::Regular,
            });
            if let Some((major, minor)) = spec.device {
                header.set_device_major(major).unwrap();
                header.set_device_minor(minor).unwrap();
            }
            header.set_mode(spec.mode);
            header.set_uid(spec.uid);
            header.set_gid(spec.uid);
            header.set_size(spec.data.len() as u64);
            header.set_mtime(spec.uid);
            builder
                .append_data(&mut header, format!("{root}{}", spec.path), spec.data)
                .unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn manifest(specs: &[Spec]) -> Manifest {
        manifest_of(archive("wisp-vol", specs).as_slice(), "wisp-vol").unwrap()
    }

    const ENTRIES: [Spec; 4] = [
        file("/", 0o700, 999, b""),
        file("/data.bin", 0o644, 999, b"payload"),
        file("/setuid", 0o4755, 0, b"#!/bin/sh\n"),
        Spec {
            capability: Some(b"\x01\x00\x00\x02\x00\x04\x00\x00"),
            ..file("/ping", 0o755, 0, b"ELF")
        },
    ];

    #[test]
    fn equal_content_gives_equal_manifests_regardless_of_order_and_mtime() {
        let a = manifest(&ENTRIES);
        let mut reversed = ENTRIES;
        reversed.reverse();
        assert_eq!(a, manifest(&reversed));
        assert_eq!(a.entries, 4);
        assert_eq!(a.file_bytes, 7 + 10 + 3);
    }

    #[test]
    fn mode_owner_content_capability_and_device_changes_change_the_digest() {
        let base = manifest(&ENTRIES);
        let changes = [
            (2, file("/setuid", 0o755, 0, b"#!/bin/sh\n")),
            (2, file("/setuid", 0o4755, 1, b"#!/bin/sh\n")),
            (2, file("/setuid", 0o4755, 0, b"#!/bin/sh \n")),
            (3, file("/ping", 0o755, 0, b"ELF")),
            (
                3,
                Spec {
                    capability: Some(b"\x01\x00\x00\x02\x00\x20\x00\x00"),
                    ..ENTRIES[3]
                },
            ),
        ];
        for (index, change) in changes {
            let mut entries = ENTRIES;
            entries[index] = change;
            assert_ne!(base.digest, manifest(&entries).digest, "{change:?}");
        }
        let null = Spec {
            device: Some((1, 3)),
            ..file("/null", 0o666, 0, b"")
        };
        let zero = Spec {
            device: Some((1, 5)),
            ..null
        };
        assert_ne!(manifest(&[null]).digest, manifest(&[zero]).digest);
    }

    #[test]
    fn the_sum_carries_across_limbs() {
        let mut sum = EntrySum::default();
        sum.add(&[0xff; 32]);
        sum.add(&[
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 1,
        ]);
        assert_eq!(sum.to_bytes(), [0; 32]);
        sum.add(&[0xff; 32]);
        sum.add(&[0xff; 32]);
        let mut expected = [0xff; 32];
        expected[31] = 0xfe;
        assert_eq!(sum.to_bytes(), expected);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_chunk_reader_feeds_a_blocking_parser() {
        let tar = archive("wisp-vol", &ENTRIES);
        let expected = manifest_of(tar.as_slice(), "wisp-vol").unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let parser =
            tokio::task::spawn_blocking(move || manifest_of(ChunkReader::new(rx), "wisp-vol"));
        let mut sent = 0;
        for chunk in tar.chunks(100) {
            if tx.send(bytes::Bytes::copy_from_slice(chunk)).await.is_err() {
                break;
            }
            sent += chunk.len();
        }
        assert!(
            sent > tar.len() / 2,
            "the parser stops at the end marker, not before",
        );
        drop(tx);
        assert_eq!(parser.await.unwrap().unwrap(), expected);
    }
}
