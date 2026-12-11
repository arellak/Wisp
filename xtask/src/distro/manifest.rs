use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

use anyhow::Context;
use flate2::read::GzDecoder;
use tar::EntryType;

use crate::download::sha256_reader;

/// One line per tar entry, sorted by path. Timestamps are left out so two builds from the
/// same inputs produce the same manifest.
#[derive(Debug, PartialEq, Eq)]
pub struct Manifest {
    entries: BTreeMap<String, String>,
}

pub struct Difference {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl Manifest {
    pub fn from_tarball(path: &Path) -> anyhow::Result<Self> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        Self::from_tar(GzDecoder::new(file))
            .with_context(|| format!("cannot read the tar entries of {}", path.display()))
    }

    pub fn from_tar(reader: impl Read) -> anyhow::Result<Self> {
        let mut archive = tar::Archive::new(reader);
        let mut entries = BTreeMap::new();
        let mut contents: BTreeMap<String, (u64, String)> = BTreeMap::new();
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = normalize(&entry.path()?.to_string_lossy());
            let header = entry.header();
            let owner = format!(
                "{:04o} {}:{}",
                header.mode()? & 0o7777,
                header.uid()?,
                header.gid()?,
            );
            let entry_type = header.entry_type();
            let detail = match entry_type {
                EntryType::Regular | EntryType::Continuous => {
                    let (size, digest) = sha256_reader(&mut entry)?;
                    contents.insert(path.clone(), (size, digest.clone()));
                    format!("f {owner} {size} {digest}")
                }
                EntryType::Link => {
                    let target = normalize(&link_name(&entry)?);
                    let (size, digest) = contents
                        .get(&target)
                        .cloned()
                        .with_context(|| format!("hard link {path} points to unknown {target}"))?;
                    format!("f {owner} {size} {digest}")
                }
                EntryType::Symlink => format!("l {owner} -> {}", link_name(&entry)?),
                EntryType::Directory => format!("d {owner}"),
                EntryType::Char | EntryType::Block => format!(
                    "{} {owner} {},{}",
                    if entry_type == EntryType::Char {
                        'c'
                    } else {
                        'b'
                    },
                    entry.header().device_major()?.unwrap_or(0),
                    entry.header().device_minor()?.unwrap_or(0),
                ),
                EntryType::Fifo => format!("p {owner}"),
                other => format!("? {owner} {other:?}"),
            };
            entries.insert(path, detail);
        }
        Ok(Self { entries })
    }

    pub fn parse(text: &str) -> Self {
        let entries = text
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.split_once('\t'))
            .map(|(path, detail)| (path.to_owned(), detail.to_owned()))
            .collect();
        Self { entries }
    }

    pub fn to_text(&self) -> String {
        let mut out = String::from(
            "# path<TAB>type mode uid:gid (size sha256 | -> symlink target | major,minor)\n",
        );
        for (path, detail) in &self.entries {
            out.push_str(path);
            out.push('\t');
            out.push_str(detail);
            out.push('\n');
        }
        out
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn diff(&self, after: &Self) -> Vec<Difference> {
        let mut paths: Vec<&String> = self.entries.keys().chain(after.entries.keys()).collect();
        paths.sort();
        paths.dedup();
        paths
            .into_iter()
            .filter_map(|path| {
                let before = self.entries.get(path);
                let now = after.entries.get(path);
                (before != now).then(|| Difference {
                    path: path.clone(),
                    before: before.cloned(),
                    after: now.cloned(),
                })
            })
            .collect()
    }
}

fn link_name<R: Read>(entry: &tar::Entry<'_, R>) -> anyhow::Result<String> {
    Ok(entry
        .link_name()?
        .map(|target| target.to_string_lossy().into_owned())
        .unwrap_or_default())
}

fn normalize(path: &str) -> String {
    let trimmed = path.trim_start_matches("./").trim_start_matches('/');
    let trimmed = trimmed.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        "/".to_owned()
    } else {
        format!("/{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(entry_type: EntryType, mode: u32, size: u64) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_mode(mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_size(size);
        header
    }

    fn sample(mtime: u64, link_first: bool) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut dir = header(EntryType::Directory, 0o755, 0);
        dir.set_mtime(mtime);
        builder.append_data(&mut dir, "./usr/", &[][..]).unwrap();
        let (first, second) = if link_first {
            ("./usr/b", "./usr/a")
        } else {
            ("./usr/a", "./usr/b")
        };
        let mut file = header(EntryType::Regular, 0o755, 3);
        file.set_mtime(mtime);
        builder.append_data(&mut file, first, &b"abc"[..]).unwrap();
        let mut link = header(EntryType::Link, 0o755, 0);
        builder.append_link(&mut link, second, first).unwrap();
        let mut symlink = header(EntryType::Symlink, 0o777, 0);
        builder.append_link(&mut symlink, "./usr/c", "a").unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn ignores_timestamps_and_hard_link_order() {
        let one = Manifest::from_tar(&sample(1, false)[..]).unwrap();
        let two = Manifest::from_tar(&sample(2, true)[..]).unwrap();
        assert_eq!(one, two);
        assert!(one.diff(&two).is_empty());
    }

    #[test]
    fn records_hashes_and_link_targets() {
        let manifest = Manifest::from_tar(&sample(0, false)[..]).unwrap();
        let text = manifest.to_text();
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(text.contains(&format!("/usr/a\tf 0755 0:0 3 {digest}\n")));
        assert!(text.contains(&format!("/usr/b\tf 0755 0:0 3 {digest}\n")));
        assert!(text.contains("/usr/c\tl 0777 0:0 -> a\n"));
        assert!(text.contains("/usr\td 0755 0:0\n"));
        assert_eq!(Manifest::parse(&text), manifest);
    }

    #[test]
    fn reports_changed_added_and_removed_paths() {
        let before = Manifest::parse("/a\tf 0644 0:0 1 x\n/b\td 0755 0:0\n");
        let after = Manifest::parse("/a\tf 0644 0:0 1 y\n/c\td 0755 0:0\n");
        let paths: Vec<String> = before.diff(&after).into_iter().map(|d| d.path).collect();
        assert_eq!(paths, ["/a", "/b", "/c"]);
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize("./"), "/");
        assert_eq!(normalize("./etc/"), "/etc");
        assert_eq!(normalize("usr/bin/x"), "/usr/bin/x");
    }
}
