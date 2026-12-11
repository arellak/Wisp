//! A checksum manifest of a volume's tar stream: every entry's path, type, mode, owner, size,
//! link target and content hash. Two volumes with the same manifest hold the same data.

use std::{
    fmt::Write as _,
    io::{self, Read},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: u64,
    pub file_bytes: u64,
    /// SHA-256 over the sorted entry lines.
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

/// Reads a tar stream whose entries sit below `root` (as `GET /containers/{id}/archive`
/// names them) and returns its manifest. Modification times are left out: extraction
/// changes them for directories.
pub fn manifest_of<R: Read>(reader: R, root: &str) -> io::Result<Manifest> {
    let mut archive = tar::Archive::new(reader);
    let mut lines = Vec::new();
    let mut file_bytes = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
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
        lines.push(format!(
            "{relative:?} {kind} {mode:o} {uid}:{gid} {size} {link:?} {content}",
        ));
    }
    lines.sort();
    let mut hasher = Sha256::new();
    for line in &lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    Ok(Manifest {
        entries: lines.len() as u64,
        file_bytes,
        digest: hex(&hasher.finalize()),
    })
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

    fn entry(builder: &mut tar::Builder<Vec<u8>>, path: &str, mode: u32, uid: u64, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(if path.ends_with('/') {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        header.set_mode(mode);
        header.set_uid(uid);
        header.set_gid(uid);
        header.set_size(data.len() as u64);
        header.set_mtime(uid);
        builder.append_data(&mut header, path, data).unwrap();
    }

    fn archive(root: &str, entries: &[(&str, u32, u64, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, mode, uid, data) in entries {
            entry(&mut builder, &format!("{root}{path}"), *mode, *uid, data);
        }
        builder.into_inner().unwrap()
    }

    const ENTRIES: [(&str, u32, u64, &[u8]); 3] = [
        ("/", 0o700, 999, b""),
        ("/data.bin", 0o644, 999, b"payload"),
        ("/setuid", 0o4755, 0, b"#!/bin/sh\n"),
    ];

    #[test]
    fn equal_content_gives_equal_manifests_regardless_of_order_and_mtime() {
        let a = manifest_of(archive("wisp-vol", &ENTRIES).as_slice(), "wisp-vol").unwrap();
        let mut reversed = ENTRIES;
        reversed.reverse();
        let b = manifest_of(archive("wisp-vol", &reversed).as_slice(), "wisp-vol").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.entries, 3);
        assert_eq!(a.file_bytes, 7 + 10);
    }

    #[test]
    fn mode_owner_and_content_changes_change_the_digest() {
        let base = manifest_of(archive("wisp-vol", &ENTRIES).as_slice(), "wisp-vol").unwrap();
        for change in [
            ("/setuid", 0o755, 0, b"#!/bin/sh\n".as_slice()),
            ("/setuid", 0o4755, 1, b"#!/bin/sh\n".as_slice()),
            ("/setuid", 0o4755, 0, b"#!/bin/sh \n".as_slice()),
        ] {
            let mut entries = ENTRIES.to_vec();
            entries[2] = change;
            let other = manifest_of(archive("wisp-vol", &entries).as_slice(), "wisp-vol").unwrap();
            assert_ne!(base.digest, other.digest, "{change:?}");
        }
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
            "the parser stops at the end marker, not before"
        );
        drop(tx);
        assert_eq!(parser.await.unwrap().unwrap(), expected);
    }
}
