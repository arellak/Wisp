//! Real Windows file sharing on private settings fixtures. The pause callback
//! controls the conflicting handle without relying on thread scheduling.

#![cfg(windows)]

use super::*;
use std::os::windows::fs::OpenOptionsExt;
use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

const NO_DELETE: u32 = FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0;
const ORIGINAL: &str = "[wsl2]\nswap=0\n";
const UPDATED: &str = "[wsl2]\nprocessors=2\nswap=0\n";

fn reader(path: &Path, share: u32) -> fs::File {
    fs::File::options()
        .read(true)
        .share_mode(share)
        .open(path)
        .unwrap()
}

fn locked_snapshot(path: &Path, share: u32) -> (Confirmed, fs::File) {
    fs::write(path, ORIGINAL).unwrap();
    let change = Preview::at(path.to_owned(), "processors", "2")
        .unwrap()
        .confirm("APPLY")
        .unwrap();
    (change, reader(path, share))
}

fn sibling(dir: &Path, kind: &str) -> PathBuf {
    let prefix = format!(".wslconfig.wisp-{kind}-");
    let mut matching = fs::read_dir(dir)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix));
    let path = matching.next().unwrap().path();
    assert!(matching.next().is_none());
    path
}

fn assert_backup(dir: &Path, expected_files: usize) {
    assert_eq!(
        fs::read_to_string(sibling(dir, "backup")).unwrap(),
        ORIGINAL,
    );
    assert_eq!(fs::read_dir(dir).unwrap().count(), expected_files);
}

fn assert_cause(error: &io::Error, operation: &str, code: i32) {
    let detail = error
        .get_ref()
        .unwrap()
        .downcast_ref::<EditError>()
        .unwrap();
    assert_eq!(detail.source.raw_os_error(), Some(code));
    assert_eq!(error.kind(), detail.source.kind());
    assert!(error.to_string().contains(operation), "{error}");
}

#[test]
fn a_temporary_reader_can_block_either_the_snapshot_check_or_the_replace() {
    for share in [0, NO_DELETE] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.ini");
        let (change, lock) = locked_snapshot(&path, share);
        let mut lock = Some(lock);
        let backup = apply_with_pause(change, |_| drop(lock.take()))
            .unwrap()
            .unwrap();
        assert!(lock.is_none());
        assert_eq!(backup, sibling(dir.path(), "backup"));
        assert_eq!(fs::read_to_string(path).unwrap(), UPDATED);
        assert_backup(dir.path(), 2);
    }
}

#[test]
fn a_retry_never_publishes_over_an_edit_or_deletion_during_the_wait() {
    for deleted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.ini");
        let (change, lock) = locked_snapshot(&path, NO_DELETE);
        let mut lock = Some(lock);
        let newer = "[wsl2]\nprocessors=8\n";
        let error = apply_with_pause(change, |_| {
            drop(lock.take().unwrap());
            if deleted {
                fs::remove_file(&path).unwrap();
            } else {
                fs::write(&path, newer).unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        if deleted {
            assert!(!path.exists());
            assert_backup(dir.path(), 1);
        } else {
            assert_eq!(fs::read_to_string(path).unwrap(), newer);
            assert_backup(dir.path(), 2);
        }
    }
}

#[test]
fn a_busy_destination_reports_the_operation_and_keeps_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.ini");
    let (change, _lock) = locked_snapshot(&path, NO_DELETE);
    let mut pauses = Vec::new();
    let error = apply_with_pause(change, |pause| pauses.push(pause.as_millis())).unwrap_err();
    assert_cause(&error, "replace .wslconfig", 5);
    assert_eq!(pauses, [10, 20, 40, 80, 160]);
    assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);
    assert_backup(dir.path(), 2);
}

#[test]
fn an_unreadable_snapshot_is_not_misreported_as_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.ini");
    let (change, _lock) = locked_snapshot(&path, 0);
    let error = apply_with_pause(change, |_| {}).unwrap_err();
    assert_cause(&error, "read .wslconfig", 32);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn a_read_error_during_replacement_uses_the_same_retry_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.ini");
    let (change, lock) = locked_snapshot(&path, NO_DELETE);
    let mut lock = Some(lock);
    let mut pauses = Vec::new();
    let error = apply_with_pause(change, |pause| {
        pauses.push(pause.as_millis());
        if pauses.len() == 1 {
            drop(lock.take());
            lock = Some(reader(&path, 0));
        }
    })
    .unwrap_err();
    drop(lock);
    assert_cause(&error, "read .wslconfig", 32);
    assert_eq!(pauses, [10, 20, 40, 80, 160]);
    assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);
    assert_backup(dir.path(), 2);
}

#[test]
fn a_reader_of_the_staging_file_can_delay_both_replacement_and_cleanup() {
    for release in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.ini");
        let (change, lock) = locked_snapshot(&path, NO_DELETE);
        let mut lock = Some(lock);
        let mut pauses = 0;
        let result = apply_with_pause(change, |_| {
            pauses += 1;
            if pauses == 1 {
                lock = Some(reader(&sibling(dir.path(), "tmp"), NO_DELETE));
            } else if release {
                drop(lock.take());
            }
        });
        drop(lock);
        if release {
            result.unwrap();
            assert_eq!(pauses, 2);
            assert_eq!(fs::read_to_string(path).unwrap(), UPDATED);
        } else {
            let error = result.unwrap_err();
            let detail = error
                .get_ref()
                .unwrap()
                .downcast_ref::<CleanupError>()
                .unwrap();
            assert_cause(&detail.source, "replace .wslconfig", 32);
            assert!(
                error.to_string().contains("remove .wslconfig.wisp-tmp-"),
                "{error}",
            );
            assert_eq!(pauses, 5);
            assert_eq!(fs::read_to_string(path).unwrap(), ORIGINAL);
            fs::remove_file(sibling(dir.path(), "tmp")).unwrap();
        }
        assert_backup(dir.path(), 2);
    }
}

#[test]
fn a_cleanup_error_after_create_reports_that_the_file_was_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.ini");
    let temp = dir.path().join("new.tmp");
    write_new(&temp, UPDATED).unwrap();
    fs::hard_link(&temp, &path).unwrap();
    let lock = reader(&temp, NO_DELETE);
    let error = remove_staged(&temp, Ok(())).unwrap_err();
    drop(lock);
    assert_cause(&error, "remove new.tmp after saving .wslconfig", 32);
    assert_eq!(fs::read_to_string(&path).unwrap(), UPDATED);
    remove_staged(&temp, Ok(())).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), UPDATED);
}
