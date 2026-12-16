//! Two image roots per profile. A running task pins its lower directory and consumes its own
//! bundle. Reserve one single-use mount by default, up to MAX_ACTIVE on explicit preparation.

mod retained;

use std::{
    collections::VecDeque,
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, TryLockError, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::{sync::Mutex as AsyncMutex, task::spawn_blocking};

use super::{image, mounts::Prepared, network, run};
use crate::linux::sys;

pub(super) const BASE: &str = "/var/lib/wisp-fast-v1";
pub(super) const OCI: &str = "/var/lib/wisp-fast-v1/oci";
const SLOTS: &str = "/var/lib/wisp-fast-v1/jobs";
const ROOTS: &str = "/var/lib/wisp-fast-v1/images";
const MAX_ROOTS: usize = 2;

pub(super) fn new_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(format!("wf-{:032x}", u128::from_be_bytes(bytes)))
}

pub(super) fn valid_id(s: &str) -> bool {
    s.strip_prefix("wf-").is_some_and(|id| {
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)?;
            if meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o077 == 0 {
                Ok(())
            } else {
                Err(io::Error::other("unsafe Wisp task directory"))
            }
        }
        Err(e) => Err(e),
    }
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(super) struct Slot {
    pub id: String,
    pub path: PathBuf,
    pub mounted: Option<Prepared>,
}

impl Slot {
    pub(super) fn create(parent: &Path) -> io::Result<Self> {
        let id = new_id()?;
        let path = parent.join(&id);
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let slot = Self {
            id,
            path,
            mounted: None,
        };
        for subdir in ["rootfs", "scratch"] {
            fs::create_dir(slot.path.join(subdir))?;
        }
        Ok(slot)
    }

    pub(super) fn discard(mut self) -> io::Result<()> {
        drop(self.mounted.take());
        remove_tree(&self.path)?;
        self.path.clear();
        Ok(())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        drop(self.mounted.take());
        if !self.path.as_os_str().is_empty() {
            let _ = remove_tree(&self.path);
        }
    }
}

struct Image {
    id: String,
    path: Arc<PathBuf>,
    // An on-disk entry occupies a slot but cannot supply leases until
    // revalidated by an image request in this session.
    active: bool,
    digest: Option<[u8; 32]>,
}

pub(super) struct Job {
    // Drop the namespace and its mount points before the image lease.
    pub slot: Slot,
    pub root: Arc<PathBuf>,
}

impl Job {
    fn stage(root: Arc<PathBuf>) -> io::Result<Self> {
        let mut job = Self {
            slot: Slot::create(Path::new(SLOTS))?,
            root,
        };
        job.slot.mounted = Some(Prepared::start(&job)?);
        Ok(job)
    }

