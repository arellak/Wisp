use std::{future::ready, os::unix::fs::symlink};

use super::*;

fn allows(spec: &Value, call: &str, args: [i32; 3]) -> bool {
    let rules = spec["linux"]["seccomp"]["syscalls"].as_array().unwrap();
    rules.iter().any(|rule| {
        rule["action"] == "SCMP_ACT_ALLOW"
            && rule["names"].as_array().unwrap().iter().any(|n| n == call)
            && rule.get("args").is_none_or(|conditions| {
                conditions.as_array().unwrap().iter().all(|condition| {
                    let actual = args[condition["index"].as_u64().unwrap() as usize] as u64;
                    let value = condition["value"].as_u64().unwrap();
                    match condition["op"].as_str().unwrap() {
                        "SCMP_CMP_EQ" => actual == value,
                        "SCMP_CMP_MASKED_EQ" => {
                            actual & value == condition["valueTwo"].as_u64().unwrap()
                        }
                        op => panic!("unexpected comparison {op}"),
                    }
                })
            })
    })
}

fn with_peer() -> Value {
    task_spec(
        "wf-fixture",
        &["nc".to_owned()],
        Some(Peer {
            path: "/proc/123/fd/7".to_owned(),
            port: 18080,
        }),
    )
}

#[test]
fn peer_only_changes_the_network_namespace_environment_and_socket_rules() {
    let offline = spec("wf-fixture", &["nc".to_owned()]);
    let mut peer = with_peer();
    let env = peer["process"]["env"].as_array_mut().unwrap();
    assert_eq!(env.pop().unwrap(), "WISP_PEER=192.0.2.1:18080");
    let namespaces = peer["linux"]["namespaces"].as_array_mut().unwrap();
    let net = namespaces
        .iter_mut()
        .find(|ns| ns["type"] == "network")
        .unwrap();
    let path = net.as_object_mut().unwrap().remove("path").unwrap();
    assert_eq!(path, "/proc/123/fd/7");
    let core = offline["linux"]["seccomp"]["syscalls"].as_array().unwrap();
    let rules = peer["linux"]["seccomp"]["syscalls"].as_array_mut().unwrap();
    rules.truncate(core.len());
    assert_eq!(peer, offline);
}

#[test]
fn only_peer_jobs_can_use_ipv4_tcp_client_sockets() {
    let offline = spec("wf-fixture", &["nc".to_owned()]);
    let peer = with_peer();
    for flags in [
        0,
        libc::SOCK_CLOEXEC,
        libc::SOCK_NONBLOCK,
        libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
    ] {
        for protocol in [0, libc::IPPROTO_TCP] {
            let args = [libc::AF_INET, libc::SOCK_STREAM | flags, protocol];
            assert!(!allows(&offline, "socket", args));
            assert!(allows(&peer, "socket", args));
        }
    }
    for args in [
        [libc::AF_INET6, libc::SOCK_STREAM, 0],
        [libc::AF_UNIX, libc::SOCK_STREAM, 0],
        [libc::AF_VSOCK, libc::SOCK_STREAM, 0],
        [libc::AF_NETLINK, libc::SOCK_RAW, 0],
        [libc::AF_PACKET, libc::SOCK_RAW, 0],
        [libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_TCP],
        [libc::AF_INET, libc::SOCK_DGRAM, 0],
        [libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP],
        [libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_UDP],
    ] {
        assert!(!allows(&peer, "socket", args), "{args:?}");
    }
    for call in [
        "bind",
        "listen",
        "accept",
        "accept4",
        "socketpair",
        "setns",
        "unshare",
    ] {
        assert!(!allows(&peer, call, [0; 3]), "{call}");
    }
    for call in ["connect", "recvfrom", "sendto", "shutdown"] {
        assert!(!allows(&offline, call, [0; 3]));
        assert!(allows(&peer, call, [0; 3]));
    }
    assert!(allows(
        &peer,
        "setsockopt",
        [3, libc::IPPROTO_TCP, libc::TCP_NODELAY],
    ));
    assert!(!allows(
        &peer,
        "setsockopt",
        [3, libc::SOL_SOCKET, libc::SO_BINDTODEVICE],
    ));
    assert!(!allows(&peer, "clone", [libc::CLONE_NEWNET, 0, 0]));
}

