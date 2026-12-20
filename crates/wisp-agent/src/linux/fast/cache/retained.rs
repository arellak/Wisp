//! A checkpoint is a hint, never a prepared image. Its trust boundary is the
//! locked, root-only cache. No path from Docker or a manifest can select an
//! arbitrary directory. Re-read all contents before handing out a new lease.

use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    num::NonZeroU64,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wisp_agent_proto::{daemon::DATA_ROOT, task::TaskRequest};

use super::{Image, MAX_ROOTS, check_ready, remove_tree, valid_id};

const FILE: &str = "images-v1.json";
const STAGING: &str = "images-v1.tmp";
const MAX_MANIFEST: u64 = 1024;
// Bigger trees can still run but will need a fresh export next session.
const MAX_BYTES: u64 = 64 << 20;
const MAX_ENTRIES: usize = 8192;

pub(super) fn supported(base: &Path) -> bool {
    [base, Path::new(DATA_ROOT)].into_iter().all(|path| {
        rustix::fs::statfs(path)
            .is_ok_and(|stat| i128::from(stat.f_type) == i128::from(libc::EXT4_SUPER_MAGIC))
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    images: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    image: String,
    root: String,
    sha256: [u8; 32],
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid saved task image")
}

fn read_only(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn read_manifest(path: &Path) -> io::Result<Vec<Entry>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.len() > MAX_MANIFEST
    {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    read_only(path)?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(invalid());
    }
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if manifest.version != 1 || manifest.images.len() > MAX_ROOTS {
        return Err(invalid());
    }
    for (index, item) in manifest.images.iter().enumerate() {
        let request = TaskRequest::Prepare {
            image: item.image.clone(),
            slots: 1,
        };
        if !valid_id(&item.root)
            || request.validate().is_err()
            || manifest.images[..index]
                .iter()
                .any(|other| other.image == item.image || other.root == item.root)
        {
            return Err(invalid());
        }
    }
    Ok(manifest.images)
}

fn unlink(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) fn load(base: &Path, retain: bool) -> io::Result<VecDeque<Image>> {
    let dir = base.join("images");
    let path = base.join(FILE);
    // Consume the clean shutdown marker before any new work. A crash or
    // incomplete save must not make an older checkpoint eligible again.
    let partial = unlink(&base.join(STAGING))?;
    let entries = if retain && !partial {
        read_manifest(&path).unwrap_or_default()
    } else {
        Vec::new()
    };
    if unlink(&path)? || partial {
        File::open(base)?.sync_all()?;
    }
    let mut images = VecDeque::new();
    for entry in entries {
        let root = dir.join(entry.root);
        if fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir()) {
            images.push_back(Image {
                id: entry.image,
                path: Arc::new(root),
                active: false,
                digest: Some(entry.sha256),
            });
        }
    }
    for item in fs::read_dir(dir)? {
        let item = item?;
        if item.file_name().to_str().is_some_and(valid_id)
            && !images.iter().any(|image| *image.path == item.path())
        {
            if item.file_type()?.is_dir() {
                remove_tree(&item.path())?;
            } else {
                fs::remove_file(item.path())?;
            }
        }
    }
    Ok(images)
}

fn publish(base: &Path, entries: Vec<Entry>) -> io::Result<()> {
    let tmp = base.join(STAGING);
    let bytes = serde_json::to_vec(&Manifest {
        version: 1,
        images: entries,
    })
    .map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return Err(invalid());
    }
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(tmp, base.join(FILE))?;
    File::open(base)?.sync_all()
}

// Called after the last lease and mount worker have gone. All expensive
// hashing happens during import/reactivation, never on the shutdown path.
pub(super) fn finish(base: &Path, images: VecDeque<Image>, save: bool) -> io::Result<()> {
    let mut entries = Vec::new();
    let mut result = Ok(());
    for image in images {
        if save
            && let Some(sha256) = image.digest
            && let Some(root) = image
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|name| valid_id(name))
        {
            entries.push(Entry {
                image: image.id,
                root: root.into(),
                sha256,
            });
        } else {
            result = result.and(remove_tree(&image.path));
        }
    }
    result?;
    if !entries.is_empty() {
        publish(base, entries)?;
    }
    Ok(())
}

struct Tree<'a> {
    hash: Sha256,
    stop: &'a AtomicBool,
    // Only the advisory walk sees this flag. Its observations never
    // participate in the hash that authorizes use of an image.
    read_ahead: Option<&'a AtomicBool>,
    deadline: Instant,
    remaining: usize,
    bytes: u64,
    files: HashSet<u64>,
    buffer: Vec<u8>,
}

impl<'a> Tree<'a> {
    fn new(stop: &'a AtomicBool, deadline: Instant, read_ahead: Option<&'a AtomicBool>) -> Self {
        Self {
            hash: Sha256::new(),
            stop,
            read_ahead,
            deadline,
            remaining: MAX_ENTRIES - 1,
            bytes: MAX_BYTES,
            files: HashSet::new(),
            buffer: if read_ahead.is_some() {
                Vec::new()
            } else {
                vec![0; 64 * 1024]
            },
        }
    }