    fn ready(&mut self) -> io::Result<()> {
        if let Some(ref mut mounted) = self.slot.mounted {
            mounted.finish()?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Spares {
    jobs: VecDeque<Job>,
    // A preference alone must not prevent image eviction when the last
    // slot is consumed. Compare the lease, never just a directory name.
    target: Option<(Weak<PathBuf>, usize)>,
}

impl Spares {
    fn for_image(&self, root: &Arc<PathBuf>) -> bool {
        self.jobs
            .front()
            .is_some_and(|job| Arc::ptr_eq(&job.root, root))
            || self
                .target
                .as_ref()
                .is_some_and(|(image, _)| Weak::ptr_eq(image, &Arc::downgrade(root)))
    }

    fn busy(&self, image: &Image) -> bool {
        let prepared = self
            .jobs
            .iter()
            .filter(|job| Arc::ptr_eq(&job.root, &image.path))
            .count();
        Arc::strong_count(&image.path) > 1 + prepared
    }

    fn discard(self) -> io::Result<()> {
        for job in self.jobs {
            job.slot.discard()?;
        }
        Ok(())
    }

    fn take(&mut self, root: &Arc<PathBuf>) -> Option<Job> {
        // Prefer a finished mount over the replacement just submitted.
        self.jobs
            .front()
            .filter(|job| Arc::ptr_eq(&job.root, root))?;
        self.jobs.pop_front()
    }

    fn needs_slot(&self, root: &Arc<PathBuf>) -> bool {
        match &self.target {
            None => self.jobs.is_empty(),
            Some((image, limit)) => {
                self.jobs.len() < *limit && Weak::ptr_eq(image, &Arc::downgrade(root))
            }
        }
    }

    fn prepare(
        &mut self,
        root: Arc<PathBuf>,
        slots: usize,
        stop: &AtomicBool,
        deadline: Instant,
        mut stage: impl FnMut(Arc<PathBuf>) -> io::Result<Job>,
    ) -> io::Result<()> {
        if !(1..=super::MAX_ACTIVE).contains(&slots) {
            return Err(io::Error::other("invalid number of prepared task slots"));
        }
        check_ready(stop, deadline)?;
        let mut jobs = std::mem::take(&mut self.jobs);
        self.target = None;
        jobs.retain(|job| Arc::ptr_eq(&job.root, &root));
        jobs.truncate(slots);
        // Start all missing workers before joining. Only publish the group
        // after every mount has completed and the caller is still active.
        while jobs.len() < slots {
            check_ready(stop, deadline)?;
            jobs.push_back(stage(root.clone())?);
        }
        for job in &mut jobs {
            job.ready()?;
        }
        check_ready(stop, deadline)?;
        self.target = Some((Arc::downgrade(&root), slots));
        self.jobs = jobs;
        Ok(())
    }
}

struct Quarantined {
    _root: Arc<PathBuf>,
    _namespace: Option<Arc<File>>,
}

pub(super) struct Store {
    images: Mutex<VecDeque<Image>>,
    retain: bool,
    // At most one import or prune can touch the durable export journal. Hits
    // only touch the in-memory LRU and never wait for the journal or Docker.
    writer: Arc<AsyncMutex<()>>,
    pub(super) networks: Arc<network::Pool>,
    stop: Arc<AtomicBool>,
    spare: Mutex<Spares>,
    // At most MAX_ACTIVE tasks can fail together. Retain their lower layers
    // until the next engine start drains and verifies all Wisp cgroups.
    quarantined: Mutex<Vec<Quarantined>>,
    _lock: File,
}

fn lock<T>(value: &Mutex<T>) -> io::Result<MutexGuard<'_, T>> {
    value
        .lock()
        .map_err(|_| io::Error::other("task cache poisoned"))
}

fn recover_jobs(jobs: &Path, oci: &Path, groups: &Path) -> io::Result<()> {
    // A group or OCI record without its job directory has lost its ownership proof.
    // Do this before removing any lower layer or interrupted bundle.
    for parent in [oci, groups] {
        for entry in fs::read_dir(parent)? {
            let name = entry?.file_name();
            if let Some(id) = name.to_str().filter(|name| valid_id(name))
                && !fs::symlink_metadata(jobs.join(id)).is_ok_and(|meta| meta.is_dir())
            {
                return Err(io::Error::other("orphaned task state without a bundle"));
            }
        }
    }
    for entry in fs::read_dir(jobs)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(id) = name.to_str().filter(|name| valid_id(name)) {
            if !entry.file_type()?.is_dir() {
                return Err(io::Error::other("unsafe task bundle entry"));
            }
            run::recover(&entry.path(), &groups.join(id), &oci.join(id))?;
            remove_tree(&entry.path())?;
        }
    }
    Ok(())
}

impl Store {
    pub(super) fn open(stop: Arc<AtomicBool>) -> io::Result<Self> {
        let base = Path::new(BASE);
        // Task mounts belong to child namespaces only. Never clean a root
        // or a job through an unexpected mount inherited from the guest.
        if fs::read_to_string("/proc/self/mountinfo")?
            .lines()
            .any(|line| {
                line.split(' ')
                    .nth(4)
                    .is_some_and(|point| Path::new(point).starts_with(base))
            })
        {
            return Err(io::Error::other("unexpected mount in task cache"));
        }
        private_dir(base)?;
        let lock = File::open(base)?;
        lock.try_lock()
            .map_err(|_| io::Error::other("task cache is already in use"))?;
        // The previous daemon has stopped. A missing export can no longer
        // appear due to an in-flight create from an earlier agent.
        image::recover(base, true)?;
        for dir in [OCI, SLOTS, ROOTS] {
            private_dir(Path::new(dir))?;
        }
        recover_jobs(
            Path::new(SLOTS),
            Path::new(OCI),
            &Path::new("/sys/fs/cgroup").join(crate::cgroup::CONTAINERS),
        )?;
        let retain = retained::supported(base);
        let images = retained::load(base, retain)?;
        Ok(Self::new(images, retain, lock, stop))
    }

