use std::{
    fs,
    net::{Ipv4Addr, UdpSocket},
    time::Duration,
};

use super::*;

fn caller() -> io::Result<u64> {
    Ok(fs::metadata("/proc/thread-self/ns/net")?.ino())
}

fn links(namespace: &File) -> io::Result<Vec<String>> {
    let ns = namespace.try_clone()?;
    worker(move || {
        enter(&ns)?;
        let devices = fs::read_to_string("/proc/thread-self/net/dev")?;
        let mut names: Vec<_> = devices
            .lines()
            .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim().to_owned()))
            .collect();
        names.sort_unstable();
        Ok(names)
    })
}

fn bind(namespace: &File, ip: [u8; 4], outside: [u8; 4]) -> io::Result<UdpSocket> {
    let ns = namespace.try_clone()?;
    worker(move || {
        enter(&ns)?;
        let _lo = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let error = probe.connect((Ipv4Addr::from(outside), 9)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENETUNREACH));
        let socket = UdpSocket::bind((Ipv4Addr::from(ip), 0))?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok(socket)
    })
}

fn send(from: &UdpSocket, to: &UdpSocket) -> io::Result<()> {
    assert_eq!(from.send_to(b"ping", to.local_addr()?)?, 4);
    let mut buffer = [0; 8];
    let (size, sender) = to.recv_from(&mut buffer)?;
    assert_eq!(sender, from.local_addr()?);
    assert_eq!(&buffer[..size], b"ping");
    Ok(())
}

#[test]
#[ignore = "requires root and network namespaces in a disposable fast WSL guest"]
fn loopback_is_fresh_and_has_only_the_peer_host_address() -> io::Result<()> {
    let original = caller()?;
    let first = loopback()?;
    let second = loopback()?;
    assert_ne!(first.metadata()?.ino(), second.metadata()?.ino());
    for ns in [first, second] {
        assert_ne!(ns.metadata()?.ino(), original);
        assert_eq!(links(&ns)?, ["lo"]);
        let a = bind(&ns, PEER_IP, TASK_IP)?;
        let b = bind(&ns, PEER_IP, TASK_IP)?;
        send(&a, &b)?;
    }
    assert_eq!(caller()?, original);
    Ok(())
}

#[test]
#[ignore = "requires root, bridge and veth in a disposable fast WSL guest"]
fn private_bridge_communicates_and_tears_down_while_both_namespaces_are_pinned() -> io::Result<()> {
    let original = caller()?;
    let link = create()?;
    let peer = link.peer.try_clone()?;
    let task = link.task.try_clone()?;
    assert_ne!(peer.metadata()?.ino(), original);
    assert_ne!(task.metadata()?.ino(), original);
    assert_ne!(peer.metadata()?.ino(), task.metadata()?.ino());
    assert_eq!(links(&peer)?, ["lo", BRIDGE, PORT]);
    assert_eq!(links(&task)?, [TASK, "lo"]);
    {
        let outside = [192, 0, 2, 4];
        let a = bind(&task, TASK_IP, outside)?;
        let b = bind(&peer, PEER_IP, outside)?;
        send(&a, &b)?;
        send(&b, &a)?;
    }
    link.destroy()?;
    assert_eq!(links(&task)?, ["lo"]);
    assert_eq!(links(&peer)?, ["lo"]);
    assert_eq!(caller()?, original);
    Ok(())
}

#[test]
#[ignore = "requires root, bridge and veth in a disposable fast WSL guest"]
fn teardown_rejects_a_different_private_network_before_deleting_links() -> io::Result<()> {
    let original = caller()?;
    let mut first = create()?;
    let second = create()?;
    first.peer = second.peer.try_clone()?;
    assert!(first.destroy().is_err());
    assert_eq!(links(&second.peer)?, ["lo", BRIDGE, PORT]);
    second.destroy()?;
    assert_eq!(caller()?, original);
    Ok(())
}
