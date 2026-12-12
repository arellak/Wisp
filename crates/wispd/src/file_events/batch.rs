//! Turns Windows change notifications into the guest paths the agent touches.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

/// Watchers ignore these by default, and installs change thousands of files in them.
pub const SKIPPED: &[&str] = &["node_modules", ".git"];
/// A larger batch, such as a branch switch, is reduced to the directories that changed.
pub const MAX_PATHS: usize = 512;
/// The agent's touch makes Windows report the path again; that echo arrives well within this.
const ECHO_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Missing,
    Dir(Option<SystemTime>),
    File(Option<SystemTime>, u64),
    Other,
}

pub fn file_state(path: &Path) -> FileState {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => FileState::File(meta.modified().ok(), meta.len()),
        Ok(meta) if meta.is_dir() => FileState::Dir(meta.modified().ok()),
        Ok(_) => FileState::Other,
        Err(_) => FileState::Missing,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The content or attributes of an existing entry.
    Content,
    /// Created, removed or renamed: the parent directory changed too.
    Name,
}

/// Windows source directory → guest path of the same directory.
pub type Roots = BTreeMap<PathBuf, String>;

#[derive(Default)]
pub struct Batch {
    roots: Roots,
    pending: BTreeSet<String>,
    seen: HashMap<PathBuf, (FileState, Instant)>,
}

impl Batch {
    pub fn set_roots(&mut self, roots: Roots) {
        self.pending
            .retain(|guest| roots.values().any(|root| is_under(guest, root)));
        self.seen.clear();
        self.roots = roots;
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Every source again, after Windows dropped notifications.
    pub fn rescan(&mut self) {
        self.pending.extend(self.roots.values().cloned());
    }

    pub fn add(
        &mut self,
        change: Change,
        path: &Path,
        now: Instant,
        state: impl Fn(&Path) -> FileState,
    ) {
        let Some((is_root, guest)) = self.guest_path(path) else {
            return;
        };
        self.mark(path, guest, now, &state);
        if change == Change::Name
            && !is_root
            && let Some(parent) = path.parent()
            && let Some((_, guest)) = self.guest_path(parent)
        {
            self.mark(parent, guest, now, &state);
        }
    }

    /// The agent's touch changes neither the last write time nor the size, so a notification
    /// that finds the state it had when it was last sent is the touch's echo.
    fn mark(
        &mut self,
        path: &Path,
        guest: String,
        now: Instant,
        state: &impl Fn(&Path) -> FileState,
    ) {
        let current = state(path);
        if let Some((last, at)) = self.seen.get(path)
            && *last == current
            && now.duration_since(*at) < ECHO_TTL
        {
            return;
        }
        self.seen.insert(path.to_owned(), (current, now));
        self.pending.insert(guest);
    }

    pub fn take(&mut self, now: Instant) -> Vec<String> {
        self.seen
            .retain(|_, (_, at)| now.duration_since(*at) < ECHO_TTL);
        let mut paths = std::mem::take(&mut self.pending);
        if paths.len() > MAX_PATHS {
            paths = paths
                .iter()
                .map(|p| {
                    let parent = p.rsplit_once('/').map_or(p.as_str(), |(dir, _)| dir);
                    if self.roots.values().any(|root| is_under(parent, root)) {
                        parent.to_owned()
                    } else {
                        p.clone()
                    }
                })
                .collect();
        }
        paths.into_iter().take(MAX_PATHS).collect()
    }

    fn guest_path(&self, path: &Path) -> Option<(bool, String)> {
        let (root, guest_root) = self
            .roots
            .iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.as_os_str().len())?;
        let mut guest = guest_root.clone();
        for component in path.strip_prefix(root).ok()?.components() {
            let Component::Normal(name) = component else {
                return None;
            };
            let name = name.to_str()?;
            if name.contains(['/', '\0']) || SKIPPED.contains(&name) {
                return None;
            }
            guest.push('/');
            guest.push_str(name);
        }
        Some((path == root, guest))
    }
}

