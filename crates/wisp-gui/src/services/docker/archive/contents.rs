//! One pass over the mounted root. A selection only indexes this in-memory view,
//! so navigation cannot make Docker resolve a link or read a path elsewhere.
use std::{
    collections::BTreeMap,
    io::{self, Read},
    time::Duration,
};

use super::{MOUNT_DIR, VolumeArchive};
use crate::services::docker::files::archive_reader;

const SCAN_BYTES: u64 = 128 << 20;
const MAX_ENTRIES: usize = 4096;
const MAX_PATH_BYTES: usize = 1 << 20;
const PREVIEW_SIZE: u64 = 8 << 10;
const PREVIEW_BUDGET: u64 = 512 << 10;

impl VolumeArchive {
    pub async fn contents(&self, volume: &str) -> io::Result<Contents> {
        let before = self
            .docker
            .inspect_volume(volume)
            .await
            .map_err(io::Error::other)?;
        let helper = self
            .verified_helper(volume, &before, true)
            .await
            .map_err(io::Error::other)?;
        let id = helper.container.clone();
        let docker = self.docker.clone();
        let result = tokio::task::spawn_blocking(move || {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            let reader = archive_reader(&docker, &id, format!("{MOUNT_DIR}/."), Some(deadline));
            read(reader, SCAN_BYTES)
        })
        .await;
        self.release(helper).await;
        result?
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File(u64),
    Link,
    Other,
}

#[derive(Debug)]
pub struct Entry {
    pub parent: usize,
    pub name: String,
    pub kind: Kind,
    pub mode: Option<u32>,
    pub children: BTreeMap<String, usize>,
    pub preview: Option<String>,
}

impl Entry {
    fn folder(name: &str, parent: usize) -> Self {
        Self {
            name: name.into(),
            parent,
            kind: Kind::Folder,
            mode: None,
            children: BTreeMap::new(),
            preview: None,
        }
    }
}

#[derive(Debug)]
pub struct Contents {
    pub entries: Vec<Entry>,
    pub partial: bool,
    pub skipped: usize,
}

impl Contents {
    pub fn path(&self, mut index: usize) -> String {
        let mut parts = Vec::new();
        while index != 0 {
            let node = &self.entries[index];
            parts.push(node.name.as_str());
            index = node.parent;
        }
        parts.reverse();
        format!("/{}", parts.join("/"))
    }

