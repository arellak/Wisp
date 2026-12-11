use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
};

use anyhow::{Context, bail};
use flate2::{Compression, GzBuilder};
use tar::{EntryType, Header};

/// Paths WSL adds to a distro's disk at import or boot. They are not part of the recipe, and
/// an image for another VM backend must not carry them (GH-22).
const WSL_INJECTED: [&str; 2] = ["/init", "/lost+found"];
/// Mount points WSL creates below these at boot (`/mnt/<drive>`, `/mnt/wsl`, `/mnt/wslg`,
/// `/tmp/.X11-unix`). They reflect the build host's drives, so only the directories stay.
const WSL_MOUNT_PARENTS: [&str; 2] = ["/mnt", "/tmp"];
const XATTR_PREFIXES: [&str; 2] = ["SCHILY.xattr.", "LIBARCHIVE.xattr."];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub entries: usize,
    pub dropped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    File { position: u64, size: u64 },
    HardLink(String),
    Symlink(String),
    Dir,
    Device(EntryType, u32, u32),
    Fifo,
}

#[derive(Debug, Clone)]
struct Item {
    mode: u32,
    uid: u64,
    gid: u64,
    kind: Kind,
    xattrs: Vec<(String, Vec<u8>)>,
}

/// Rewrites WSL's export as a byte-reproducible `tar.gz`: WSL-injected paths are dropped,
/// entries are sorted by path, every timestamp is `mtime`, and the gzip header carries no
/// name or time. File contents, modes, owners, links and extended attributes stay.
pub fn normalize(raw_tar: &Path, out: &Path, mtime: u64) -> anyhow::Result<Report> {
    let (items, dropped) = scan(raw_tar)?;
    let file = File::create(out).with_context(|| format!("cannot create {}", out.display()))?;
    let gz = GzBuilder::new()
        .mtime(0)
        .write(BufWriter::new(file), Compression::best());
    let mut source = BufReader::new(
        File::open(raw_tar).with_context(|| format!("cannot open {}", raw_tar.display()))?,
    );
    let gz = write(&items, &mut source, gz, mtime)?;
    let mut writer = gz.finish()?;
    writer.flush()?;
    writer
        .into_inner()
        .map_err(|e| e.into_error())?
        .sync_all()?;
    Ok(Report {
        entries: items.len(),
        dropped,
    })
}

fn scan(raw_tar: &Path) -> anyhow::Result<(BTreeMap<String, Item>, Vec<String>)> {
    let file = File::open(raw_tar).with_context(|| format!("cannot open {}", raw_tar.display()))?;
    let mut archive = tar::Archive::new(BufReader::new(file));
    let mut items = BTreeMap::new();
    let mut dropped = Vec::new();
    for entry in archive.entries_with_seek()? {
        let mut entry = entry?;
        let path = guest_path(&entry.path()?.to_string_lossy());
        if let Some(root) = excluded(&path) {
            if !dropped.contains(&root) {
                dropped.push(root);
            }
            continue;
        }
        let xattrs = match entry.pax_extensions()? {
            Some(extensions) => extensions
                .filter_map(Result::ok)
                .filter_map(|ext| {
                    let key = ext.key().ok()?;
                    XATTR_PREFIXES
                        .iter()
                        .any(|prefix| key.starts_with(prefix))
                        .then(|| (key.to_owned(), ext.value_bytes().to_vec()))
                })
                .collect(),
            None => Vec::new(),
        };
        let header = entry.header();
        let link = || -> anyhow::Result<String> {
            entry
                .link_name()?
                .map(|target| target.to_string_lossy().into_owned())
                .with_context(|| format!("{path} has no link target"))
        };
        let kind = match header.entry_type() {
            EntryType::Regular | EntryType::Continuous => Kind::File {
                position: entry.raw_file_position(),
                size: entry.size(),
            },
            EntryType::Link => Kind::HardLink(guest_path(&link()?)),
            EntryType::Symlink => Kind::Symlink(link()?),
            EntryType::Directory => Kind::Dir,
            kind @ (EntryType::Char | EntryType::Block) => Kind::Device(
                kind,
                header.device_major()?.unwrap_or(0),
                header.device_minor()?.unwrap_or(0),
            ),
            EntryType::Fifo => Kind::Fifo,
            other => bail!("{path} has the unsupported tar entry type {other:?}"),
        };
        items.insert(
            path,
            Item {
                mode: header.mode()? & 0o7777,
                uid: header.uid()?,
                gid: header.gid()?,
                kind,
                xattrs,
            },
        );
    }
    dropped.sort();
    Ok((canonical_links(items)?, dropped))
}