    fn new(images: VecDeque<Image>, retain: bool, lock: File, stop: Arc<AtomicBool>) -> Self {
        Self {
            images: Mutex::new(images),
            retain,
            writer: Arc::default(),
            networks: Arc::default(),
            stop,
            spare: Mutex::default(),
            quarantined: Mutex::default(),
            _lock: lock,
        }
    }

    pub(super) fn lookup(&self, id: &str) -> io::Result<Option<Arc<PathBuf>>> {
        let mut images = lock(&self.images)?;
        let Some(index) = images
            .iter()
            .position(|image| image.active && image.id == id)
        else {
            return Ok(None);
        };
        let image = images
            .remove(index)
            .ok_or_else(|| io::Error::other("lost cached image"))?;
        let path = image.path.clone();
        images.push_back(image);
        Ok(Some(path))
    }

    // Called only under the single-writer permit. Never hold the hot LRU lock
    // over Docker I/O or a tree scan, even for requests against another image.
    fn reactivate(
        &self,
        id: &str,
        stop: &AtomicBool,
        deadline: Instant,
        inspect: impl FnOnce(&str) -> io::Result<()>,
    ) -> io::Result<Option<Arc<PathBuf>>> {
        let mut candidate = {
            let mut images = lock(&self.images)?;
            let Some(index) = images
                .iter()
                .position(|entry| !entry.active && entry.id == id)
            else {
                return Ok(None);
            };
            images
                .remove(index)
                .ok_or_else(|| io::Error::other("lost dormant task image"))?
        };
        let verified = inspect(id).and_then(|()| {
            let digest = retained::verify_digest(&candidate.path, id, stop, deadline);
            check_ready(stop, deadline)?;
            Ok(digest.is_ok_and(|found| Some(found) == candidate.digest))
        });
        if !matches!(verified, Ok(true)) {
            remove_tree(&candidate.path)?;
            verified?;
            return Ok(None);
        }
        candidate.active = true;
        let path = candidate.path.clone();
        lock(&self.images)?.push_back(candidate);
        Ok(Some(path))
    }

    // Drop the entry before any filesystem work. Even a partially deleted
    // directory must never become a lower layer again.
    fn victim(&self) -> io::Result<Option<Image>> {
        let (victim, discarded) = {
            // Both eviction and prune take the spare lock first. Snapshot
            // leases while no lookup or take can acquire another one.
            let mut spare = lock(&self.spare)?;
            let mut images = lock(&self.images)?;
            if images.len() < MAX_ROOTS {
                return Ok(None);
            }
            let index = images
                .iter()
                .position(|image| Arc::strong_count(&image.path) == 1)
                .or_else(|| images.iter().position(|image| !spare.busy(image)))
                .ok_or_else(|| io::Error::other("all cached images are in use"))?;
            let victim = images
                .remove(index)
                .ok_or_else(|| io::Error::other("lost cached image"))?;
            let discarded = spare
                .for_image(&victim.path)
                .then(|| std::mem::take(&mut *spare));
            (victim, discarded)
        };
        if let Some(pool) = discarded {
            pool.discard()?;
        }
        Ok(Some(victim))
    }