    fn insert(&mut self, path: &str, kind: Kind, mode: u32) -> Option<&mut Entry> {
        let mut parent = 0;
        for part in path.split('/') {
            let node = &self.entries[parent];
            if node.kind != Kind::Folder {
                self.skipped += 1;
                return None;
            }
            if let Some(&next) = node.children.get(part) {
                parent = next;
            } else {
                if self.entries.len() > MAX_ENTRIES {
                    self.partial = true;
                    return None;
                }
                let index = self.entries.len();
                self.entries.push(Entry::folder(part, parent));
                self.entries[parent].children.insert(part.to_owned(), index);
                parent = index;
            }
        }
        let node = &mut self.entries[parent];
        if node.mode.is_some() || (!node.children.is_empty() && kind != Kind::Folder) {
            self.skipped += 1;
            return None;
        }
        node.mode = Some(mode);
        node.kind = kind;
        Some(node)
    }
}

fn read(reader: impl Read, limit: u64) -> io::Result<Contents> {
    let mut view = Contents {
        entries: vec![Entry::folder("", 0)],
        partial: false,
        skipped: 0,
    };
    let mut stream = reader.take(limit);
    let result = scan(&mut stream, &mut view, limit);
    if stream.limit() == 0 {
        view.partial = true;
    } else {
        result?;
    }
    Ok(view)
}

fn scan(reader: impl Read, view: &mut Contents, limit: u64) -> io::Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut paths = MAX_PATH_BYTES;
    let mut previews = PREVIEW_BUDGET;
    for (count, item) in archive.entries()?.enumerate() {
        let mut item = item?;
        let bytes = item.path_bytes();
        if count >= MAX_ENTRIES || bytes.len() > paths {
            view.partial = true;
            break;
        }
        paths -= bytes.len();
        let Ok(name) = std::str::from_utf8(&bytes) else {
            view.skipped += 1;
            continue;
        };
        let path = name
            .strip_prefix("./")
            .unwrap_or(name)
            .trim_end_matches('/');
        if path == "." || path.is_empty() {
            continue;
        }
        if path.len() > 4096
            || path.contains('\\')
            || path.chars().any(char::is_control)
            || path.split('/').count() > 128
            || path.split('/').any(|p| matches!(p, "." | ".." | ""))
        {
            view.skipped += 1;
            continue;
        }
        let ty = item.header().entry_type();
        let size = item.size();
        let kind = if ty.is_dir() {
            Kind::Folder
        } else if ty.is_file() {
            Kind::File(size)
        } else if ty.is_symlink() || ty.is_hard_link() {
            Kind::Link
        } else {
            Kind::Other
        };
        if let Some(node) = view.insert(path, kind, item.header().mode()? & 0o7777)
            && ty.is_file()
            && size <= PREVIEW_SIZE
            && size <= previews
        {
            let mut data = vec![0; size as usize];
            item.read_exact(&mut data)?;
            if let Ok(text) = String::from_utf8(data)
                && !text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            {
                previews -= size;
                node.preview = Some(text);
            }
        }
        if view.partial || size >= limit {
            view.partial = true;
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tar::EntryType;

    fn tar(entries: &[(&str, EntryType, &[u8])]) -> Vec<u8> {
        let mut archive = tar::Builder::new(Vec::new());
        for &(name, kind, bytes) in entries {
            let mut header = tar::Header::new_gnu();
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(kind);
            header.set_size(bytes.len() as u64);
            header.set_mode(0o640);
            header.set_cksum();
            archive.append(&header, bytes).unwrap();
        }
        archive.into_inner().unwrap()
    }

    #[test]
    fn browses_in_memory_including_implicit_parents_and_empty_directories() {
        let bytes = tar(&[
            ("./db/file", EntryType::Regular, b"hello\n"),
            ("db/", EntryType::Directory, b""),
            ("empty/", EntryType::Directory, b""),
            ("binary", EntryType::Regular, b"ab\0"),
        ]);
        let view = read(&bytes[..], SCAN_BYTES).unwrap();
        assert!(!view.partial);
        assert_eq!(view.skipped, 0);
        let root = &view.entries[0];
        let db = root.children["db"];
        assert_eq!(view.entries[db].mode, Some(0o640));
        let file = view.entries[db].children["file"];
        assert_eq!(view.entries[file].parent, db);
        assert_eq!(view.path(file), "/db/file");
        assert_eq!(view.entries[file].kind, Kind::File(6));
        assert_eq!(view.entries[file].preview.as_deref(), Some("hello\n"));
        assert!(view.entries[root.children["empty"]].children.is_empty());
        assert!(view.entries[root.children["binary"]].preview.is_none());
    }

    #[test]
    fn skips_invalid_names_and_never_treats_links_or_devices_as_folders() {
        let bytes = tar(&[
            ("../bad", EntryType::Regular, b"x"),
            ("/bad", EntryType::Regular, b"x"),
            ("bad/./file", EntryType::Regular, b"x"),
            ("link", EntryType::Symlink, b""),
            ("link/child", EntryType::Regular, b"x"),
            ("pipe", EntryType::Fifo, b""),
            ("pipe/child", EntryType::Regular, b"x"),
            ("link", EntryType::Directory, b""),
        ]);
        let view = read(&bytes[..], SCAN_BYTES).unwrap();
        assert_eq!(view.skipped, 6);
        assert_eq!(view.entries.len(), 3);
        assert_eq!(view.entries[1].kind, Kind::Link);
        assert_eq!(view.entries[2].kind, Kind::Other);
        assert!(view.entries[1].children.is_empty());
        assert!(view.entries[2].children.is_empty());
    }

    #[test]
    fn labels_a_bounded_scan_but_rejects_a_broken_stream() {
        let bytes = tar(&[
            ("a", EntryType::Regular, b"abc"),
            ("b", EntryType::Regular, b"xyz"),
        ]);
        let view = read(&bytes[..], 1024).unwrap();
        assert!(view.partial);
        assert_eq!(view.entries.len(), 2);
        assert!(read(&bytes[..513], SCAN_BYTES).is_err());
        let view = read(&tar(&[])[..], SCAN_BYTES).unwrap();
        assert_eq!(view.entries.len(), 1);
        assert!(!view.partial);
    }

    #[test]
    fn bounds_both_individual_and_total_text_previews() {
        let data = vec![b'a'; PREVIEW_SIZE as usize + 1];
        let mut entries = vec![("big", EntryType::Regular, data.as_slice())];
        let names: Vec<_> = (0..=PREVIEW_BUDGET / PREVIEW_SIZE)
            .map(|i| i.to_string())
            .collect();
        for name in &names {
            entries.push((name, EntryType::Regular, &data[1..]));
        }
        let view = read(&tar(&entries)[..], SCAN_BYTES).unwrap();
        assert!(view.entries[1].preview.is_none());
        assert!(view.entries[2].preview.is_some());
        assert!(view.entries.last().unwrap().preview.is_none());
        assert!(!view.partial);
    }
}
