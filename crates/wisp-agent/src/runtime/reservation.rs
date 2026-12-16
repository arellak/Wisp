//! A crun helper can disappear between entering its cgroup and writing its
//! OCI status. Only a leaf exclusively created by this worker may be drained.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use super::{model, rpc::Result};

const MARKER: &str = "crun.leaf";

pub(crate) struct Reservation {
    marker: PathBuf,
    path: PathBuf,
    identity: String,
    // Keep the original inode pinned until the operation completes.
    pin: Option<File>,
}

fn identity(file: &File) -> io::Result<String> {
    let meta = file.metadata()?;
    Ok(format!("{}:{}", meta.dev(), meta.ino()))
}

fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn pinned(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn read_marker(path: &Path) -> io::Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > 41 {
        return Err(io::Error::other("invalid crun cgroup marker"));
    }
    let mut value = String::new();
    file.read_to_string(&mut value)?;
    if !value.split_once(':').is_some_and(|(device, inode)| {
        device.parse::<u64>().is_ok() && inode.parse::<u64>().is_ok()
    }) {
        return Err(io::Error::other("malformed crun cgroup identity"));
    }
    Ok(value)
}

impl Reservation {
    pub(crate) fn create(work: &Path, path: &Path) -> io::Result<Self> {
        Self::create_with(work, path, open_dir)
    }

    // Reserve the record first. Even a failed stat after mkdir must leave
    // evidence in the bundle so the caller cannot discard it as unused.
    fn create_with(
        work: &Path,
        path: &Path,
        pin: impl FnOnce(&Path) -> io::Result<File>,
    ) -> io::Result<Self> {
        let marker = work.join(MARKER);
        let mut record = File::create_new(&marker)?;
        if let Err(error) = fs::create_dir(path) {
            fs::remove_file(marker)?;
            return Err(error);
        }
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() {
            return Err(io::Error::other("unexpected crun cgroup entry"));
        }
        let mut this = Self {
            marker,
            path: path.to_owned(),
            identity: format!("{}:{}", meta.dev(), meta.ino()),
            pin: None,
        };
        let acquired = record.write_all(this.identity.as_bytes()).and_then(|()| {
            // Close the record before opening the directory so exhaustion
            // of the file descriptor limit cannot also block rollback.
            drop(record);
            let file = pin(path)?;
            if identity(&file)? != this.identity {
                return Err(io::Error::other("crun cgroup changed during reservation"));
            }
            Ok(file)
        });
        match acquired {
            Ok(file) => this.pin = Some(file),
            Err(error) => {
                // No runtime has started. Never signal or recursively remove
                // anything, and preserve the marker if ownership is uncertain.
                if let Err(cleanup) = this
                    .remove_leaf()
                    .and_then(|()| fs::remove_file(&this.marker))
                {
                    return Err(io::Error::other(format!(
                        "cannot complete crun reservation ({error}) or roll back ({cleanup})",
                    )));
                }
                return Err(error);
            }
        }
        Ok(this)
    }

    pub(crate) fn unfinished(work: &Path) -> bool {
        !matches!(fs::symlink_metadata(work.join(MARKER)), Err(e) if e.kind() == io::ErrorKind::NotFound)
    }

    pub(super) fn load(work: &Path, id: &str) -> Result<Option<Self>> {
        model::check_id(id)?;
        let leaf = Path::new("/sys/fs/cgroup")
            .join(crate::cgroup::CONTAINERS)
            .join(id);
        Ok(Self::read(work, &leaf)?)
    }

    pub(crate) fn read(work: &Path, path: &Path) -> io::Result<Option<Self>> {
        let marker = work.join(MARKER);
        let identity = match read_marker(&marker) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let mut this = Self {
            marker,
            path: path.to_owned(),
            identity,
            pin: None,
        };
        // Refuse the OCI deletion itself if another group now owns this name.
        this.pin = this.open()?;
        Ok(Some(this))
    }