#[test]
fn unverified_workspace_removal_stops_further_submissions() {
    let dir = tempfile::tempdir().unwrap();
    let slot = cache::Slot::create(dir.path()).unwrap();
    let path = slot.path.clone();
    fs::remove_dir_all(&path).unwrap();
    fs::write(&path, "unrelated").unwrap();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    cache::check_ready(&stop, deadline).unwrap();
    let error = discard(slot, &stop).unwrap_err();
    assert!(error.to_string().contains("workspace removal"));
    assert!(cache::check_ready(&stop, deadline).is_err());
    assert_eq!(fs::read(path).unwrap(), b"unrelated");
}

#[tokio::test]
async fn a_failed_task_still_closes_its_peer_and_joins_the_refill() {
    let dir = tempfile::tempdir().unwrap();
    let timings = Timings::at(&dir.path().join("disabled"));
    for task in [
        Err(io::Error::other("staging failed")),
        Ok(Err(io::Error::other("task timed out"))),
    ] {
        let stop = AtomicBool::new(false);
        let done = Arc::new(AtomicBool::new(false));
        let (closed, wait) = tokio::sync::oneshot::channel();
        let finished = done.clone();
        let refill = tokio::spawn(async move {
            wait.await.unwrap();
            finished.store(true, Ordering::Release);
            Ok(())
        });
        let close = async {
            closed.send(()).unwrap();
            Ok(())
        };
        let result = timeout(
            Duration::from_secs(2),
            settle(ready(task), close, None, Some(refill), &stop, &timings),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(done.load(Ordering::Acquire));
        assert!(!stop.load(Ordering::Acquire));
    }
}

#[tokio::test]
async fn bridge_cleanup_can_finish_while_the_supervisor_is_still_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 23"])
        .spawn()
        .unwrap();
    fs::write(dir.path().join("init.pid"), child.id().to_string()).unwrap();
    let group = dir.path().join("events");
    fs::write(&group, "populated 0\nfrozen 0\n").unwrap();
    let watch = ExitWatch {
        work: dir.path().to_owned(),
        events: fs::File::open(group).unwrap(),
    };
    let (closed, wait) = tokio::sync::oneshot::channel();
    let task = async {
        wait.await.unwrap();
        let code = child.wait().unwrap().code().unwrap() as u8;
        Ok(Ok(TaskResult {
            code,
            ..TaskResult::default()
        }))
    };
    let close = async {
        closed.send(()).unwrap();
        Ok(())
    };
    let stop = AtomicBool::new(false);
    let timings = Timings::at(&dir.path().join("disabled"));
    let result = timeout(
        Duration::from_secs(2),
        settle(task, close, Some(watch), None, &stop, &timings),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.code, 23);
    assert!(!stop.load(Ordering::Acquire));
}

#[tokio::test]
async fn a_failed_peer_teardown_overrides_the_exit_and_stops_new_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let timings = Timings::at(&dir.path().join("disabled"));
    let stop = AtomicBool::new(false);
    let task = ready(Ok(Ok(TaskResult::default())));
    let close = ready(Err(io::Error::other("cannot confirm link removal")));
    let refill = tokio::spawn(ready(Err(io::Error::other("replacement rolled back"))));
    let error = settle(task, close, None, Some(refill), &stop, &timings)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("network cleanup"));
    assert!(stop.load(Ordering::Acquire));
}

