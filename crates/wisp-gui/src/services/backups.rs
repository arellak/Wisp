//! Runs one due export in a short-lived, windowless process.
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path, Prefix},
};

use sha2::{Digest, Sha256};
use wisp_core::backups::{self, Archive, Locked, Schedule};
use wisp_ipc::DEFAULT_DOCKER_PIPE;
use wisp_platform::{
    disk,
    drives::{self, DriveState},
    host_path::DriveLetter,
};

use super::docker::{
    BollardApi,
    archive::{VolumeArchive, hex},
};
use crate::state::forms;

const RESERVE: u64 = 256 << 20;
const FOLDER: &str = "Use an absolute local folder or explicitly allow a UNC share.";
pub(crate) const MANAGED: &str =
    "Your administrator allows backups only to local folders on this computer.";

/// No destination access here. Even probing an unapproved share can send a Windows login.
pub(crate) fn destination(path: &Path, allow_remote: bool) -> Result<bool, &'static str> {
    let value = path.to_str().ok_or(FOLDER)?;
    if !path.is_absolute()
        || value.chars().any(char::is_control)
        || value.contains(['@', '"', '*', '?', '<', '>', '|'])
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err(FOLDER);
    }
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) if !value[2..].contains(':') => Ok(false),
            Prefix::UNC(_, _) if allow_remote && !value.contains(':') => Ok(true),
            _ => Err(FOLDER),
        },
        Some(Component::RootDir) if !value.starts_with("//") => Ok(false),
        _ => Err(FOLDER),
    }
}

fn check_folder(plan: &Schedule) -> io::Result<()> {
    if plan.remote && wisp_core::policy::current().disable_remote_backups {
        return Err(io::Error::other(MANAGED));
    }
    let folder = &plan.folder;
    if destination(folder, plan.remote) != Ok(plan.remote) {
        return Err(io::Error::other(FOLDER));
    }
    if !plan.remote {
        if let Some(Component::Prefix(p)) = folder.components().next()
            && let Prefix::Disk(drive) = p.kind()
            && DriveLetter::new(char::from(drive)).map(drives::drive_state)
                != Some(DriveState::Local)
        {
            return Err(io::Error::other(FOLDER));
        }
        let components: Vec<_> = folder.ancestors().collect();
        for path in components.into_iter().rev() {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_dir() || drives::redirected(&metadata) {
                return Err(io::Error::other(FOLDER));
            }
        }
    } else if !folder.is_dir() {
        return Err(io::Error::other(FOLDER));
    }
    Ok(())
}

fn budget(free: Option<u64>, max_gib: u16) -> Option<u64> {
    let limit = free?.saturating_sub(RESERVE).min(u64::from(max_gib) << 30);
    (limit >= 1024).then_some(limit)
}

fn filename(name: &str, timestamp: u64) -> String {
    format!("wisp-volume-{name}-{timestamp}.tar")
}

fn remove_owned(folder: &Path, name: &str, entry: &Archive) -> io::Result<()> {
    let path = folder.join(filename(name, entry.timestamp));
    let metadata = match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    if !metadata.is_file() || drives::redirected(&metadata) || metadata.len() != entry.size {
        return Err(io::Error::other("archive was replaced"));
    }
    let mut file = File::open(&path)?;
    let mut digest = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    if hex(digest) != entry.digest {
        return Err(io::Error::other("archive was modified"));
    }
    drop(file);
    fs::remove_file(path)
}

fn retain(plan: &mut Schedule, name: &str) {
    if plan.remote || !plan.valid() || check_folder(plan).is_err() {
        return;
    }
    let excess = plan.archives.len().saturating_sub(usize::from(plan.keep));
    for old in plan.archives.drain(..excess) {
        if remove_owned(&plan.folder, name, &old).is_err() {
            // Relinquish ownership permanently if another program changed the file.
            plan.skipped_cleanup = true;
        }
    }
}

