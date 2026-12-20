use std::{
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    time::Duration,
};

use super::super::{Store, image, new_id};
use super::*;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn checkpoint() -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("images").join(new_id().unwrap());
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("bin/sh"), b"fixture").unwrap();
    fs::hard_link(root.join("bin/sh"), root.join("alias")).unwrap();
    symlink("/bin/sh", root.join("shell")).unwrap();
    let id = format!("sha256:{}", "a".repeat(64));
    let entry = Image {
        path: Arc::new(root.clone()),
        active: true,
        digest: Some(digest(&root, &id, &AtomicBool::new(false), deadline()).unwrap()),
        id: id.clone(),
    };
    finish(dir.path(), VecDeque::from([entry]), true).unwrap();
    (dir, root, id)
}

fn reopen(base: &Path) -> Store {
    Store::new(
        load(base, true).unwrap(),
        true,
        File::open(base).unwrap(),
        Arc::default(),
    )
}

#[test]
fn restored_root_is_dormant_until_the_exact_image_and_tree_are_verified() {
    let (dir, root, id) = checkpoint();
    let base = dir.path();
    let store = reopen(base);
    assert!(!base.join(FILE).exists());
    assert!(store.lookup(&id).unwrap().is_none());
    let lease = store
        .reactivate(&id, &AtomicBool::new(false), deadline(), |requested| {
            assert_eq!(requested, id);
            assert!(store.lookup(&id)?.is_none());
            let meta = serde_json::json!({
                "Id": &id, "Os": "linux", "Architecture": image::native_arch(),
                "Config": {}, "Size": 7
            });
            image::check_image(&meta, requested)
        })
        .unwrap()
        .unwrap();
    assert_eq!(*lease, root);
    assert!(Arc::ptr_eq(&lease, &store.lookup(&id).unwrap().unwrap()));
    assert!(store.clear_idle(base, true).is_err());
    drop(lease);
    store.clear_idle(base, true).unwrap();
    drop(store);
    assert!(base.join(FILE).is_file());
    let next = reopen(base);
    assert!(next.lookup(&id).unwrap().is_none());
    // An explicit prune also clears images which were never activated.
    next.clear_idle(base, false).unwrap();
    assert!(!root.exists());
    assert!(!base.join(FILE).exists());
}

#[test]
fn dormant_roots_share_the_two_image_lru_and_yield_to_an_active_lease() {
    let (dir, root, id) = checkpoint();
    let base = dir.path();
    let other = base.join("images").join(new_id().unwrap());
    // Startup discards uncheckpointed roots. Import the next image afterwards.
    fs::create_dir(&other).unwrap();
    let mut images = load(base, true).unwrap();
    assert!(!other.exists());
    fs::create_dir(&other).unwrap();
    fs::write(other.join("marker"), b"second").unwrap();
    let second = format!("sha256:{}", "b".repeat(64));
    let stop = AtomicBool::new(false);
    images.push_back(Image {
        id: second.clone(),
        path: Arc::new(other.clone()),
        active: true,
        digest: Some(digest(&other, &second, &stop, deadline()).unwrap()),
    });
    finish(base, images, true).unwrap();
    let store = reopen(base);
    assert!(store.lookup(&second).unwrap().is_none());
    let active = store
        .reactivate(&id, &stop, deadline(), |_| Ok(()))
        .unwrap()
        .unwrap();
    let evicted = store.victim().unwrap().unwrap();
    assert_eq!(evicted.id, second);
    assert_eq!(*evicted.path, other);
    assert_eq!(*active, root);
    assert!(store.lookup(&id).unwrap().is_some());
}

#[test]
fn missing_docker_image_or_modified_root_never_supplies_a_prepared_lease() {
    for case in [
        "deleted", "contents", "new", "mode", "link", "missing", "digest",
    ] {
        let (dir, root, id) = checkpoint();
        match case {
            "deleted" => {}
            "contents" => fs::write(root.join("bin/sh"), b"changed").unwrap(),
            "new" => fs::write(root.join("injected"), b"extra").unwrap(),
            "mode" => {
                fs::set_permissions(root.join("bin/sh"), fs::Permissions::from_mode(0o711)).unwrap()
            }
            "link" => {
                fs::remove_file(root.join("shell")).unwrap();
                symlink("/elsewhere", root.join("shell")).unwrap();
            }
            "missing" => fs::remove_file(root.join("alias")).unwrap(),
            "digest" => {
                let mut entries = read_manifest(&dir.path().join(FILE)).unwrap();
                entries[0].sha256[0] ^= 1;
                publish(dir.path(), entries).unwrap();
            }
            _ => unreachable!(),
        }
        let store = reopen(dir.path());
        let result = store.reactivate(&id, &AtomicBool::new(false), deadline(), |_| {
            if case == "deleted" {
                Err(io::ErrorKind::NotFound.into())
            } else {
                Ok(())
            }
        });
        if case == "deleted" {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        } else {
            assert!(result.unwrap().is_none(), "{case}");
        }
        assert!(store.lookup(&id).unwrap().is_none());
        assert!(!root.exists());
    }
}

