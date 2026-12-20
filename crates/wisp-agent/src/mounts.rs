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
    collections::{BTreeMap, BTreeSet},
    io,
};

use wisp_agent_proto::{FileEventsReport, MountsReport};

#[cfg(any(target_os = "linux", test))]
pub(crate) mod worker;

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

    /// Visit the pinned directory's children, stopping when the visitor returns false.
    fn subdirs(
        &self,
        dir: &str,
        handle: &Self::Handle,
        cancelled: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(&str) -> bool,
    ) -> io::Result<()>;

    /// A process or system limit is different from a single disappearing file.
    fn exhausted(&self, error: &io::Error) -> bool;

    /// Upper bound for planning a walk. Other users of the descriptor
    /// table may make the actual limit lower when a pin is attempted.
    fn pin_budget(&self) -> usize {
        MAX_PINNED
    }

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
    interrupted: bool,
}

enum Pin {
    Open,
    Missing,
    Full,
}

impl<F: PinFs> Pins<F> {
    pub fn new(fs: F) -> Self {
        Self {
            fs,
            sources: BTreeSet::new(),
            dirs: BTreeMap::new(),
            truncated: false,
            interrupted: false,
        }
    }

    pub fn pinned(&self) -> usize {
        self.dirs.len()
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Replaces the watched sources: pins every directory under a new source and releases the
    /// ones no remaining source covers.
    pub fn watch(&mut self, sources: Vec<String>) -> MountsReport {
        self.watch_until(sources, || false)
    }

    pub fn watch_until(
        &mut self,
        sources: Vec<String>,
        cancelled: impl Fn() -> bool,
    ) -> MountsReport {
        let sources: BTreeSet<String> = sources.into_iter().filter(|s| is_clean_path(s)).collect();
        // After cancellation or truncation a surviving root may still have missing
        // descendants. Adding a source cannot free space. Revisit them only
        // when a source leaves or a walk was interrupted.
        let retry = self.interrupted || (self.truncated && !self.sources.is_subset(&sources));
        let pending: Vec<_> = if retry {
            sources.iter().cloned().collect()
        } else {
            sources.difference(&self.sources).cloned().collect()
        };
        self.sources = sources;
        let sources = &self.sources;
        self.dirs.retain(|dir, _| {
            sources
                .iter()
                .any(|s| is_under(dir, s) && !is_skipped(dir, s))
        });
        if retry {
            self.truncated = false;
            self.interrupted = false;
        }
        // Compose often adds one service at a time. Make sure a tree from
        // an earlier start cannot crowd out the next service's root.
        let mut trees = Vec::new();
        for root in pending {
            if self.check_cancelled(&cancelled) {
                break;
            }
            let mut pin = self.ensure_pin(&root);
            if matches!(pin, Pin::Full) {
                self.truncated = true;
                let victim = self
                    .dirs
                    .keys()
                    .rev()
                    .find(|dir| !self.sources.contains(*dir))
                    .cloned();
                let Some(victim) = victim else { break };
                self.dirs.remove(&victim);
                pin = self.ensure_pin(&root);
            }
            match pin {
                Pin::Open => trees.push(root),
                Pin::Missing => {}
                Pin::Full => break,
            }
        }
        self.pin_trees(trees, &cancelled);
        MountsReport {
            pinned: u32::try_from(self.dirs.len()).unwrap_or(u32::MAX),
            truncated: self.truncated,
        }
    }

    /// Pins new directories among `paths` first, so a watcher that rescans a parent after its
    /// event finds them pinned, then touches every path that still exists.
    pub fn changed(&mut self, paths: Vec<String>) -> FileEventsReport {
        self.changed_until(paths, || false)
    }

    pub fn changed_until(
        &mut self,
        paths: Vec<String>,
        cancelled: impl Fn() -> bool,
    ) -> FileEventsReport {
        let mut report = FileEventsReport::default();
        let mut valid = Vec::with_capacity(paths.len());
        for path in paths {
            match self.source_of(&path) {
                Some(source) if !is_skipped(&path, &source) => valid.push(path),
                _ => report.skipped += 1,
            }
        }
        let before = self.dirs.len();
        let pending = valid
            .iter()
            .filter(|p| !self.dirs.contains_key(*p))
            .cloned()
            .collect();
        self.pin_trees(pending, &cancelled);
        report.pinned = u32::try_from(self.dirs.len().saturating_sub(before)).unwrap_or(u32::MAX);
        for path in &valid {
            if cancelled() {
                break;
            }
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
        self.dirs.remove(path);
        // '/' is immediately before '0' in byte order. This visits only
        // descendants, even when a sibling like 'a-b' sorts before 'a/b'.
        let descendants = format!("{path}/")..format!("{path}0");
        self.dirs
            .extract_if(descendants, |_, _| true)
            .for_each(drop);
    }

    fn check_cancelled(&mut self, cancelled: &impl Fn() -> bool) -> bool {
        if !cancelled() {
            return false;
        }
        self.interrupted = true;
        self.truncated = true;
        true
    }

    fn ensure_pin(&mut self, dir: &str) -> Pin {
        if self.dirs.contains_key(dir) {
            return Pin::Open;
        }
        if self.dirs.len() >= MAX_PINNED {
            return Pin::Full;
        }
        match self.fs.pin(dir) {
            Ok(handle) => {
                self.dirs.insert(dir.to_owned(), handle);
                Pin::Open
            }
            Err(e) if self.fs.exhausted(&e) => Pin::Full,
            Err(_) => Pin::Missing,
        }
    }

    fn pin_trees(&mut self, roots: Vec<String>, cancelled: &impl Fn() -> bool) {
        let budget = self.fs.pin_budget().min(MAX_PINNED);
        let mut level = Vec::new();
        let mut next = Vec::new();
        let mut shallow = Vec::new();
        // Source roots were reserved together. Walk each tree breadth first.
        // Share one fallback budget across all oversized flat directories.
        for root in roots {
            level.push(root);
            let mut first = true;
            while !level.is_empty() {
                let mut too_wide = false;
                let mut needed = 0;
                for dir in level.drain(..) {
                    if self.check_cancelled(cancelled) {
                        return;
                    }
                    match self.ensure_pin(&dir) {
                        Pin::Open => {}
                        Pin::Missing => continue,
                        Pin::Full => {
                            self.truncated = true;
                            return;
                        }
                    }
                    // Finish the current level without looking up thousands
                    // of deeper directories that already exceed our budget.
                    if too_wide {
                        continue;
                    }
                    let handle = &self.dirs[&dir];
                    let space = budget.saturating_sub(self.dirs.len());
                    let result = self.fs.subdirs(&dir, handle, cancelled, &mut |name| {
                        if matches!(name, "" | "." | "..")
                            || SKIPPED_DIRS.contains(&name)
                            || name.contains(['/', '\0'])
                        {
                            return true;
                        }
                        let path = format!("{dir}/{name}");
                        if !self.dirs.contains_key(&path) {
                            needed += 1;
                        }
                        if next.len() >= budget || needed > space {
                            self.truncated = true;
                            too_wide = true;
                            return false;
                        }
                        next.push(path);
                        true
                    });
                    if self.check_cancelled(cancelled) {
                        return;
                    }
                    if result.is_err_and(|e| self.fs.exhausted(&e)) {
                        self.truncated = true;
                        return;
                    }
                }
                if too_wide {
                    if first {
                        // Keep best-effort coverage of direct children. Give
                        // ordinary trees first choice of the remaining slots.
                        let available = budget.saturating_sub(self.dirs.len() + shallow.len());
                        shallow.extend(
                            next.drain(..)
                                .filter(|path| !self.dirs.contains_key(path))
                                .take(available),
                        );
                    } else {
                        next.clear();
                    }
                    break;
                }
                std::mem::swap(&mut level, &mut next);
                first = false;
            }
        }
        // Descendants of this layer cannot fit. Avoid opening a second
        // handle and doing a 9P directory listing for every shallow pin.
        for dir in shallow {
            if self.check_cancelled(cancelled) || self.dirs.len() >= budget {
                break;
            }
            if matches!(self.ensure_pin(&dir), Pin::Full) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::{BTreeMap, BTreeSet},
        rc::Rc,
    };

    use super::*;

    #[derive(Default)]
    pub(super) struct FakeFs {
        dirs: RefCell<BTreeSet<String>>,
        files: RefCell<BTreeSet<String>>,
        touched: RefCell<Vec<String>>,
        pins: RefCell<Vec<String>>,
        live: Rc<Cell<usize>>,
        enumerated: Cell<usize>,
        capacity: Option<usize>,
        fail_read: bool,
    }

    impl FakeFs {
        pub(super) fn with(dirs: &[&str], files: &[&str]) -> Self {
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

    pub(super) struct FakeHandle(Rc<Cell<usize>>);

    impl Drop for FakeHandle {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    impl PinFs for &FakeFs {
        type Handle = FakeHandle;

        fn pin(&self, dir: &str) -> io::Result<FakeHandle> {
            if self.dirs.borrow().contains(dir) {
                if self.capacity.is_some_and(|max| self.live.get() >= max) {
                    return Err(io::ErrorKind::QuotaExceeded.into());
                }
                self.pins.borrow_mut().push(dir.to_owned());
                self.live.set(self.live.get() + 1);
                Ok(FakeHandle(self.live.clone()))
            } else if self.files.borrow().contains(dir) {
                Err(io::Error::other("not a directory"))
            } else {
                Err(io::ErrorKind::NotFound.into())
            }
        }

        fn exhausted(&self, e: &io::Error) -> bool {
            e.kind() == io::ErrorKind::QuotaExceeded
        }

        fn pin_budget(&self) -> usize {
            self.capacity.unwrap_or(MAX_PINNED)
        }

        fn subdirs(
            &self,
            dir: &str,
            _: &FakeHandle,
            cancelled: &dyn Fn() -> bool,
            visit: &mut dyn FnMut(&str) -> bool,
        ) -> io::Result<()> {
            self.enumerated.set(self.enumerated.get() + 1);
            if self.fail_read {
                return Err(io::ErrorKind::QuotaExceeded.into());
            }
            let prefix = format!("{dir}/");
            let dirs = self.dirs.borrow();
            for path in dirs
                .range(prefix.clone()..)
                .take_while(|d| d.starts_with(&prefix))
            {
                let name = &path[prefix.len()..];
                if cancelled() || (!name.contains('/') && !visit(name)) {
                    break;
                }
            }
            Ok(())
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
    fn subtree_release_preserves_prefix_siblings_even_without_a_parent_pin() {
        let fs = FakeFs::with(
            &[
                "/src",
                "/src/a",
                "/src/a/b",
                "/src/a/b/ö",
                "/src/a-b",
                "/src/a-b/lib",
                "/src/a0",
                "/src/aa",
            ],
            &[],
        );
        for parent_pinned in [true, false] {
            let mut pins = Pins::new(&fs);
            pins.watch(vec!["/src".into()]);
            if !parent_pinned {
                pins.dirs.remove("/src/a");
            }
            pins.release("/src/a");
            assert_eq!(
                pinned(&pins),
                ["/src", "/src/a-b", "/src/a-b/lib", "/src/a0", "/src/aa"],
            );
            assert_eq!(fs.live.get(), 5);
        }
    }

    #[test]
    fn an_oversized_flat_directory_yields_to_other_trees_and_skips_child_scans() {
        let mut fs = FakeFs::with(&["/data", "/src", "/src/lib", "/src/lib/core"], &[]);
        fs.capacity = Some(8);
        fs.dirs
            .borrow_mut()
            .extend((0..32).map(|child| format!("/data/{child}")));
        let mut pins = Pins::new(&fs);
        let report = pins.watch(vec!["/data".into(), "/src".into()]);
        assert!(report.truncated);
        assert!(pins.dirs.contains_key("/src/lib/core"));
        assert_eq!(report.pinned, 8);
        assert_eq!(fs.enumerated.get(), 4, "never walk the oversized layer");
    }

    #[test]
    fn a_superseded_flat_directory_stops_opening_children_and_can_resume() {
        let mut fs = FakeFs::with(&["/data"], &[]);
        fs.capacity = Some(8);
        fs.dirs
            .borrow_mut()
            .extend((0..32).map(|child| format!("/data/{child}")));
        let mut pins = Pins::new(&fs);
        let partial = pins.watch_until(vec!["/data".into()], || fs.pins.borrow().len() >= 3);
        assert!(partial.truncated);
        assert_eq!(partial.pinned, 3);
        let resumed = pins.watch(vec!["/data".into()]);
        assert!(resumed.truncated);
        assert_eq!(resumed.pinned, 8);
        assert_eq!(fs.pins.borrow().len(), 8);
        assert_eq!(fs.enumerated.get(), 2);
    }

    #[test]
    fn a_wide_storage_tree_stops_before_pinning_an_oversized_layer() {
        let mut fs = FakeFs::with(&["/data", "/src", "/src/lib", "/config"], &[]);
        fs.capacity = Some(7_680);
        for i in 0..256 {
            let parent = format!("/data/{i}");
            let mut dirs = fs.dirs.borrow_mut();
            dirs.insert(parent.clone());
            dirs.extend((0..80).map(|child| format!("{parent}/{child}")));
        }
        let mut pins = Pins::new(&fs);
        let report = pins.watch(vec!["/data".into(), "/src".into()]);
        assert!(report.truncated);
        assert_eq!(report.pinned, 259);
        assert!(pins.dirs.contains_key("/data/255"));
        assert!(pins.dirs.contains_key("/src/lib"));
        assert!(
            fs.enumerated.get() < 120,
            "stop expanding once the layer cannot fit",
        );
        let before = fs.enumerated.get();
        let updated = pins.watch(vec!["/data".into(), "/src".into(), "/config".into()]);
        assert!(updated.truncated);
        assert_eq!(fs.enumerated.get(), before + 1);
        assert!(!pins.watch(vec!["/src".into()]).truncated);
        assert_eq!(fs.live.get(), 2);
    }

    #[test]
    fn a_new_bind_root_can_displace_a_descendant_under_pressure() {
        let mut fs = FakeFs::with(&["/a", "/a/deep", "/a/deep/more", "/z"], &[]);
        fs.capacity = Some(2);
        let mut pins = Pins::new(&fs);
        assert!(pins.watch(vec!["/a".into()]).truncated);
        assert_eq!(pinned(&pins), ["/a", "/a/deep"]);
        let both = pins.watch(vec!["/a".into(), "/z".into()]);
        assert!(both.truncated);
        assert_eq!(pinned(&pins), ["/a", "/z"]);
        assert!(!pins.watch(vec!["/z".into()]).truncated);
        assert_eq!(pinned(&pins), ["/z"]);
    }

    #[test]
    fn a_large_first_tree_cannot_consume_the_budget_before_other_roots() {
        let mut fs = FakeFs::with(&["/a", "/a/deep", "/a/deep/more", "/z"], &[]);
        fs.capacity = Some(2);
        let mut pins = Pins::new(&fs);
        let partial = pins.watch(vec!["/a".into(), "/z".into()]);
        assert!(partial.truncated);
        assert_eq!(partial.pinned, 2);
        assert_eq!(pinned(&pins), ["/a", "/z"]);
        assert!(pins.watch(vec!["/a".into(), "/z".into()]).truncated);
        let remaining = pins.watch(vec!["/z".into()]);
        assert!(!remaining.truncated);
        assert_eq!(remaining.pinned, 1);
        assert_eq!(pins.watch(vec![]).pinned, 0);
    }

    #[test]
    fn repeating_an_interrupted_registration_resumes_the_walk() {
        let fs = FakeFs::with(&["/src", "/src/sub", "/src/sub/leaf"], &[]);
        let mut pins = Pins::new(&fs);
        let cancelled = pins.watch_until(vec!["/src".into()], || !fs.pins.borrow().is_empty());
        assert!(cancelled.truncated);
        let full = pins.watch(vec!["/src".into()]);
        assert!(!full.truncated);
        assert_eq!(full.pinned, 3);
        assert_eq!(fs.pins.borrow().len(), 3);
    }

    #[test]
    fn enumeration_pressure_and_late_directory_growth_mark_the_watch_partial() {
        let mut fs = FakeFs::with(&["/src"], &[]);
        fs.fail_read = true;
        assert!(Pins::new(&fs).watch(vec!["/src".into()]).truncated);
        fs.fail_read = false;
        fs.pins.borrow_mut().clear();
        fs.capacity = Some(1);
        let mut pins = Pins::new(&fs);
        assert!(!pins.watch(vec!["/src".into()]).truncated);
        fs.dirs.borrow_mut().insert("/src/child".into());
        let report = pins.changed(vec!["/src/child".into()]);
        assert_eq!(report.pinned, 0);
        assert_eq!(report.touched, 1);
        assert!(pins.watch(vec!["/src".into()]).truncated);
    }

    #[test]
    fn a_superseded_scan_can_be_reconciled_without_dropping_shared_roots() {
        let fs = FakeFs::with(&["/a", "/a/deep", "/a/deep/more", "/b"], &[]);
        let mut pins = Pins::new(&fs);
        let partial = pins.watch_until(vec!["/a".into()], || !fs.pins.borrow().is_empty());
        assert!(partial.truncated);
        assert_eq!(partial.pinned, 1);
        let all = pins.watch(vec!["/a".into(), "/b".into()]);
        assert!(!all.truncated);
        assert_eq!(all.pinned, 4);
        assert_eq!(fs.pins.borrow().iter().filter(|s| *s == "/a").count(), 1);
        let untouched = pins.changed_until(vec!["/a".into()], || true);
        assert_eq!(untouched.touched, 0);
        assert!(fs.touched.borrow().is_empty());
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