    fn visit(&mut self, path: &Path, depth: u32) -> io::Result<()> {
        check_ready(self.stop, self.deadline)?;
        if self
            .read_ahead
            .is_some_and(|done| done.load(Ordering::Relaxed))
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if depth > 65 {
            return Err(invalid());
        }
        let meta = fs::symlink_metadata(path)?;
        if (depth == 0 && !meta.is_dir())
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o7000 != 0
            || rustix::fs::llistxattr_query(path)? != 0
        {
            return Err(invalid());
        }
        if self.read_ahead.is_none() {
            // Depth and length-prefixes distinguish names and tree structure.
            // ext4 inodes identify hard links. Exclude atime and the WSL device
            // number, which can both change on a fully intact disk.
            let name = path.file_name().ok_or_else(invalid)?.as_encoded_bytes();
            self.hash.update(depth.to_le_bytes());
            self.hash.update((name.len() as u64).to_le_bytes());
            self.hash.update(name);
            self.hash.update(meta.mode().to_le_bytes());
            self.hash.update(meta.uid().to_le_bytes());
            self.hash.update(meta.gid().to_le_bytes());
            self.hash.update(meta.ino().to_le_bytes());
            self.hash.update(meta.nlink().to_le_bytes());
            self.hash.update(meta.ctime().to_le_bytes());
            self.hash.update(meta.ctime_nsec().to_le_bytes());
        }
        if meta.is_dir() {
            let mut names = fs::read_dir(path)?
                .take(self.remaining + 1)
                .map(|entry| entry.map(|e| e.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            self.remaining = self
                .remaining
                .checked_sub(names.len())
                .ok_or_else(invalid)?;
            names.sort_unstable();
            if self.read_ahead.is_some() {
                names.reverse();
            }
            for name in names {
                self.visit(&path.join(name), depth + 1)?;
            }
        } else if meta.is_symlink() {
            let link = fs::read_link(path)?;
            let target = link.as_os_str().as_encoded_bytes();
            self.bytes = self
                .bytes
                .checked_sub(target.len() as u64)
                .ok_or_else(invalid)?;
            if self.read_ahead.is_none() {
                self.hash.update((target.len() as u64).to_le_bytes());
                self.hash.update(target);
            }
        } else if !meta.is_file() {
            return Err(invalid());
        } else if self.files.insert(meta.ino()) {
            self.bytes = self.bytes.checked_sub(meta.len()).ok_or_else(invalid)?;
            let mut file = read_only(path)?;
            let opened = file.metadata()?;
            if !opened.is_file() || meta.ino() != opened.ino() || meta.dev() != opened.dev() {
                return Err(invalid());
            }
            if self.read_ahead.is_some() {
                // A zero length would mean through EOF. Request only the
                // first MiB of each nonempty file within the tree budget.
                if let Some(len) = NonZeroU64::new(meta.len().min(1 << 20)) {
                    let _ = rustix::fs::fadvise(&file, 0, Some(len), rustix::fs::Advice::WillNeed);
                }
                return Ok(());
            }
            self.hash.update(meta.len().to_le_bytes());
            let mut left = meta.len();
            while left != 0 {
                check_ready(self.stop, self.deadline)?;
                let n = self.buffer.len().min(left as usize);
                file.read_exact(&mut self.buffer[..n])?;
                self.hash.update(&self.buffer[..n]);
                left -= n as u64;
            }
            if file.read(&mut self.buffer[..1])? != 0 {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

pub(super) fn digest(
    path: &Path,
    image: &str,
    stop: &AtomicBool,
    deadline: Instant,
) -> io::Result<[u8; 32]> {
    let mut tree = Tree::new(stop, deadline, None);
    tree.hash.update(b"wisp-fast-root-v1\0");
    tree.hash.update(image.as_bytes());
    tree.visit(path, 0)?;
    if tree.files.is_empty() {
        return Err(invalid());
    }
    Ok(tree.hash.finalize().into())
}

// On a cold disk, overlap the second half of the tree's directory and
// file reads with the first. Keep the v1 hash in canonical order. This
// runs only under the cache writer permit after a fresh Docker inspection.
pub(super) fn verify_digest(
    path: &Path,
    image: &str,
    stop: &AtomicBool,
    deadline: Instant,
) -> io::Result<[u8; 32]> {
    check_ready(stop, deadline)?;
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        // A missing worker or failed hint just leaves the reads synchronous.
        // The scope joins the worker before eviction or lease publication.
        let _worker = thread::Builder::new().spawn_scoped(scope, || {
            let mut reader = Tree::new(stop, deadline, Some(&done));
            let _ = reader.visit(path, 0);
        });
        let result = digest(path, image, stop, deadline);
        done.store(true, Ordering::Relaxed);
        result
    })
}

#[cfg(test)]
mod tests;
