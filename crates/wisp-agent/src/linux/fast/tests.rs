use std::{
    fs,
    io::{Cursor, Read},
    os::unix::fs::symlink,
    path::Path,
    sync::atomic::AtomicBool,
};

use super::*;

fn archive(files: &[(&str, &[u8])], links: &[(&str, &str, tar::EntryType)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o6755);
        h.set_size(data.len() as u64);
        h.set_cksum();
        builder.append_data(&mut h, name, *data).unwrap();
    }
    for (name, target, kind) in links {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(*kind);
        h.set_mode(0o777);
        h.set_size(0);
        h.set_cksum();
        builder.append_link(&mut h, name, target).unwrap();
    }
    builder.into_inner().unwrap()
}

fn extract(data: &[u8], root: &Path) -> io::Result<()> {
    image::extract(Cursor::new(data), root, &AtomicBool::new(false))
}

#[test]
fn cancellation_stops_inside_file_data_and_before_final_export_padding() {
    struct Slow<'a> {
        data: Cursor<&'a [u8]>,
        stop: &'a AtomicBool,
        boundary: usize,
    }

    impl Read for Slow<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(
                !self.stop.load(Ordering::Acquire),
                "read after cancellation",
            );
            let size = buf.len().min(512);
            let n = self.data.read(&mut buf[..size])?;
            if self.data.position() as usize >= self.boundary {
                self.stop.store(true, Ordering::Release);
            }
            Ok(n)
        }
    }

    let data = archive(&[("large", &[3; 8192])], &[]);
    for boundary in [1024, data.len() - 512] {
        let dir = tempfile::tempdir().unwrap();
        let stop = AtomicBool::new(false);
        let mut reader = Slow {
            data: Cursor::new(data.as_slice()),
            stop: &stop,
            boundary,
        };
        let error = image::extract(&mut reader, dir.path(), &stop).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(reader.data.position() as usize, boundary);
    }
}

#[test]
fn import_requires_the_requested_native_image_without_implicit_volumes() {
    let id = format!("sha256:{}", "a".repeat(64));
    let image = serde_json::json!({
        "Id": id, "Os": "linux", "Architecture": image::native_arch(),
        "Size": 8192, "Config": {}
    });
    image::check_image(&image, &id).unwrap();
    assert!(image::check_image(&image, "other").is_err());
    for (field, bad) in [
        ("Size", serde_json::json!(257 << 20)),
        ("Architecture", serde_json::json!("386")),
        ("Os", serde_json::json!("windows")),
        ("Config", serde_json::json!({"Volumes": {"/data": {}}})),
    ] {
        let mut copy = image.clone();
        copy[field] = bad;
        assert!(image::check_image(&copy, &id).is_err());
    }
}

#[tokio::test]
async fn prepared_miss_does_not_initialize_the_cache_or_consult_docker() {
    let store = SharedStore::default();
    let request = TaskRequest::RunPrepared {
        image: format!("sha256:{}", "a".repeat(64)),
        argv: vec!["/bin/true".to_owned()],
    };
    let err = handle(store.clone(), request, Arc::default())
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(store.get().is_none());
    let peer = TaskRequest::RunPeer {
        image: format!("sha256:{}", "a".repeat(64)),
        argv: vec!["/bin/true".to_owned()],
        prepared: true,
        port: 8080,
        bridge: true,
        fresh: false,
    };
    let err = handle(store.clone(), peer, Arc::default())
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(store.get().is_none());
}

#[test]
fn export_preserves_executables_and_in_image_links_without_setid() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let data = archive(
        &[("bin/busybox", b"fixture")],
        &[
            ("bin/sh", "/bin/busybox", tar::EntryType::Symlink),
            ("bin/echo", "bin/busybox", tar::EntryType::Link),
        ],
    );
    extract(&data, dir.path()).unwrap();
    let shell = dir.path().join("bin/sh");
    assert_eq!(fs::read_link(shell).unwrap(), Path::new("/bin/busybox"));
    let echo = dir.path().join("bin/echo");
    assert_eq!(fs::read(&echo).unwrap(), b"fixture");
    assert_eq!(
        fs::metadata(echo).unwrap().permissions().mode() & 0o7777,
        0o755,
    );
}