/// Sorting can put a hard link before the file it names. The first path of each group in
/// sorted order carries the data, the others link to it.
fn canonical_links(mut items: BTreeMap<String, Item>) -> anyhow::Result<BTreeMap<String, Item>> {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (path, item) in &items {
        if let Kind::HardLink(target) = &item.kind {
            groups.entry(target.clone()).or_default().push(path.clone());
        }
    }
    for (target, links) in groups {
        let data = items
            .get(&target)
            .filter(|item| matches!(item.kind, Kind::File { .. }))
            .cloned()
            .with_context(|| format!("hard links {links:?} point to {target}, not a file"))?;
        let first = links
            .iter()
            .chain([&target])
            .min()
            .cloned()
            .unwrap_or_else(|| target.clone());
        for path in links.iter().chain([&target]) {
            let item = items
                .get_mut(path)
                .with_context(|| format!("{path} vanished"))?;
            *item = data.clone();
            if *path != first {
                item.kind = Kind::HardLink(first.clone());
                item.xattrs.clear();
            }
        }
    }
    Ok(items)
}

fn write<R: Read + Seek, W: Write>(
    items: &BTreeMap<String, Item>,
    source: &mut R,
    writer: W,
    mtime: u64,
) -> anyhow::Result<W> {
    let mut builder = tar::Builder::new(writer);
    for (path, item) in items {
        let name = archive_name(path);
        if !item.xattrs.is_empty() {
            builder.append_pax_extensions(
                item.xattrs
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_slice())),
            )?;
        }
        let mut header = Header::new_gnu();
        header.set_mode(item.mode);
        header.set_uid(item.uid);
        header.set_gid(item.gid);
        header.set_mtime(mtime);
        header.set_size(0);
        match &item.kind {
            Kind::File { position, size } => {
                header.set_entry_type(EntryType::Regular);
                header.set_size(*size);
                source.seek(SeekFrom::Start(*position))?;
                builder.append_data(&mut header, name, source.by_ref().take(*size))?;
            }
            Kind::HardLink(target) => {
                header.set_entry_type(EntryType::Link);
                builder.append_link(&mut header, name, archive_name(target))?;
            }
            Kind::Symlink(target) => {
                header.set_entry_type(EntryType::Symlink);
                builder.append_link(&mut header, name, target)?;
            }
            Kind::Dir => {
                header.set_entry_type(EntryType::Directory);
                builder.append_data(&mut header, name, std::io::empty())?;
            }
            Kind::Device(kind, major, minor) => {
                header.set_entry_type(*kind);
                header.set_device_major(*major)?;
                header.set_device_minor(*minor)?;
                builder.append_data(&mut header, name, std::io::empty())?;
            }
            Kind::Fifo => {
                header.set_entry_type(EntryType::Fifo);
                builder.append_data(&mut header, name, std::io::empty())?;
            }
        }
    }
    Ok(builder.into_inner()?)
}

fn guest_path(raw: &str) -> String {
    let trimmed = raw.trim_start_matches("./").trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        "/".to_owned()
    } else {
        format!("/{trimmed}")
    }
}

fn archive_name(path: &str) -> &str {
    match path {
        "/" => "./",
        path => path.trim_start_matches('/'),
    }
}