#[test]
fn read_ahead_does_not_change_the_checkpoint_or_replace_verification() {
    let (_dir, root, id) = checkpoint();
    let stop = AtomicBool::new(false);
    fs::write(root.join("empty"), b"").unwrap();
    fs::write(root.join("payload"), vec![3; (1 << 20) + 1]).unwrap();
    fs::hard_link(root.join("payload"), root.join("bin/copy")).unwrap();
    symlink("absent", root.join("dangling")).unwrap();
    let clean = digest(&root, &id, &stop, deadline()).unwrap();
    assert_eq!(verify_digest(&root, &id, &stop, deadline()).unwrap(), clean);
    assert!(verify_digest(&root, &id, &stop, Instant::now()).is_err());
    assert!(verify_digest(&root, &id, &AtomicBool::new(true), deadline()).is_err());
    fs::write(root.join("payload"), vec![5; (1 << 20) + 1]).unwrap();
    let changed = verify_digest(&root, &id, &stop, deadline()).unwrap();
    assert_ne!(changed, clean);
    assert_eq!(changed, digest(&root, &id, &stop, deadline()).unwrap());
    File::create(root.join("too-big"))
        .unwrap()
        .set_len(MAX_BYTES + 1)
        .unwrap();
    assert!(verify_digest(&root, &id, &stop, deadline()).is_err());
}

#[test]
fn invalid_checkpoints_and_disposable_profiles_discard_only_private_roots() {
    for case in [
        "partial",
        "malformed",
        "huge",
        "public",
        "escape",
        "duplicate",
        "version",
        "manifest_link",
        "redirect",
        "disposable",
        "dead",
    ] {
        let (dir, root, _) = checkpoint();
        let base = dir.path();
        let path = base.join(FILE);
        let other = base.join("images/other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("sentinel"), b"keep").unwrap();
        match case {
            "partial" => fs::write(base.join(STAGING), b"{").unwrap(),
            "malformed" => fs::write(path, b"{").unwrap(),
            "huge" => fs::write(path, vec![b' '; MAX_MANIFEST as usize + 1]).unwrap(),
            "public" => fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap(),
            "escape" => {
                let mut entries = read_manifest(&path).unwrap();
                entries[0].root = "../images/other".into();
                publish(base, entries).unwrap();
            }
            "duplicate" => {
                let mut entries = read_manifest(&path).unwrap();
                entries.extend(read_manifest(&path).unwrap());
                publish(base, entries).unwrap();
            }
            "version" => {
                let mut m: Manifest = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                m.version = 2;
                fs::write(path, serde_json::to_vec(&m).unwrap()).unwrap();
            }
            "manifest_link" => {
                let target = other.join("target");
                fs::rename(&path, &target).unwrap();
                symlink(target, path).unwrap();
            }
            "redirect" => {
                fs::remove_dir_all(&root).unwrap();
                symlink(&other, &root).unwrap();
            }
            "disposable" => {}
            "dead" => fs::remove_file(&path).unwrap(),
            _ => unreachable!(),
        }
        assert!(
            load(base, case != "disposable").unwrap().is_empty(),
            "{case}",
        );
        assert!(!root.try_exists().unwrap());
        assert_eq!(fs::read(other.join("sentinel")).unwrap(), b"keep");
        if case == "manifest_link" {
            assert!(other.join("target").is_file());
        }
        assert!(!base.join(FILE).exists());
        assert!(!base.join(STAGING).exists());
    }
}

#[test]
fn retention_respects_input_and_cancellation_limits() {
    let (dir, root, id) = checkpoint();
    let normal = AtomicBool::new(false);
    assert!(digest(&root, &id, &AtomicBool::new(true), deadline()).is_err());
    assert!(digest(&root, &id, &normal, Instant::now()).is_err());
    let big = File::create(root.join("large")).unwrap();
    big.set_len(MAX_BYTES + 1).unwrap();
    assert!(digest(&root, &id, &normal, deadline()).is_err());
    let mut entries = read_manifest(&dir.path().join(FILE)).unwrap();
    entries.extend(read_manifest(&dir.path().join(FILE)).unwrap());
    entries.extend(read_manifest(&dir.path().join(FILE)).unwrap());
    entries[1].image = format!("sha256:{}", "b".repeat(64));
    entries[1].root = new_id().unwrap();
    entries[2].image = format!("sha256:{}", "c".repeat(64));
    entries[2].root = new_id().unwrap();
    publish(dir.path(), entries).unwrap();
    assert!(read_manifest(&dir.path().join(FILE)).is_err());
}