#[tokio::test]
async fn a_lost_refill_worker_blocks_reuse_but_a_clean_rollback_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let timings = Timings::at(&dir.path().join("disabled"));
    let expected = TaskResult {
        code: 23,
        stdout: vec![0, 255, 10],
        stderr: vec![1, 0],
    };
    for (lost, poisoned) in [(false, false), (true, false), (false, true)] {
        let stop = AtomicBool::new(poisoned);
        let task = ready(Ok(Ok(expected.clone())));
        let worker = if lost {
            let worker = tokio::spawn(std::future::pending());
            worker.abort();
            worker
        } else {
            tokio::spawn(ready(Err(io::Error::other("rolled back"))))
        };
        let result = settle(task, ready(Ok(())), None, Some(worker), &stop, &timings).await;
        if lost || poisoned {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap(), expected);
        }
        assert_eq!(stop.load(Ordering::Acquire), lost || poisoned);
    }
}

#[test]
fn profiling_never_creates_or_follows_a_redirected_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    Timings::at(&path).report(false, false);
    assert!(!path.exists());
    assert!(!Timings::at(dir.path()).enabled());
    let other = dir.path().join("other");
    fs::write(&other, "keep").unwrap();
    symlink(&other, &path).unwrap();
    assert!(!Timings::at(&path).enabled());
    fs::remove_file(&path).unwrap();
    fs::hard_link(&other, &path).unwrap();
    assert!(!Timings::at(&path).enabled());
    fs::remove_file(&path).unwrap();

    fs::File::create_new(&path).unwrap();
    let timings = Timings::at(&path);
    let original = dir.path().join("original");
    fs::rename(&path, &original).unwrap();
    symlink(&other, &path).unwrap();
    timings.report(false, true);
    assert_eq!(fs::read(other).unwrap(), b"keep");
    assert!(!fs::read(original).unwrap().is_empty());
}

#[tokio::test]
async fn profiling_appends_numeric_offsets_without_stream_contents_or_limit_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    fs::File::create_new(&path).unwrap();
    let quiet = Timings::at(&path);
    let output = read_stream(&[][..], Some(&quiet)).await.unwrap();
    assert!(output.is_empty());
    quiet.report(false, false);

    let timings = Timings::at(&path);
    timings.mark(Event::Acquire);
    let bytes = vec![255; STREAM_LIMIT];
    let exact = read_stream(&bytes[..], Some(&timings)).await.unwrap();
    assert_eq!(exact, bytes);
    let oversized = vec![1; STREAM_LIMIT + 1];
    assert!(read_stream(&oversized[..], Some(&timings)).await.is_err());
    timings.mark(Event::Exit);
    let result = TaskResult {
        code: 23,
        stdout: exact,
        stderr: b"private".to_vec(),
    };
    let task = ready(Ok(Ok(result.clone())));
    let worker = tokio::spawn(ready(Ok(())));
    let stop = AtomicBool::new(false);
    let outcome = settle(task, ready(Ok(())), None, Some(worker), &stop, &timings).await;
    timings.report(true, outcome.is_ok());
    assert_eq!(outcome.unwrap(), result);

    let rows = fs::read_to_string(path).unwrap();
    let offsets: Vec<Vec<i64>> = rows
        .lines()
        .map(|line| line.split(',').map(|n| n.parse().unwrap()).collect())
        .collect();
    assert_eq!(offsets.len(), 2);
    assert_eq!(offsets[0].len(), 10);
    assert_eq!(&offsets[0][..6], &[0, 0, -1, -1, -1, -1]);
    assert_eq!(offsets[0][7], -1);
    let row = &offsets[1];
    assert_eq!(row.len(), 10);
    assert!(row[8] <= row[9] && row[9] <= row[4]);
    assert_eq!(row[..2], [1, 1]);
    assert!(row[2..].iter().all(|&us| us >= 0));
    assert!(row[7] <= row[2] && row[2] <= row[3]);
    assert!(row[3] <= row[4] && row[4] <= row[6]);
    assert!(row[7] <= row[5] && row[5] <= row[6]);
}
