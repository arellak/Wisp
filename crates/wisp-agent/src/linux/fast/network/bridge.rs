//! Network namespaces live only as long as their file and socket references.
//! Never unshare or setns on a reusable agent thread.
#![allow(unsafe_code)]

mod netlink;
#[cfg(test)]
mod tests;

use std::{fs::File, io, os::fd::AsFd, os::unix::fs::MetadataExt, sync::Arc, thread};

use rustix::thread::{LinkNameSpaceType, UnshareFlags, move_into_link_name_space, unshare_unsafe};

use netlink::Route;

const BRIDGE: &str = "wisp-br";
const PORT: &str = "wisp-port";
const TASK: &str = "eth0";
const PEER_IP: [u8; 4] = [192, 0, 2, 1];
const TASK_IP: [u8; 4] = [192, 0, 2, 2];

pub(super) struct Bridge {
    pub task: Arc<File>,
    pub peer: File,
    task_inode: u64,
    peer_inode: u64,
    bridge: u32,
    port: u32,
    eth: u32,
}

fn worker<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    thread::Builder::new()
        .name("wisp-net".into())
        .spawn(work)?
        .join()
        .map_err(|_| io::Error::other("network namespace worker failed"))?
}

fn fresh() -> io::Result<(File, Route, u32)> {
    // SAFETY: this disposable thread keeps the shared descriptor table.
    unsafe { unshare_unsafe(UnshareFlags::NEWNET) }?;
    let namespace = File::open("/proc/thread-self/ns/net")?;
    let mut route = Route::open()?;
    let lo = route.up("lo")?;
    Ok((namespace, route, lo))
}

pub(super) fn loopback() -> io::Result<File> {
    worker(|| {
        let (namespace, mut route, lo) = fresh()?;
        route.address(lo, PEER_IP, 32, libc::RT_SCOPE_HOST)?;
        Ok(namespace)
    })
}

pub(super) fn create() -> io::Result<Bridge> {
    worker(|| {
        // Each route socket stays attached to the namespace where it was
        // opened, even after this thread creates the other namespace.
        let (task, mut task_links, _) = fresh()?;
        let (peer, mut peer_links, _) = fresh()?;
        let bridge = peer_links.bridge()?;
        let port = peer_links.port(bridge, &task)?;
        let eth = task_links.up(TASK)?;
        peer_links.address(bridge, PEER_IP, 30, libc::RT_SCOPE_UNIVERSE)?;
        task_links.address(eth, TASK_IP, 30, libc::RT_SCOPE_UNIVERSE)?;
        Ok(Bridge {
            task_inode: task.metadata()?.ino(),
            peer_inode: peer.metadata()?.ino(),
            task: Arc::new(task),
            peer,
            bridge,
            port,
            eth,
        })
    })
}

fn enter(namespace: &File) -> io::Result<()> {
    move_into_link_name_space(namespace.as_fd(), Some(LinkNameSpaceType::Network))?;
    Ok(())
}

impl Bridge {
    pub(super) fn destroy(self) -> io::Result<()> {
        worker(move || {
            // Only the original private peer may receive a group deletion.
            if self.peer.metadata()?.ino() != self.peer_inode
                || self.task.metadata()?.ino() != self.task_inode
            {
                return Err(io::Error::other("private bridge namespace changed"));
            }
            enter(&self.peer)?;
            let mut peer = Route::open()?;
            peer.delete_links()?;
            peer.verify_absent(self.port)?;
            peer.verify_absent(self.bridge)?;
            enter(&self.task)?;
            Route::open()?.verify_absent(self.eth)
        })
    }
}
