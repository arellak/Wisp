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
/// Keep two bounded generations so a burst cannot evict the last batch all at once.
const MAX_ECHOES: usize = MAX_PATHS * 2;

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
    directories: bool,
    rescan_next: usize,
    rescan_remaining: usize,
    in_flight: Vec<String>,
    seen: HashMap<PathBuf, (FileState, Instant)>,
    older: HashMap<PathBuf, (FileState, Instant)>,
}

impl Batch {
    pub fn set_roots(&mut self, roots: Roots) {
        self.pending
            .retain(|guest| roots.values().any(|root| is_under(guest, root)));
        if self.pending.is_empty() {
            self.directories = false;
        }
        self.seen.clear();
        self.older.clear();
        self.roots = roots;
        self.rescan_next = 0;
        if self.rescan_remaining > 0 {
            self.rescan();
        }
        // A superseding registration can cancel the guest's pending touches.
        // Requeue those edits without passing them through echo suppression.
        for path in std::mem::take(&mut self.in_flight) {
            if self.roots.values().any(|root| is_under(&path, root)) {
                self.enqueue(path);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.rescan_remaining == 0
    }

    /// Every source again, after Windows dropped notifications.
    pub fn rescan(&mut self) {
        // Keep the cursor so repeated overflows cannot starve the last source.
        self.rescan_remaining = self.roots.len();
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
        if self.directories {
            self.enqueue(guest);
            return;
        }
        let current = state(path);
        if let Some((last, at)) = self.seen.get(path).or_else(|| self.older.get(path))
            && *last == current
            && now.duration_since(*at) < ECHO_TTL
        {
            return;
        }
        if self.seen.len() >= MAX_ECHOES {
            std::mem::swap(&mut self.seen, &mut self.older);
            self.seen.clear();
        }
        self.seen.insert(path.to_owned(), (current, now));
        self.enqueue(guest);
    }

    fn enqueue(&mut self, guest: String) {
        let path = if self.directories {
            self.parent(guest)
        } else {
            guest
        };
        self.pending.insert(path);
        if self.pending.len() > MAX_PATHS && !self.directories {
            // A registration can hold off flushing for minutes (GH-311).
            self.directories = true;
            self.pending = std::mem::take(&mut self.pending)
                .into_iter()
                .map(|path| self.parent(path))
                .collect();
        }
        if self.pending.len() > MAX_PATHS {
            self.pending.clear();
            self.rescan();
        }
    }

    fn parent(&self, mut path: String) -> String {
        if let Some((parent, _)) = path.rsplit_once('/')
            && self.roots.values().any(|root| is_under(parent, root))
        {
            path.truncate(parent.len());
        }
        path
    }

    pub fn take(&mut self, now: Instant) -> Vec<String> {
        self.seen
            .retain(|_, (_, at)| now.duration_since(*at) < ECHO_TTL);
        self.older
            .retain(|_, (_, at)| now.duration_since(*at) < ECHO_TTL);
        let mut paths = BTreeSet::new();
        if self.rescan_remaining > 0 {
            // A stream of rescans must still leave room for ordinary saves.
            let reserved = self.pending.len().min(MAX_PATHS / 2);
            let count = self.rescan_remaining.min(MAX_PATHS - reserved);
            for root in self
                .roots
                .values()
                .cycle()
                .skip(self.rescan_next)
                .take(count)
            {
                self.pending.remove(root);
                paths.insert(root.clone());
            }
            self.rescan_remaining -= count;
            self.rescan_next = (self.rescan_next + count) % self.roots.len();
        }
        if self.pending.len() <= MAX_PATHS - paths.len() {
            paths.append(&mut self.pending);
            self.directories = false;
        } else {
            while paths.len() < MAX_PATHS
                && let Some(path) = self.pending.pop_first()
            {
                paths.insert(path);
            }
        }
        self.in_flight = paths.into_iter().collect();
        self.in_flight.clone()
    }

    pub fn complete(&mut self) {
        self.in_flight.clear();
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
    fn replacing_roots_replays_only_unconfirmed_changes_under_surviving_sources() {
        let mut batch = batch();
        let now = Instant::now();
        let sources = Roots::from([
            (win("C:/src/app"), "/mnt/c/src/app".into()),
            (win("D:/obsolete"), "/mnt/d/obsolete".into()),
        ]);
        batch.set_roots(sources.clone());
        for path in ["C:/src/app/edit.js", "D:/obsolete/gone.js"] {
            batch.add(Change::Content, &win(path), now, |_| {
                FileState::File(None, 1)
            });
        }
        assert_eq!(batch.take(now).len(), 2);
        batch.set_roots(Roots::from([(win("C:/src/app"), "/mnt/c/src/app".into())]));
        assert_eq!(batch.take(now), ["/mnt/c/src/app/edit.js"]);
        batch.complete();
        batch.set_roots(sources);
        assert!(batch.is_empty());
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
    fn a_stalled_registration_bounds_changes_and_still_delivers_the_next_save() {
        let mut batch = batch();
        let now = Instant::now();
        for i in 0..MAX_PATHS * 16 {
            batch.add(
                Change::Name,
                &win(&format!("C:/src/app/db/item-{i}")),
                now,
                |_| FileState::File(None, 1),
            );
            assert!(batch.pending.len() <= MAX_PATHS);
            assert!(batch.seen.len() <= MAX_ECHOES);
            assert!(batch.older.len() <= MAX_ECHOES);
        }
        assert_eq!(batch.take(now), ["/mnt/c/src/app", "/mnt/c/src/app/db"]);
        batch.complete();
        let save = win("C:/src/app/db/new");
        batch.add(Change::Content, &save, now, |_| FileState::File(at(1), 1));
        assert_eq!(batch.take(now), ["/mnt/c/src/app/db/new"]);
        batch.complete();
        batch.add(Change::Content, &save, now, |_| FileState::File(at(1), 1));
        assert!(batch.is_empty());
    }

    #[test]
    fn rotating_echo_history_keeps_recent_touches_and_expires_both_generations() {
        let mut batch = batch();
        let now = Instant::now();
        for i in 0..=MAX_ECHOES * 2 {
            batch.add(
                Change::Content,
                &win(&format!("C:/src/app/{i}")),
                now,
                |_| FileState::File(at(1), 1),
            );
            if (i + 1).is_multiple_of(MAX_PATHS) {
                assert_eq!(batch.take(now).len(), MAX_PATHS);
                batch.complete();
            }
        }
        assert_eq!(batch.take(now).len(), 1);
        batch.complete();
        assert_eq!(batch.seen.len(), 1);
        assert_eq!(batch.older.len(), MAX_ECHOES);
        let previous = win(&format!("C:/src/app/{}", MAX_ECHOES * 2 - 1));
        batch.add(Change::Content, &previous, now, |_| {
            FileState::File(at(1), 1)
        });
        assert!(batch.is_empty());
        batch.add(Change::Content, &previous, now, |_| {
            FileState::File(at(2), 1)
        });
        assert_eq!(batch.take(now + ECHO_TTL).len(), 1);
        assert!(batch.seen.is_empty());
        assert!(batch.older.is_empty());
    }

    #[test]
    fn too_many_directories_rescan_only_current_roots() {
        let mut batch = batch();
        let now = Instant::now();
        batch.set_roots(Roots::from([
            (win("C:/src/app"), "/mnt/c/src/app".into()),
            (win("D:/old"), "/mnt/d/old".into()),
        ]));
        for i in 0..=MAX_PATHS {
            batch.add(
                Change::Content,
                &win(&format!("C:/src/app/dir-{i}/file")),
                now,
                |_| FileState::File(None, 1),
            );
        }
        batch.set_roots(Roots::from([(win("C:/src/app"), "/mnt/c/src/app".into())]));
        assert_eq!(batch.take(now), ["/mnt/c/src/app"]);
        batch.complete();
        assert!(batch.is_empty());
    }

    #[test]
    fn a_rescan_visits_every_source_even_under_repeated_overflow() {
        let mut batch = batch();
        let now = Instant::now();
        let roots: Roots = (0..=MAX_PATHS)
            .map(|i| (win(&format!("C:/dir{i}")), format!("/mnt/c/dir{i}")))
            .collect();
        let expected = roots.values().cloned().collect::<BTreeSet<_>>();
        batch.set_roots(roots);
        batch.rescan();
        let first = batch.take(now);
        assert_eq!(first.len(), MAX_PATHS);
        batch.complete();
        assert!(!batch.is_empty());
        batch.rescan();
        batch.rescan();
        let second = batch.take(now);
        assert_eq!(second.len(), MAX_PATHS);
        assert_eq!(
            first.into_iter().chain(second).collect::<BTreeSet<_>>(),
            expected,
        );
        batch.complete();
        assert_eq!(batch.take(now).len(), 1);
        batch.complete();
        assert!(batch.is_empty());
    }

    #[test]
    fn a_normal_save_is_not_starved_by_a_large_rescan() {
        let mut batch = batch();
        let now = Instant::now();
        batch.set_roots(
            (0..=MAX_PATHS)
                .map(|i| (win(&format!("C:/dir{i}")), format!("/mnt/c/dir{i}")))
                .collect(),
        );
        batch.rescan();
        batch.add(Change::Content, &win("C:/dir0/a.js"), now, |_| {
            FileState::File(None, 1)
        });
        let first = batch.take(now);
        assert_eq!(first.len(), MAX_PATHS);
        assert!(first.iter().any(|path| path == "/mnt/c/dir0/a.js"));
        batch.complete();
        assert_eq!(batch.take(now).len(), 2);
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