/// The excluded path or subtree `path` belongs to, as reported to the user.
fn excluded(path: &str) -> Option<String> {
    let below = |root: &str| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    if let Some(root) = WSL_INJECTED
        .iter()
        .find(|root| path == **root || below(root))
    {
        return Some((*root).to_owned());
    }
    WSL_MOUNT_PARENTS
        .iter()
        .find(|root| below(root))
        .map(|root| {
            let child = path[root.len() + 1..].split('/').next().unwrap_or_default();
            format!("{root}/{child}")
        })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use flate2::read::GzDecoder;

    use super::*;
    use crate::{distro::manifest::Manifest, download::sha256_file, wsl::random_suffix};

    fn header(entry_type: EntryType, mode: u32) -> Header {
        let mut header = Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_mode(mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_size(0);
        header
    }

    /// A WSL-like export: `link_first` reorders entries, `mtime` changes every timestamp.
    fn export(mtime: u64, link_first: bool) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let add = |builder: &mut tar::Builder<Vec<u8>>, kind, mode, name: &str, data: &[u8]| {
            let mut h = header(kind, mode);
            h.set_mtime(mtime);
            h.set_size(data.len() as u64);
            builder.append_data(&mut h, name, data).unwrap();
        };
        add(&mut builder, EntryType::Directory, 0o755, "./", b"");
        add(
            &mut builder,
            EntryType::Regular,
            0o755,
            "./init",
            b"wsl init",
        );
        add(
            &mut builder,
            EntryType::Directory,
            0o700,
            "./lost+found",
            b"",
        );
        add(&mut builder, EntryType::Directory, 0o755, "./mnt", b"");
        add(&mut builder, EntryType::Directory, 0o755, "./mnt/c", b"");
        add(&mut builder, EntryType::Directory, 0o755, "./mnt/wslg", b"");
        add(
            &mut builder,
            EntryType::Directory,
            0o755,
            "./mnt/wslg/x",
            b"",
        );
        add(&mut builder, EntryType::Directory, 0o1777, "./tmp", b"");
        add(
            &mut builder,
            EntryType::Directory,
            0o1777,
            "./tmp/.X11-unix",
            b"",
        );
        add(&mut builder, EntryType::Directory, 0o755, "./usr", b"");
        let (data, link) = if link_first {
            ("./usr/zz", "./usr/aa")
        } else {
            ("./usr/aa", "./usr/zz")
        };
        builder
            .append_pax_extensions([("SCHILY.xattr.security.capability", &b"\x01\x02"[..])])
            .unwrap();
        add(&mut builder, EntryType::Regular, 0o4755, data, b"binary");
        let mut h = header(EntryType::Link, 0o4755);
        h.set_mtime(mtime);
        builder.append_link(&mut h, link, data).unwrap();
        let mut h = header(EntryType::Symlink, 0o777);
        h.set_mtime(mtime);
        builder.append_link(&mut h, "./usr/sh", "aa").unwrap();
        let long = format!("./usr/{}", "l".repeat(150));
        add(&mut builder, EntryType::Regular, 0o644, &long, b"long");
        builder.into_inner().unwrap()
    }

    fn normalized(raw: &[u8]) -> (Vec<u8>, Report) {
        let dir = std::env::temp_dir().join(format!("wisp-xtask-normalize-{}", random_suffix()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_path = dir.join("raw.tar");
        let out = dir.join("out.tar.gz");
        std::fs::write(&raw_path, raw).unwrap();
        let report = normalize(&raw_path, &out, 1_700_000_000).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(sha256_file(&out).unwrap().len(), 64);
        std::fs::remove_dir_all(&dir).unwrap();
        (bytes, report)
    }

    fn untar(gz: &[u8]) -> Vec<u8> {
        let mut tar = Vec::new();
        GzDecoder::new(gz).read_to_end(&mut tar).unwrap();
        tar
    }

    #[test]
    fn drops_wsl_injected_paths_but_keeps_the_mount_directories() {
        let (gz, report) = normalized(&export(1, false));
        assert_eq!(
            report.dropped,
            [
                "/init",
                "/lost+found",
                "/mnt/c",
                "/mnt/wslg",
                "/tmp/.X11-unix"
            ],
        );
        let text = Manifest::from_tar(Cursor::new(untar(&gz)))
            .unwrap()
            .to_text();
        for kept in [
            "/\td 0755",
            "/mnt\td 0755",
            "/tmp\td 1777",
            "/usr/sh\tl 0777",
        ] {
            assert!(text.contains(kept), "{kept} missing in\n{text}");
        }
        for gone in ["/init", "/lost+found", "/mnt/", "/tmp/"] {
            assert!(
                !text.contains(&format!("{gone}\t")),
                "{gone} kept in\n{text}",
            );
        }
        assert!(!text.contains("/mnt/c"));
        assert_eq!(report.entries, 8);
    }

    #[test]
    fn same_contents_give_identical_bytes() {
        let (one, _) = normalized(&export(1, false));
        let (two, _) = normalized(&export(99, true));
        assert_eq!(one, two);
    }

    #[test]
    fn keeps_contents_links_long_names_and_capabilities() {
        let (gz, _) = normalized(&export(5, true));
        let before = Manifest::from_tar(Cursor::new(export(5, true))).unwrap();
        let after = Manifest::from_tar(Cursor::new(untar(&gz))).unwrap();
        let differences: Vec<String> = before.diff(&after).into_iter().map(|d| d.path).collect();
        assert_eq!(
            differences,
            [
                "/init",
                "/lost+found",
                "/mnt/c",
                "/mnt/wslg",
                "/mnt/wslg/x",
                "/tmp/.X11-unix"
            ],
        );

        let tar = untar(&gz);
        let mut archive = tar::Archive::new(Cursor::new(tar));
        let mut seen = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            assert_eq!(entry.header().mtime().unwrap(), 1_700_000_000, "{path}");
            if path == "usr/aa" {
                assert_eq!(entry.header().entry_type(), EntryType::Regular);
                assert_eq!(entry.header().mode().unwrap(), 0o4755);
                let caps: Vec<(String, Vec<u8>)> = entry
                    .pax_extensions()
                    .unwrap()
                    .unwrap()
                    .map(|e| {
                        let e = e.unwrap();
                        (e.key().unwrap().to_owned(), e.value_bytes().to_vec())
                    })
                    .collect();
                assert_eq!(
                    caps,
                    [("SCHILY.xattr.security.capability".to_owned(), vec![1, 2],)],
                );
            }
            if path == "usr/zz" {
                assert_eq!(entry.header().entry_type(), EntryType::Link);
                assert_eq!(
                    entry.link_name().unwrap().unwrap().to_string_lossy(),
                    "usr/aa",
                );
            }
            seen.push(path);
        }
        let mut sorted = seen.clone();
        sorted.sort();
        assert_eq!(seen, sorted);
    }

    #[test]
    fn classifies_excluded_paths() {
        assert_eq!(excluded("/init"), Some("/init".to_owned()));
        assert_eq!(excluded("/initrd"), None);
        assert_eq!(excluded("/mnt"), None);
        assert_eq!(excluded("/mnt/wsl/a/b"), Some("/mnt/wsl".to_owned()));
        assert_eq!(excluded("/tmp"), None);
        assert_eq!(excluded("/usr/lib/x"), None);
    }
}
