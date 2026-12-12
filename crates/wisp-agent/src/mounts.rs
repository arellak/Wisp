//! File events for bind mounts from Windows drives (GH-74).
//!
//! WSL's drive mounts (9P, no metadata cache) drop a directory's dentry as soon as nothing uses
//! it, and the next lookup builds a new inode. An inotify watch then sits on an inode that no
//! later lookup reaches, so it misses even changes made inside the VM. Holding every directory
//! under a bind source open keeps one dentry and inode per directory, so a watch set up later
//! and the agent's own touch meet on the same inode. A touch is a `chmod` to the current mode:
//! it raises `IN_ATTRIB` (which libuv, and so chokidar, vite and webpack, report as a change)
//! without changing the file's content or times.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
};

use wisp_agent_proto::{FileEventsReport, MountsReport};

/// Directories held open across all sources; each costs a dentry, an inode and a 9P fid.
pub const MAX_PINNED: usize = 20_000;
/// Watchers ignore these by default, and they hold most of a project's directories.
pub const SKIPPED_DIRS: &[&str] = &["node_modules", ".git"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touched {
    File,
    Dir,
    /// Symlinks and special files are left alone.
    Skipped,
}

pub trait PinFs {
    type Handle;

    /// Opens a directory without following symlinks anywhere in the path.
    fn pin(&self, dir: &str) -> io::Result<Self::Handle>;

    /// The names of the subdirectories of `dir`, symlinks excluded.
    fn subdirs(&self, dir: &str) -> io::Result<Vec<String>>;

    /// Sets the mode of `path` to its current mode, without following symlinks.
    fn touch(&self, path: &str) -> io::Result<Touched>;
}

/// An absolute path without `.`, `..`, empty components or NUL, and not `/` itself.
pub fn is_clean_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .split('/')
                .all(|c| !matches!(c, "" | "." | "..") && !c.contains('\0'))
    })
}

