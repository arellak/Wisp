//! Build a disposable Explorer view without extracting untrusted guest files.
use super::{LIMIT, MAX_BYTES, MAX_ENTRIES, component};
use std::{
    fs::File,
    io::{self, Read},
    path::PathBuf,
    sync::{Mutex, PoisonError},
};
use tempfile::TempDir;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

pub struct Snapshot {
    dir: TempDir,
    pub skipped: usize,
}

impl Snapshot {
    pub fn path(&self) -> PathBuf {
        self.dir.path().join("Wisp - read-only snapshot.zip")
    }
}

#[cfg(windows)]
impl Drop for Snapshot {
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "Windows only: clears the read-only attribute so TempDir can delete the file"
    )]
    fn drop(&mut self) {
        let path = self.path();
        if let Ok(metadata) = std::fs::symlink_metadata(&path)
            && metadata.is_file()
        {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(path, permissions);
        }
    }
}

/// The snapshot Explorer shows, kept until the next one replaces it or the app closes.
#[derive(Default)]
pub struct Shown(Mutex<Slot>);

#[derive(Default)]
struct Slot {
    snapshot: Option<Snapshot>,
    released: bool,
}

impl Shown {
    pub fn replace(&self, snapshot: Snapshot) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !slot.released {
            slot.snapshot = Some(snapshot);
        }
    }

    /// Deletes the last snapshot before the app exits; one that arrives later is deleted at
    /// once. A file Explorer still holds open stays behind.
    pub fn release(&self) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        slot.released = true;
        slot.snapshot = None;
    }
}

pub(super) fn build(reader: impl Read) -> io::Result<Snapshot> {
    let mut snapshot = Snapshot {
        dir: tempfile::Builder::new()
            .prefix("Wisp-Explorer-")
            .tempdir()?,
        skipped: 0,
    };
    let mut zip = ZipWriter::new(File::create_new(snapshot.path())?);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut remaining = MAX_BYTES;
    let mut archive = tar::Archive::new(reader);
    for (index, entry) in archive.entries()?.enumerate() {
        if index >= MAX_ENTRIES {
            return Err(io::Error::other(LIMIT));
        }
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let path = entry.path_bytes();
        let Ok(raw) = std::str::from_utf8(&path) else {
            snapshot.skipped += 1;
            continue;
        };
        let name = raw.strip_prefix("./").unwrap_or(raw).trim_end_matches('/');
        if name == "." || name.is_empty() {
            continue;
        }
        if !name.split('/').all(|part| component(part).is_ok())
            || !(kind.is_dir() || kind.is_file())
        {
            snapshot.skipped += 1;
            continue;
        }
        if kind.is_dir() {
            zip.add_directory(format!("{name}/"), options)?;
        } else {
            let size = entry.size();
            remaining = remaining
                .checked_sub(size)
                .ok_or_else(|| io::Error::other(LIMIT))?;
            zip.start_file(name, options)?;
            if io::copy(&mut entry, &mut zip)? != size {
                return Err(io::Error::other("Incomplete file"));
            }
        }
    }
    let file = zip.finish()?;
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(true);
    file.set_permissions(permissions)?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(builder: &mut tar::Builder<Vec<u8>>, path: &str, kind: tar::EntryType, body: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, body).unwrap();
    }

    #[test]
    fn snapshot_keeps_nested_files_and_empty_folders_and_drops_links_and_devices() {
        let mut tar = tar::Builder::new(Vec::new());
        append(&mut tar, "./db/file.txt", tar::EntryType::Regular, b"value");
        append(&mut tar, "empty", tar::EntryType::Directory, b"");
        append(&mut tar, "link", tar::EntryType::Symlink, b"");
        append(&mut tar, "db/CON.txt", tar::EntryType::Regular, b"bad");
        let archive = tar.into_inner().unwrap();
        let snapshot = build(archive.as_slice()).unwrap();
        assert_eq!(snapshot.skipped, 2);
        let path = snapshot.path();
        assert!(path.metadata().unwrap().permissions().readonly());
        let mut zip = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
        assert_eq!(zip.len(), 2);
        assert!(zip.by_name("empty/").unwrap().is_dir());
        let mut body = String::new();
        zip.by_name("db/file.txt")
            .unwrap()
            .read_to_string(&mut body)
            .unwrap();
        assert_eq!(body, "value");
        drop(zip);
        drop(snapshot);
        assert!(!path.exists());
    }

    fn one_file() -> Snapshot {
        let mut tar = tar::Builder::new(Vec::new());
        append(&mut tar, "file.txt", tar::EntryType::Regular, b"value");
        build(tar.into_inner().unwrap().as_slice()).unwrap()
    }

    #[test]
    fn release_deletes_the_shown_snapshot_and_leaves_other_folders() {
        let other = tempfile::Builder::new()
            .prefix("Wisp-Explorer-")
            .tempdir()
            .unwrap();
        let shown = Shown::default();
        let first = one_file();
        let first_path = first.path();
        shown.replace(first);
        let second = one_file();
        let second_path = second.path();
        shown.replace(second);
        assert!(!first_path.exists(), "the next snapshot replaces the last");
        assert!(second_path.exists());

        shown.release();
        assert!(!second_path.exists());
        assert!(!second_path.parent().unwrap().exists());
        assert!(other.path().exists(), "another session's folder stays");

        let late = one_file();
        let late_path = late.path();
        shown.replace(late);
        assert!(
            !late_path.exists(),
            "a snapshot finished after release is not kept",
        );
    }

    #[test]
    fn truncated_archive_is_not_offered_to_explorer() {
        let mut tar = tar::Builder::new(Vec::new());
        append(&mut tar, "file.txt", tar::EntryType::Regular, b"abcdef");
        let bytes = tar.into_inner().unwrap();
        assert!(build(&bytes[..514]).is_err());
    }
}