    pub(super) async fn image(
        self: &Arc<Self>,
        id: String,
        stop: Arc<AtomicBool>,
        deadline: Instant,
    ) -> io::Result<Arc<PathBuf>> {
        if let Some(path) = self.lookup(&id)? {
            return Ok(path);
        }
        let writer = tokio::time::timeout(Duration::from_secs(8), self.writer.clone().lock_owned())
            .await
            .map_err(|_| io::Error::other("another image is still being prepared"))?;
        if let Some(path) = self.lookup(&id)? {
            return Ok(path);
        }
        let store = self.clone();
        spawn_blocking(move || {
            // Retain the single-writer permit even if the caller disconnects.
            let _guard = writer;
            check_ready(&stop, deadline)?;
            if let Some(path) = store.reactivate(&id, &stop, deadline, image::inspect)? {
                return Ok(path);
            }
            if let Some(victim) = store.victim()? {
                remove_tree(victim.path.as_path())?;
            }
            if sys::statvfs(Path::new(BASE))?.1 < 1024 * 1024 * 1024 {
                return Err(io::Error::other(
                    "need at least 1 GiB free to prepare a task image",
                ));
            }
            let path = Arc::new(Path::new(ROOTS).join(new_id()?));
            fs::create_dir(path.as_path())?;
            let imported =
                image::import(Path::new(BASE), path.as_path(), &id, &stop).and_then(|()| {
                    check_ready(&stop, deadline)?;
                    let digest = if store.retain {
                        retained::digest(&path, &id, &stop, deadline).ok()
                    } else {
                        None
                    };
                    check_ready(&stop, deadline)?;
                    Ok(digest)
                });
            let digest = match imported {
                Ok(digest) => digest,
                Err(e) => {
                    remove_tree(path.as_path())?;
                    return Err(e);
                }
            };
            lock(&store.images)?.push_back(Image {
                id,
                path: path.clone(),
                active: true,
                digest,
            });
            Ok(path)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) fn take(&self, root: Arc<PathBuf>) -> io::Result<Job> {
        let spare = match self.spare.try_lock() {
            Ok(mut spare) => spare.take(&root),
            // A concurrent prepare may be joining workers for another image.
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Poisoned(_)) => return Err(io::Error::other("task cache poisoned")),
        };
        if let Some(mut job) = spare {
            if job.ready().is_err() {
                // A failed speculative mount is gone with its worker. Fall
                // back to a newly isolated child before any command runs.
                drop(job.slot.mounted.take());
            }
            return Ok(job);
        }
        Ok(Job {
            root,
            slot: Slot::create(Path::new(SLOTS))?,
        })
    }

    pub(super) fn prepare(
        &self,
        root: Arc<PathBuf>,
        slots: usize,
        stop: &AtomicBool,
        deadline: Instant,
    ) -> io::Result<()> {
        lock(&self.spare)?.prepare(root, slots, stop, deadline, Job::stage)
    }

    pub(super) fn replenish(&self, root: &Arc<PathBuf>, stop: &AtomicBool) {
        // This runs on the blocking worker after spawn. Stage at most one
        // replacement per launch, without waiting for its mount to finish.
        if let Ok(mut spare) = lock(&self.spare)
            && !stop.load(Ordering::Acquire)
            && spare.needs_slot(root)
            && let Ok(job) = Job::stage(root.clone())
        {
            spare.jobs.push_back(job);
        }
    }

    pub(super) fn quarantine(&self, mut job: Job, stop: &AtomicBool, namespace: Option<Arc<File>>) {
        stop.store(true, Ordering::Release);
        // Leave the owned job directory as a recovery marker. Drop must not
        // traverse a bundle if we cannot establish that the task is gone.
        job.slot.path.clear();
        self.quarantined
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Quarantined {
                _root: job.root,
                _namespace: namespace,
            });
    }

