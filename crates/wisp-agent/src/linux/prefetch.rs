//! Reads the engine's binaries into the page cache while containerd and dockerd start.
//!
//! WSL detaches the distro's disk when it stops, so every start finds a cold page cache, and
//! the binaries would otherwise come in by page faults, a few pages at a time (GH-158). The
//! pages are charged to the agent's cgroup, so the engine's reclaim returns them later.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use tokio::{task::JoinSet, time::Instant};

use crate::log::Logger;

const FILES: [&str; 4] = [
    "/usr/local/bin/containerd",
    "/usr/local/bin/dockerd",
    "/usr/sbin/xtables-nft-multi",
    "/usr/sbin/nft",
];
const BUFFER: usize = 1 << 20;

/// Must run after the agent joined the engine's cgroup.
pub fn spawn(logger: Logger) {
    tokio::spawn(async move {
        let started = Instant::now();
        let mut reads = JoinSet::new();
        for path in FILES {
            reads.spawn_blocking(move || (path, read_through(Path::new(path))));
        }
        let mut bytes = 0;
        while let Some(read) = reads.join_next().await {
            match read {
                Ok((_, Ok(read))) => bytes += read,
                Ok((_, Err(e))) if e.kind() == io::ErrorKind::NotFound => {}
                Ok((path, Err(e))) => logger.warn(format!("cannot prefetch {path}: {e}")),
                Err(e) => logger.warn(format!("prefetch failed: {e}")),
            }
        }
        logger.info(format!(
            "read {} MiB of engine binaries into the page cache in {} ms",
            bytes >> 20,
            started.elapsed().as_millis(),
        ));
    });
}

fn read_through(path: &Path) -> io::Result<u64> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0; BUFFER];
    let mut total = 0;
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(total),
            Ok(read) => total += read as u64,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}