async fn export(pipe: &str, name: &str, plan: &mut Schedule, now: u64) -> io::Result<()> {
    if forms::volume_name(name).ok() != Some(name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    check_folder(plan)?;
    let limit =
        budget(disk::free_bytes(&plan.folder), plan.max_gib).ok_or(io::ErrorKind::StorageFull)?;
    let path = plan.folder.join(filename(name, now));
    let api = BollardApi::for_pipe(pipe).map_err(|_| io::ErrorKind::NotConnected)?;
    let archive = VolumeArchive::new(api.long_requests());
    let result = archive
        .backup(name, &path, limit, plan.created.as_deref())
        .await
        .map_err(|_| io::Error::other("volume export failed"))?;
    plan.created = Some(result.created);
    if !plan.remote {
        plan.archives.push(Archive {
            timestamp: now,
            size: result.size,
            digest: result.digest,
        });
    }
    Ok(())
}

fn next_due(plans: &mut backups::Plans, now: u64) -> Option<(&String, &mut Schedule)> {
    plans
        .iter_mut()
        .filter(|(_, s)| s.due(now))
        // A failure keeps its original cadence, but rejoins the queue at its retry time.
        .min_by_key(|(_, s)| s.retry.unwrap_or(s.next))
}

pub async fn run(state: &Path) -> io::Result<()> {
    let mut book = Locked::open(state)?;
    let now = backups::now();
    let Some((name, plan)) = next_due(&mut book.plans, now) else {
        return Ok(());
    };
    let name = name.clone();
    if let Err(e) = export(DEFAULT_DOCKER_PIPE, &name, plan, now).await {
        plan.failed(backups::now(), &e.to_string());
        return book.save();
    }
    plan.succeeded(backups::now());
    // Persist the new archive before any cleanup. A failed state write must preserve old backups.
    book.save()?;
    if let Some(plan) = book.plans.get_mut(&name) {
        retain(plan, &name);
    }
    book.save()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_cannot_starve_other_schedules() {
        let dir = tempfile::tempdir().unwrap();
        let plan = Schedule {
            folder: dir.path().to_owned(),
            remote: false,
            hours: 24,
            keep: 3,
            max_gib: 8,
            next: 100,
            retry: None,
            last: None,
            created: None,
            archives: vec![],
            skipped_cleanup: false,
            error: None,
        };
        let mut plans = backups::Plans::new();
        for i in 0..16 {
            plans.insert(format!("failed-{i}"), plan.clone());
        }
        plans.insert("healthy".into(), Schedule { next: 101, ..plan });
        for minute in 0..16 {
            let now = 200 + minute * 60;
            let (name, plan) = next_due(&mut plans, now).unwrap();
            assert_ne!(name, "healthy");
            plan.failed(now, "test");
        }
        let (name, _) = next_due(&mut plans, 200 + 16 * 60).unwrap();
        assert_eq!(name, "healthy");
    }

    #[cfg(windows)]
    #[test]
    fn shares_require_explicit_permission_and_never_accept_credentials_or_devices() {
        let unc = Path::new(r"\\server\share\backups");
        assert!(destination(unc, false).is_err());
        assert_eq!(destination(unc, true), Ok(true));
        for path in [
            r"\\user:pass@server\share",
            r"\\?\C:\data",
            r"\\.\pipe\bad",
            r"C:\file:stream",
            r"C:\a\..\b",
        ] {
            assert!(destination(Path::new(path), true).is_err());
        }
    }

    #[test]
    fn disk_budget_reserves_space_and_caps_each_export() {
        assert_eq!(budget(None, 1), None);
        assert_eq!(budget(Some(RESERVE + 1), 1), None);
        assert_eq!(budget(Some(RESERVE + 2048), 1), Some(2048));
        assert_eq!(budget(Some(8 << 30), 1), Some(1 << 30));
    }

    #[test]
    fn retention_requires_an_exact_record_and_never_prunes_remote_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut plan = Schedule {
            folder: dir.path().to_owned(),
            remote: true,
            hours: 2,
            keep: 1,
            max_gib: 1,
            next: 0,
            retry: None,
            last: None,
            created: None,
            archives: Vec::new(),
            skipped_cleanup: false,
            error: None,
        };
        let path = |timestamp| dir.path().join(filename("data", timestamp));
        for timestamp in 1..=4 {
            fs::write(path(timestamp), b"original").unwrap();
            if timestamp != 4 {
                plan.archives.push(Archive {
                    timestamp,
                    size: 8,
                    digest: hex(Sha256::new().chain_update(b"original")),
                });
            }
        }
        fs::write(path(2), b"replaced").unwrap();
        retain(&mut plan, "data");
        assert!(path(1).exists());
        plan.remote = false;
        retain(&mut plan, "data");
        assert!(!path(1).exists());
        assert_eq!(fs::read(path(2)).unwrap(), b"replaced");
        assert!(path(3).exists() && path(4).exists());
        assert!(plan.skipped_cleanup);
        assert_eq!(plan.archives.len(), 1);
    }

    /// GH-233 against a real engine: a scheduled export to a UNC share and its restore.
    /// `WISP_TEST_ENGINE_PIPE` names a disposable engine; the share is the loopback admin share
    /// of the temporary folder, so nothing outside it is written.
    #[tokio::test]
    #[ignore = "requires a disposable Wisp engine"]
    async fn live_unc_backup_and_restore_against_a_disposable_engine() {
        let pipe = std::env::var("WISP_TEST_ENGINE_PIPE").unwrap();
        assert!(pipe.starts_with("wisp-test-"));
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().to_str().unwrap();
        let (drive, rest) = local.split_once(":\\").unwrap();
        let share = std::path::PathBuf::from(format!(r"\\localhost\{drive}$\{rest}"));
        assert!(share.is_dir(), "the loopback admin share is not reachable");
        let api = BollardApi::for_pipe(&pipe).unwrap();
        let archive = VolumeArchive::new(api.long_requests());
        let seed = temp.path().join("seed.tar");
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(5);
        header.set_mode(0o644);
        tar.append_data(&mut header, "note.txt", &b"hello"[..])
            .unwrap();
        fs::write(&seed, tar.into_inner().unwrap()).unwrap();
        let (source, restored) = ("wisp-test-live-backup", "wisp-test-live-restored");
        archive.import(source, &seed).await.unwrap();

        let mut plan = Schedule {
            folder: share.clone(),
            remote: true,
            hours: 24,
            keep: 3,
            max_gib: 1,
            next: 0,
            retry: None,
            last: None,
            created: None,
            archives: vec![],
            skipped_cleanup: false,
            error: None,
        };
        assert!(check_folder(&plan).is_ok());
        let now = backups::now();
        export(&pipe, source, &mut plan, now).await.unwrap();
        assert!(plan.archives.is_empty() && plan.created.is_some());
        let written = share.join(filename(source, now));
        assert!(written.is_file());
        assert!(temp.path().join(filename(source, now)).is_file());

        archive.import(restored, &written).await.unwrap();
        let check = temp.path().join("restored.tar");
        archive.export(restored, &check, false).await.unwrap();
        let mut names = tar::Archive::new(File::open(&check).unwrap());
        let restored_names: Vec<String> = names
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().display().to_string())
            .collect();
        assert!(restored_names.iter().any(|name| name.ends_with("note.txt")));

        plan.remote = false;
        plan.folder = share;
        assert!(
            check_folder(&plan).is_err(),
            "a UNC folder needs the remote opt-in",
        );
        for volume in [source, restored] {
            api.long_requests()
                .remove_volume(
                    volume,
                    None::<bollard::query_parameters::RemoveVolumeOptions>,
                )
                .await
                .unwrap();
        }
    }
}