fn is_under(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn is_skipped(path: &str, source: &str) -> bool {
    path[source.len()..]
        .split('/')
        .any(|c| SKIPPED_DIRS.contains(&c))
}

pub struct Pins<F: PinFs> {
    fs: F,
    sources: BTreeSet<String>,
    dirs: BTreeMap<String, F::Handle>,
    truncated: bool,
}

impl<F: PinFs> Pins<F> {
    pub fn new(fs: F) -> Self {
        Self {
            fs,
            sources: BTreeSet::new(),
            dirs: BTreeMap::new(),
            truncated: false,
        }
    }

    pub fn pinned(&self) -> usize {
        self.dirs.len()
    }

    /// Replaces the watched sources: pins every directory under a new source and releases the
    /// ones no remaining source covers.
    pub fn watch(&mut self, sources: Vec<String>) -> MountsReport {
        let sources: BTreeSet<String> = sources.into_iter().filter(|s| is_clean_path(s)).collect();
        let added: Vec<String> = sources.difference(&self.sources).cloned().collect();
        self.sources = sources;
        let sources = &self.sources;
        self.dirs.retain(|dir, _| {
            sources
                .iter()
                .any(|s| is_under(dir, s) && !is_skipped(dir, s))
        });
        if self.dirs.is_empty() {
            self.truncated = false;
        }
        for source in added {
            self.pin_tree(&source);
        }
        MountsReport {
            pinned: u32::try_from(self.dirs.len()).unwrap_or(u32::MAX),
            truncated: self.truncated,
        }
    }

    /// Pins new directories among `paths` first, so a watcher that rescans a parent after its
    /// event finds them pinned, then touches every path that still exists.
    pub fn changed(&mut self, paths: Vec<String>) -> FileEventsReport {
        let mut report = FileEventsReport::default();
        let mut valid = Vec::with_capacity(paths.len());
        for path in paths {
            match self.source_of(&path) {
                Some(source) if !is_skipped(&path, &source) => valid.push(path),
                _ => report.skipped += 1,
            }
        }
        let before = self.dirs.len();
        for path in &valid {
            if !self.dirs.contains_key(path) {
                self.pin_tree(path);
            }
        }
        report.pinned = u32::try_from(self.dirs.len().saturating_sub(before)).unwrap_or(u32::MAX);
        for path in &valid {
            match self.fs.touch(path) {
                Ok(Touched::File | Touched::Dir) => report.touched += 1,
                Ok(Touched::Skipped) => report.skipped += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    report.skipped += 1;
                    self.release(path);
                }
                Err(_) => report.failed += 1,
            }
        }
        report
    }

    fn source_of(&self, path: &str) -> Option<String> {
        if !is_clean_path(path) {
            return None;
        }
        self.sources
            .iter()
            .filter(|s| is_under(path, s))
            .max_by_key(|s| s.len())
            .cloned()
    }

    /// A directory that is gone takes its subdirectories' pins with it.
    fn release(&mut self, path: &str) {
        self.dirs.retain(|dir, _| !is_under(dir, path));
    }

    fn pin_tree(&mut self, root: &str) {
        let mut queue = VecDeque::from([root.to_owned()]);
        while let Some(dir) = queue.pop_front() {
            if !self.dirs.contains_key(&dir) {
                if self.dirs.len() >= MAX_PINNED {
                    self.truncated = true;
                    return;
                }
                match self.fs.pin(&dir) {
                    Ok(handle) => {
                        self.dirs.insert(dir.clone(), handle);
                    }
                    Err(_) => continue,
                }
            }
            let Ok(names) = self.fs.subdirs(&dir) else {
                continue;
            };
            for name in names {
                if !SKIPPED_DIRS.contains(&name.as_str()) && !name.contains('/') {
                    queue.push_back(format!("{dir}/{name}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::{BTreeMap, BTreeSet},
    };

    use super::*;

    #[derive(Default)]
    struct FakeFs {
        dirs: RefCell<BTreeSet<String>>,
        files: RefCell<BTreeSet<String>>,
        touched: RefCell<Vec<String>>,
        pins: RefCell<Vec<String>>,
    }

    impl FakeFs {
        fn with(dirs: &[&str], files: &[&str]) -> Self {
            let fs = Self::default();
            fs.dirs
                .borrow_mut()
                .extend(dirs.iter().map(|d| (*d).to_owned()));
            fs.files
                .borrow_mut()
                .extend(files.iter().map(|f| (*f).to_owned()));
            fs
        }
    }

    impl PinFs for &FakeFs {
        type Handle = ();

        fn pin(&self, dir: &str) -> io::Result<()> {
            if self.dirs.borrow().contains(dir) {
                self.pins.borrow_mut().push(dir.to_owned());
                Ok(())
            } else if self.files.borrow().contains(dir) {
                Err(io::Error::other("not a directory"))
            } else {
                Err(io::ErrorKind::NotFound.into())
            }
        }

        fn subdirs(&self, dir: &str) -> io::Result<Vec<String>> {
            let prefix = format!("{dir}/");
            Ok(self
                .dirs
                .borrow()
                .range(prefix.clone()..)
                .take_while(|d| d.starts_with(&prefix))
                .filter_map(|d| d.strip_prefix(&prefix))
                .filter(|rest| !rest.contains('/'))
                .map(str::to_owned)
                .collect())
        }

        fn touch(&self, path: &str) -> io::Result<Touched> {
            let kind = if self.dirs.borrow().contains(path) {
                Touched::Dir
            } else if self.files.borrow().contains(path) {
                Touched::File
            } else {
                return Err(io::ErrorKind::NotFound.into());
            };
            self.touched.borrow_mut().push(path.to_owned());
            Ok(kind)
        }
    }

    fn pinned(pins: &Pins<&FakeFs>) -> Vec<String> {
        pins.dirs.keys().cloned().collect()
    }

    #[test]
    fn clean_paths_only() {
        for good in ["/mnt/c/app", "/mnt/c/a b/ü"] {
            assert!(is_clean_path(good), "{good}");
        }
        for bad in [
            "",
            "/",
            "mnt/c",
            "/mnt//c",
            "/mnt/c/",
            "/mnt/./c",
            "/mnt/../etc",
            "/mnt/c\0",
        ] {
            assert!(!is_clean_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn pins_every_directory_except_dependencies_and_releases_with_the_source() {
        let fs = FakeFs::with(
            &[
                "/mnt/c/app",
                "/mnt/c/app/src",
                "/mnt/c/app/src/lib",
                "/mnt/c/app/node_modules",
                "/mnt/c/app/node_modules/vite",
                "/mnt/c/app/.git",
                "/mnt/c/other",
            ],
            &["/mnt/c/app/index.js"],
        );
        let mut pins = Pins::new(&fs);
        let report = pins.watch(vec!["/mnt/c/app".to_owned(), "/mnt/../etc".to_owned()]);
        assert_eq!(report.pinned, 3);
        assert!(!report.truncated);
        assert_eq!(
            pinned(&pins),
            ["/mnt/c/app", "/mnt/c/app/src", "/mnt/c/app/src/lib"],
        );
        pins.watch(vec!["/mnt/c/app".to_owned()]);
        assert_eq!(
            fs.pins.borrow().len(),
            3,
            "an unchanged source is not walked again",
        );
        assert_eq!(pins.watch(Vec::new()).pinned, 0);
    }

    #[test]
    fn pins_new_directories_before_touching_and_skips_foreign_paths() {
        let fs = FakeFs::with(&["/mnt/c/app"], &["/mnt/c/app/a.js"]);
        let mut pins = Pins::new(&fs);
        pins.watch(vec!["/mnt/c/app".to_owned()]);
        fs.dirs.borrow_mut().insert("/mnt/c/app/new".to_owned());
        fs.dirs
            .borrow_mut()
            .insert("/mnt/c/app/new/deep".to_owned());
        let report = pins.changed(vec![
            "/mnt/c/app".to_owned(),
            "/mnt/c/app/new".to_owned(),
            "/mnt/c/app/a.js".to_owned(),
            "/mnt/c/app/gone.js".to_owned(),
            "/mnt/c/app/node_modules/x.js".to_owned(),
            "/etc/shadow".to_owned(),
            "/mnt/c/app/../../../etc/shadow".to_owned(),
        ]);
        assert_eq!(
            report,
            FileEventsReport {
                touched: 3,
                skipped: 4,
                failed: 0,
                pinned: 2,
            },
        );
        assert_eq!(
            *fs.touched.borrow(),
            ["/mnt/c/app", "/mnt/c/app/new", "/mnt/c/app/a.js"],
        );
        let order = fs.pins.borrow();
        assert_eq!(
            order[order.len() - 2..],
            ["/mnt/c/app/new", "/mnt/c/app/new/deep"],
        );
    }

    #[test]
    fn a_removed_directory_releases_its_subtree() {
        let fs = FakeFs::with(&["/mnt/c/app", "/mnt/c/app/a", "/mnt/c/app/a/b"], &[]);
        let mut pins = Pins::new(&fs);
        pins.watch(vec!["/mnt/c/app".to_owned()]);
        fs.dirs
            .borrow_mut()
            .retain(|d| !d.starts_with("/mnt/c/app/a"));
        pins.changed(vec!["/mnt/c/app/a".to_owned()]);
        assert_eq!(pinned(&pins), ["/mnt/c/app"]);
    }

    #[test]
    fn the_limit_stops_the_walk() {
        let fs = FakeFs::default();
        let names: BTreeMap<usize, String> = (0..=MAX_PINNED)
            .map(|i| (i, format!("/mnt/c/app/d{i}")))
            .collect();
        fs.dirs.borrow_mut().insert("/mnt/c/app".to_owned());
        fs.dirs.borrow_mut().extend(names.into_values());
        let mut pins = Pins::new(&fs);
        let report = pins.watch(vec!["/mnt/c/app".to_owned()]);
        assert_eq!(report.pinned as usize, MAX_PINNED);
        assert!(report.truncated);
    }
}