#[test]
fn export_rejects_traversal_mount_redirection_and_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    let sentinel = dir.path().join("sentinel");
    fs::write(&sentinel, b"keep").unwrap();
    symlink("..", root.join("redirect")).unwrap();
    let cases = [
        archive(&[("redirect/sentinel", b"replaced")], &[]),
        archive(&[], &[("link", "../sentinel", tar::EntryType::Link)]),
        archive(&[], &[("dev", "/outside", tar::EntryType::Symlink)]),
        archive(&[("foo", b"abc")], &[])[..513].to_vec(),
    ];
    for case in cases {
        assert!(extract(&case, &root).is_err());
    }
    assert_eq!(fs::read(sentinel).unwrap(), b"keep");
}

#[test]
fn spec_uses_only_the_task_cgroup_and_private_namespaces() {
    let spec = run::spec("wf-fixture", &["echo".to_owned(), "$PATH".to_owned()]);
    assert_eq!(spec["linux"]["cgroupsPath"], "/wisp/containers/wf-fixture");
    let namespaces = spec["linux"]["namespaces"].as_array().unwrap();
    for kind in ["mount", "network", "pid", "uts", "ipc", "cgroup"] {
        assert!(
            namespaces
                .iter()
                .any(|ns| ns["type"] == kind && ns.get("path").is_none()),
        );
    }
    assert_eq!(spec["process"]["args"][1], "$PATH");
    assert_eq!(spec["process"]["user"]["uid"], 65534);
    assert_eq!(spec["process"]["noNewPrivileges"], true);
    assert_eq!(spec["linux"]["seccomp"]["defaultAction"], "SCMP_ACT_ERRNO");
    let memory = &spec["linux"]["resources"]["memory"];
    assert_eq!(memory["swap"], memory["limit"]);
    assert!(
        spec["linux"]["resources"]["memory"]["limit"]
            .as_i64()
            .unwrap()
            > 0,
    );
    assert_eq!(spec["root"]["path"], "rootfs");
    assert!(spec["hooks"].is_null());
    for mount in spec["mounts"].as_array().unwrap() {
        assert!(matches!(mount["type"].as_str(), Some("tmpfs" | "proc")));
    }
}

#[tokio::test]
async fn stdout_caps_fail_without_waiting_for_more_input() {
    let exact = vec![0xff; wisp_agent_proto::task::STREAM_LIMIT];
    assert_eq!(run::read_output(&exact[..]).await.unwrap(), exact);
    let oversize = vec![1; exact.len() + 1];
    assert!(run::read_output(&oversize[..]).await.is_err());
}

#[test]
fn staging_is_single_use_and_recovery_only_discards_owned_bundles() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path();
    let unrelated = parent.join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    let job = cache::Slot::create(parent).unwrap();
    let second = cache::Slot::create(parent).unwrap();
    assert_ne!(job.id, second.id);
    let root = job.path.clone();
    assert!(root.join("rootfs").is_dir());
    drop(job);
    assert!(!root.exists());
    assert!(second.path.exists());
    drop(second);
    assert!(unrelated.is_dir());
}

#[test]
fn recovery_never_follows_a_redirected_oci_state_path() {
    let temp = tempfile::tempdir().unwrap();
    let slot = cache::Slot::create(temp.path()).unwrap();
    let leaf = temp.path().join("leaf");
    let state = temp.path().join("state");
    let unrelated = temp.path().join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("sentinel"), "keep").unwrap();
    let reservation = crate::runtime::Reservation::create(&slot.path, &leaf).unwrap();
    fs::remove_dir(&leaf).unwrap();
    symlink(&unrelated, &state).unwrap();
    assert!(run::recover(&slot.path, &leaf, &state).is_err());
    assert_eq!(fs::read(unrelated.join("sentinel")).unwrap(), b"keep");
    assert!(state.is_symlink());
    reservation.verify_retired().unwrap();
}

#[test]
fn a_large_or_chunked_export_does_not_get_interpreted_as_tar() {
    let mut chunked = Cursor::new(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
    assert!(image::headers(&mut chunked, 1024).is_err());
    let mut giant = Cursor::new(b"HTTP/1.0 200 OK\r\nContent-Length: 10000\r\n\r\n");
    assert!(image::headers(&mut giant, 16).is_err());
    let mut good = Cursor::new(b"HTTP/1.0 201 Created\r\nContent-Length: 2\r\n\r\n{}");
    assert_eq!(image::headers(&mut good, 16).unwrap(), (201, Some(2)));
    let mut body = String::new();
    good.read_to_string(&mut body).unwrap();
    assert_eq!(body, "{}");
}