    fn open(&self) -> io::Result<Option<File>> {
        let dir = match open_dir(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // A rename also makes the original name disappear. A live
                // cgroup still exposes its events through the original fd.
                if let Some(dir) = &self.pin
                    && pinned(dir).join("cgroup.events").try_exists()?
                {
                    return Err(io::Error::other("reserved crun cgroup was renamed"));
                }
                return Ok(None);
            }
            result => result?,
        };
        if identity(&dir)? != self.identity {
            return Err(io::Error::other("the reserved crun cgroup was replaced"));
        }
        Ok(Some(dir))
    }

    pub(crate) fn verify_retired(&self) -> io::Result<()> {
        if self.open()?.is_some() || read_marker(&self.marker)? != self.identity {
            return Err(io::Error::other("cannot release crun cgroup reservation"));
        }
        Ok(())
    }

    pub(super) fn current(&self) -> io::Result<bool> {
        if read_marker(&self.marker)? != self.identity {
            return Err(io::Error::other("crun cgroup reservation changed"));
        }
        Ok(self.open()?.is_some())
    }

    pub(super) fn live_path(&self) -> io::Result<PathBuf> {
        if !self.current()? {
            return Err(io::Error::other("reserved crun cgroup disappeared"));
        }
        self.pinned_path()
    }

    fn pinned_path(&self) -> io::Result<PathBuf> {
        self.pin
            .as_ref()
            .map(pinned)
            .ok_or_else(|| io::Error::other("missing cgroup pin"))
    }

    pub(super) fn empty_leaf(&self) -> io::Result<bool> {
        let path = self.live_path()?;
        // Even empty child groups need crun's recursive cleanup.
        for entry in fs::read_dir(&path)? {
            if entry?.file_type()?.is_dir() {
                return Ok(false);
            }
        }
        Ok(model::empty_group(&fs::read_to_string(
            path.join("cgroup.events"),
        )?))
    }

    pub(crate) fn events(&self) -> io::Result<File> {
        File::open(self.pinned_path()?.join("cgroup.events"))
    }

    pub(crate) fn release(&self) -> io::Result<()> {
        self.verify_retired()?;
        fs::remove_file(&self.marker)
    }

    fn remove_leaf(&self) -> io::Result<()> {
        // Check the path again immediately before rmdir. The kernel refuses
        // removal of a populated cgroup, even if a process arrived meanwhile.
        let Some(_pin) = self.open()? else {
            return Ok(());
        };
        match fs::remove_dir(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn populated_or_retire(&self) -> io::Result<Option<File>> {
        let Some(dir) = self.open()? else {
            return Ok(None);
        };
        let events = match fs::read_to_string(pinned(&dir).join("cgroup.events")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.open()?.is_none() => {
                return Ok(None);
            }
            result => result?,
        };
        let mut status = events
            .lines()
            .filter_map(|line| line.strip_prefix("populated "));
        match (status.next(), status.next()) {
            (Some("0"), None) => {
                self.remove_leaf()?;
                Ok(None)
            }
            (Some("1"), None) => Ok(Some(dir)),
            _ => Err(io::Error::other("cannot determine reserved cgroup state")),
        }
    }

    pub(crate) fn retire_empty(&self) -> io::Result<()> {
        if self.populated_or_retire()?.is_some() {
            return Err(io::Error::other("reserved cgroup still has processes"));
        }
        Ok(())
    }

    pub(crate) async fn drain(&self) -> io::Result<()> {
        // A missing OCI status can yield success before the waiting init
        // has exited. Use a pinned directory for cgroup.kill, never a PID.
        let mut signalled = false;
        for _ in 0..50 {
            let Some(dir) = self.populated_or_retire()? else {
                return Ok(());
            };
            if !signalled {
                OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(pinned(&dir).join("cgroup.kill"))?
                    .write_all(b"1")?;
                signalled = true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err(io::Error::other("reserved crun cgroup still has processes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_pin_rolls_back_an_empty_leaf_and_retains_a_replaced_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path();
        let leaf = work.join("leaf");
        let fail = |_: &Path| Err(io::Error::other("pin failed"));
        assert!(Reservation::create_with(work, &leaf, fail).is_err());
        assert!(!leaf.exists());
        assert!(!Reservation::unfinished(work));

        fs::create_dir(&leaf).unwrap();
        assert!(Reservation::create(work, &leaf).is_err());
        assert!(leaf.exists());
        assert!(!Reservation::unfinished(work));
        fs::remove_dir(&leaf).unwrap();

        let replaced = Reservation::create_with(work, &leaf, |path| {
            fs::rename(path, work.join("old"))?;
            fs::create_dir(path)?;
            open_dir(path)
        });
        assert!(replaced.is_err());
        assert!(leaf.exists());
        assert!(work.join("old").is_dir());
        assert!(Reservation::unfinished(work));
        assert!(Reservation::read(work, &leaf).is_err());
    }

    #[test]
    fn an_existing_record_prevents_creation_even_when_its_leaf_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path();
        let leaf = work.join("leaf");
        fs::write(work.join(MARKER), "123:456").unwrap();
        assert!(Reservation::create(work, &leaf).is_err());
        assert!(!leaf.exists());
        assert_eq!(fs::read(work.join(MARKER)).unwrap(), b"123:456");
    }

    #[test]
    fn a_bare_delete_or_changed_leaf_never_acquires_another_groups_processes() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path();
        let group = work.join("leaf");
        assert!(Reservation::read(work, &group).unwrap().is_none());
        Reservation::create(work, &group).unwrap();
        assert!(Reservation::create(work, &group).is_err());
        let reservation = Reservation::read(work, &group).unwrap().unwrap();
        assert!(reservation.open().unwrap().is_some());
        fs::rename(&group, work.join("old")).unwrap();
        fs::create_dir(&group).unwrap();
        assert!(reservation.open().is_err());
        assert!(Reservation::read(work, &group).is_err());
        assert!(work.join(MARKER).exists());
        assert!(!group.join("cgroup.kill").exists());
    }

    #[tokio::test]
    async fn disappearance_after_oci_delete_releases_the_reservation() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("leaf");
        Reservation::create(temp.path(), &group).unwrap();
        let reservation = Reservation::read(temp.path(), &group).unwrap().unwrap();
        fs::remove_dir(&group).unwrap();
        reservation.drain().await.unwrap();
        assert!(temp.path().join(MARKER).exists());
        reservation.release().unwrap();
        assert!(!temp.path().join(MARKER).exists());
    }

    #[tokio::test(start_paused = true)]
    async fn a_live_owned_leaf_is_signalled_before_its_marker_is_released() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("leaf");
        let reservation = Reservation::create(temp.path(), &group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(group.join("cgroup.kill"), "0").unwrap();
        let mut drain = Box::pin(reservation.drain());
        tokio::select! {
            biased;
            result = &mut drain => panic!("cleanup returned before the leaf exited: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(fs::read(group.join("cgroup.kill")).unwrap(), b"1");
        assert!(temp.path().join(MARKER).exists());
        fs::remove_dir_all(&group).unwrap();
        drain.await.unwrap();
        reservation.release().unwrap();
        assert!(!temp.path().join(MARKER).exists());
    }

    #[tokio::test]
    async fn replacing_a_reserved_leaf_never_signals_or_removes_its_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("leaf");
        let reservation = Reservation::create(temp.path(), &group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        fs::rename(&group, temp.path().join("old")).unwrap();
        assert!(reservation.drain().await.is_err());
        assert!(reservation.verify_retired().is_err());
        fs::create_dir(&group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(group.join("cgroup.kill"), "untouched").unwrap();
        assert!(reservation.drain().await.is_err());
        assert_eq!(fs::read(group.join("cgroup.kill")).unwrap(), b"untouched");
        fs::remove_file(group.join("cgroup.events")).unwrap();
        fs::remove_file(group.join("cgroup.kill")).unwrap();
        assert!(reservation.remove_leaf().is_err());
        assert!(group.is_dir());
        assert!(reservation.release().is_err());
        assert!(temp.path().join(MARKER).exists());
    }

    #[test]
    fn no_process_is_signalled_during_startup_or_a_failed_launch() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("leaf");
        let reservation = Reservation::create(temp.path(), &group).unwrap();
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(group.join("cgroup.kill"), "untouched").unwrap();
        assert!(reservation.retire_empty().is_err());
        assert_eq!(fs::read(group.join("cgroup.kill")).unwrap(), b"untouched");
        fs::write(group.join("cgroup.events"), "frozen 0\n").unwrap();
        assert!(reservation.retire_empty().is_err());
        assert!(reservation.release().is_err());
        assert!(temp.path().join(MARKER).exists());
    }

    #[test]
    fn only_a_current_empty_unfrozen_leaf_qualifies_for_private_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let leaf = temp.path().join("leaf");
        let owner = Reservation::create(temp.path(), &leaf).unwrap();
        assert!(owner.empty_leaf().is_err());
        for invalid in [
            "populated 1\nfrozen 0\n",
            "populated 0\nfrozen 1\n",
            "populated 0\n",
            "populated 0\nfrozen 0\npopulated 0\n",
        ] {
            fs::write(leaf.join("cgroup.events"), invalid).unwrap();
            assert!(!owner.empty_leaf().unwrap());
        }
        fs::write(leaf.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
        assert!(owner.empty_leaf().unwrap());
        fs::create_dir(leaf.join("nested")).unwrap();
        assert!(!owner.empty_leaf().unwrap());
        fs::remove_dir(leaf.join("nested")).unwrap();
        fs::write(temp.path().join(MARKER), "1:2").unwrap();
        assert!(owner.empty_leaf().is_err());
        assert!(leaf.exists());
    }

    #[test]
    fn stale_or_tampered_markers_are_never_silently_discarded() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("leaf");
        let reservation = Reservation::create(temp.path(), &group).unwrap();
        fs::remove_dir(&group).unwrap();
        fs::write(temp.path().join(MARKER), "partial").unwrap();
        assert!(Reservation::read(temp.path(), &group).is_err());
        assert!(reservation.release().is_err());
        assert!(temp.path().join(MARKER).exists());
    }
}