    fn take_idle(&self) -> io::Result<(VecDeque<Image>, Spares)> {
        let mut spare = lock(&self.spare)?;
        let mut images = lock(&self.images)?;
        if images.iter().any(|image| spare.busy(image)) {
            return Err(io::Error::other("cannot prune during a fast task"));
        }
        Ok((std::mem::take(&mut *images), std::mem::take(&mut *spare)))
    }

    pub(super) async fn prune(self: &Arc<Self>) -> io::Result<()> {
        self.clear(false).await
    }

    pub(super) async fn shutdown(self: &Arc<Self>) -> io::Result<()> {
        self.clear(self.retain).await
    }

    fn clear_idle(&self, base: &Path, save: bool) -> io::Result<()> {
        // A busy refusal changes nothing. Once detached, every spare and
        // its private network must be accounted for before accepting work.
        let (images, spare) = self.take_idle()?;
        let cleaned = spare
            .discard()
            .and(self.networks.drain())
            .and(image::recover(base, false));
        let saved = retained::finish(base, images, save && cleaned.is_ok());
        cleaned
            .and(saved)
            .inspect_err(|_| self.stop.store(true, Ordering::Release))
    }

    async fn clear(self: &Arc<Self>, save: bool) -> io::Result<()> {
        let writer = self
            .writer
            .clone()
            .try_lock_owned()
            .map_err(|_| io::Error::other("an image is being prepared"))?;
        let store = self.clone();
        spawn_blocking(move || {
            let _guard = writer;
            store.clear_idle(Path::new(BASE), save)
        })
        .await
        .map_err(|error| {
            self.stop.store(true, Ordering::Release);
            io::Error::other(error)
        })?
    }
}

pub(super) fn check_ready(stop: &AtomicBool, deadline: Instant) -> io::Result<()> {
    if stop.load(Ordering::Acquire) {
        return Err(io::Error::other("fast tasks are shutting down"));
    }
    if Instant::now() >= deadline {
        return Err(io::Error::other(
            "fast task preparation expired before launch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Reservation;

    #[test]
    fn prepared_slots_are_consumed_once_and_bound_to_the_image_lease() {
        let dir = tempfile::tempdir().unwrap();
        let image = Arc::new(dir.path().join("image"));
        let other = Arc::new((*image).clone());
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(30);
        let stage = |root| {
            Ok(Job {
                root,
                slot: Slot::create(dir.path())?,
            })
        };
        let mut pool = Spares::default();
        assert!(pool.needs_slot(&image));
        pool.prepare(image.clone(), 4, &stop, deadline, stage)
            .unwrap();
        assert!(!pool.needs_slot(&image));
        assert!(pool.take(&other).is_none());
        let paths = (0..4)
            .map(|_| {
                let job = pool.take(&image).unwrap();
                job.slot.path.clone()
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(paths.len(), 4);
        assert!(paths.iter().all(|path| !path.exists()));
        assert!(pool.take(&image).is_none());
        assert!(pool.needs_slot(&image));
        assert!(!pool.needs_slot(&other));
        assert_eq!(Arc::strong_count(&image), 1);

        pool.prepare(image.clone(), 2, &stop, deadline, stage)
            .unwrap();
        pool.prepare(image.clone(), 1, &stop, deadline, stage)
            .unwrap();
        assert_eq!(pool.jobs.len(), 1);
        pool.prepare(other.clone(), 2, &stop, deadline, stage)
            .unwrap();
        assert!(pool.take(&image).is_none());
        assert!(pool.take(&other).is_some());
        assert_eq!(Arc::strong_count(&image), 1);
    }

    #[test]
    fn a_failed_or_cancelled_prepare_publishes_no_partial_pool() {
        let dir = tempfile::tempdir().unwrap();
        let image = Arc::new(dir.path().join("image"));
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(30);
        for cancel in [false, true] {
            let mut first = true;
            let mut pool = Spares::default();
            let result = pool.prepare(image.clone(), 4, &stop, deadline, |root| {
                if !first {
                    if !cancel {
                        return Err(io::Error::other("staging failed"));
                    }
                    stop.store(true, Ordering::Release);
                }
                first = false;
                Ok(Job {
                    root,
                    slot: Slot::create(dir.path())?,
                })
            });
            assert!(result.is_err());
            assert!(pool.take(&image).is_none());
            assert_eq!(Arc::strong_count(&image), 1);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn an_interrupted_reservation_is_discarded_only_without_any_external_state() {
        let temp = tempfile::tempdir().unwrap();
        let jobs = temp.path().join("jobs");
        let groups = temp.path().join("groups");
        let oci = temp.path().join("oci");
        for root in [&jobs, &groups, &oci] {
            fs::create_dir(root).unwrap();
        }
        for partial in ["", "8:"] {
            let id = new_id().unwrap();
            let slot = jobs.join(&id);
            fs::create_dir(&slot).unwrap();
            fs::write(slot.join("crun.leaf"), partial).unwrap();
            for path in [groups.join(&id), oci.join(&id)] {
                fs::create_dir(&path).unwrap();
                assert!(recover_jobs(&jobs, &oci, &groups).is_err());
                assert!(slot.exists());
                fs::remove_dir(&path).unwrap();
            }
            recover_jobs(&jobs, &oci, &groups).unwrap();
            assert!(!slot.exists());
            recover_jobs(&jobs, &oci, &groups).unwrap();
        }
    }

    #[test]
    fn recovery_needs_the_original_group_and_bundle_before_removing_state() {
        let temp = tempfile::tempdir().unwrap();
        let jobs = temp.path().join("jobs");
        let groups = temp.path().join("groups");
        let oci = temp.path().join("oci");
        for root in [&jobs, &groups, &oci] {
            fs::create_dir(root).unwrap();
        }
        let id = new_id().unwrap();
        let slot = jobs.join(&id);
        let leaf = groups.join(&id);
        let state = oci.join(&id);
        fs::create_dir(&leaf).unwrap();
        assert!(recover_jobs(&jobs, &oci, &groups).is_err());
        assert!(leaf.exists());
        fs::remove_dir(&leaf).unwrap();
        fs::create_dir(&state).unwrap();
        assert!(recover_jobs(&jobs, &oci, &groups).is_err());
        fs::create_dir(&slot).unwrap();
        assert!(recover_jobs(&jobs, &oci, &groups).is_err());
        assert!(slot.exists());
        assert!(state.exists());
        Reservation::create(&slot, &leaf).unwrap();
        let old = groups.join("old");
        fs::rename(&leaf, &old).unwrap();
        fs::create_dir(&leaf).unwrap();
        assert!(recover_jobs(&jobs, &oci, &groups).is_err());
        assert!(leaf.exists());
        assert!(slot.exists());
        assert!(state.exists());
        fs::remove_dir(&leaf).unwrap();
        fs::rename(&old, &leaf).unwrap();
        fs::write(leaf.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(leaf.join("cgroup.kill"), "untouched").unwrap();
        assert!(recover_jobs(&jobs, &oci, &groups).is_err());
        assert_eq!(fs::read(leaf.join("cgroup.kill")).unwrap(), b"untouched");
        assert!(slot.exists());
        assert!(state.exists());
        // A prior crun invocation may have completed deletion itself.
        fs::remove_dir_all(&leaf).unwrap();
        let spare = jobs.join(new_id().unwrap());
        fs::create_dir(&spare).unwrap();
        let cache = oci.join(".cache");
        fs::create_dir(&cache).unwrap();
        recover_jobs(&jobs, &oci, &groups).unwrap();
        assert!(!slot.exists());
        assert!(!state.exists());
        assert!(!spare.exists());
        assert!(cache.exists());
    }

    fn fixture(dir: &tempfile::TempDir) -> Arc<Store> {
        Arc::new(Store::new(
            VecDeque::from([
                Image {
                    id: "hot".into(),
                    path: Arc::new(dir.path().join("hot")),
                    active: true,
                    digest: None,
                },
                Image {
                    id: "cold".into(),
                    path: Arc::new(dir.path().join("cold")),
                    active: true,
                    digest: None,
                },
            ]),
            false,
            File::open(dir.path()).unwrap(),
            Arc::default(),
        ))
    }

    #[test]
    fn failed_idle_network_drain_stops_admission_but_a_busy_refusal_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = fixture(&dir);
        let in_use = store.lookup("hot").unwrap().unwrap();
        assert!(store.clear_idle(dir.path(), false).is_err());
        assert!(!store.stop.load(Ordering::Acquire));
        drop(in_use);
        store.networks.poison_bridge_reserve();
        let error = store.clear_idle(dir.path(), false).unwrap_err();
        assert!(error.to_string().contains("peer reserve poisoned"));
        assert!(store.stop.load(Ordering::Acquire));
    }

    #[test]
    fn a_busy_prune_and_an_unrelated_eviction_preserve_warm_slots() {
        let dir = tempfile::tempdir().unwrap();
        let store = fixture(&dir);
        let root = store.lookup("hot").unwrap().unwrap();
        lock(&store.spare)
            .unwrap()
            .prepare(
                root.clone(),
                4,
                &AtomicBool::new(false),
                Instant::now() + Duration::from_secs(30),
                |root| {
                    Ok(Job {
                        root,
                        slot: Slot::create(dir.path())?,
                    })
                },
            )
            .unwrap();
        let active = store.take(root.clone()).unwrap();
        assert!(store.take_idle().is_err());
        assert_eq!(lock(&store.spare).unwrap().jobs.len(), 3);
        drop(active);
        drop(root);
        // Make the prepared image the LRU. The other image is still cheaper to evict.
        drop(store.lookup("cold").unwrap());
        assert_eq!(store.victim().unwrap().unwrap().id, "cold");
        let (images, spare) = store.take_idle().unwrap();
        assert_eq!(images[0].id, "hot");
        assert_eq!(spare.jobs.len(), 3);
        assert!(spare.jobs.iter().all(|job| job.slot.path.exists()));
        assert!(spare.needs_slot(&images[0].path));
        spare.discard().unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn warm_images_skip_an_unrelated_import_and_leases_prevent_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let store = fixture(&dir);
        let guard = store.writer.lock().await;
        let lease = store
            .image(
                "hot".into(),
                Arc::default(),
                Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(*lease, dir.path().join("hot"));
        let other = store.lookup("cold").unwrap().unwrap();
        assert!(store.victim().is_err());
        drop(other);
        let victim = store.victim().unwrap().unwrap();
        assert_eq!(victim.id, "cold");
        assert!(store.lookup("cold").unwrap().is_none());
        drop(guard);
        assert!(store.prune().await.is_err());
        assert!(store.lookup("hot").unwrap().is_some());
        let slot = Slot::create(dir.path()).unwrap();
        let marker = slot.path.clone();
        let stop = AtomicBool::new(false);
        store.quarantine(Job { root: lease, slot }, &stop, None);
        assert!(stop.load(Ordering::Acquire));
        assert!(store.prune().await.is_err());
        assert!(marker.exists());
    }

    #[test]
    fn quarantined_namespace_stays_pinned_until_store_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let store = fixture(&dir);
        let job = Job {
            root: store.lookup("hot").unwrap().unwrap(),
            slot: Slot::create(dir.path()).unwrap(),
        };
        let pin = Arc::new(File::open("/proc/thread-self/ns/net").unwrap());
        let reference = Arc::downgrade(&pin);
        store.quarantine(job, &store.stop, Some(pin));
        assert!(store.stop.load(Ordering::Acquire));
        assert!(reference.upgrade().is_some());
        drop(store);
        assert!(reference.upgrade().is_none());
    }
}