fn is_under(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::HashMap};

    use super::*;

    fn win(path: &str) -> PathBuf {
        PathBuf::from(path.replace('/', std::path::MAIN_SEPARATOR_STR))
    }

    fn batch() -> Batch {
        let mut batch = Batch::default();
        batch.set_roots(Roots::from([(
            win("C:/src/app"),
            "/mnt/c/src/app".to_owned(),
        )]));
        batch
    }

    struct Disk(RefCell<HashMap<PathBuf, FileState>>);

    impl Disk {
        fn new() -> Self {
            Self(RefCell::new(HashMap::new()))
        }

        fn set(&self, path: &str, state: FileState) {
            self.0.borrow_mut().insert(win(path), state);
        }

        fn state(&self, path: &Path) -> FileState {
            self.0
                .borrow()
                .get(path)
                .copied()
                .unwrap_or(FileState::Missing)
        }
    }

    fn at(secs: u64) -> Option<SystemTime> {
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
    }

    #[test]
    fn maps_changes_and_adds_the_parent_for_names() {
        let disk = Disk::new();
        let mut batch = batch();
        let now = Instant::now();
        disk.set("C:/src/app/src/a.js", FileState::File(at(1), 3));
        disk.set("C:/src/app/src", FileState::Dir(at(1)));
        batch.add(Change::Content, &win("C:/src/app/src/a.js"), now, |p| {
            disk.state(p)
        });
        batch.add(Change::Name, &win("C:/src/app/src/new.js"), now, |p| {
            disk.state(p)
        });
        batch.add(Change::Name, &win("C:/src/app"), now, |p| disk.state(p));
        batch.add(
            Change::Content,
            &win("C:/src/app/node_modules/x/i.js"),
            now,
            |p| disk.state(p),
        );
        batch.add(Change::Content, &win("C:/src/app/.git/index"), now, |p| {
            disk.state(p)
        });
        batch.add(Change::Content, &win("C:/src/other/a.js"), now, |p| {
            disk.state(p)
        });
        assert_eq!(
            batch.take(now),
            [
                "/mnt/c/src/app",
                "/mnt/c/src/app/src",
                "/mnt/c/src/app/src/a.js",
                "/mnt/c/src/app/src/new.js",
            ],
        );
        assert!(batch.is_empty());
    }

    #[test]
    fn the_echo_of_a_touch_is_dropped_but_a_new_save_is_not() {
        let disk = Disk::new();
        let mut batch = batch();
        let path = win("C:/src/app/a.js");
        let start = Instant::now();
        disk.set("C:/src/app/a.js", FileState::File(at(1), 3));
        batch.add(Change::Content, &path, start, |p| disk.state(p));
        assert_eq!(batch.take(start), ["/mnt/c/src/app/a.js"]);

        let echo = start + Duration::from_millis(80);
        batch.add(Change::Content, &path, echo, |p| disk.state(p));
        assert!(batch.is_empty(), "the touch's echo");

        disk.set("C:/src/app/a.js", FileState::File(at(2), 3));
        batch.add(Change::Content, &path, echo, |p| disk.state(p));
        assert_eq!(batch.take(echo), ["/mnt/c/src/app/a.js"]);

        let later = echo + ECHO_TTL;
        batch.add(Change::Content, &path, later, |p| disk.state(p));
        assert_eq!(batch.take(later), ["/mnt/c/src/app/a.js"]);
    }

    #[test]
    fn a_large_batch_collapses_to_directories() {
        let disk = Disk::new();
        let mut batch = batch();
        let now = Instant::now();
        for dir in 0..3 {
            for file in 0..MAX_PATHS {
                batch.add(
                    Change::Content,
                    &win(&format!("C:/src/app/d{dir}/f{file}.js")),
                    now,
                    |p| disk.state(p),
                );
            }
        }
        assert_eq!(
            batch.take(now),
            [
                "/mnt/c/src/app/d0",
                "/mnt/c/src/app/d1",
                "/mnt/c/src/app/d2"
            ],
        );
    }

    #[test]
    fn rescans_and_new_roots() {
        let mut batch = batch();
        batch.rescan();
        assert_eq!(batch.take(Instant::now()), ["/mnt/c/src/app"]);
        batch.rescan();
        batch.set_roots(Roots::new());
        assert!(batch.is_empty());
    }
}
