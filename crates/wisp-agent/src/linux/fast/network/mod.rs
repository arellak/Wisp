//! A task can reach one explicit TCP peer in the private Fast profile. Only
//! unbound, never-used networks enter the reserve. Neither the engine network
//! nor a previous task's namespace is ever passed to the OCI runtime.

mod bridge;
mod relay;

use std::{
    fs::File,
    io,
    os::fd::AsRawFd,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::task::{JoinHandle, spawn_blocking};

use self::relay::Relay;

enum Endpoint {
    Local(Arc<File>),
    Bridge(bridge::Bridge),
}

impl Endpoint {
    fn create(bridge: bool) -> io::Result<Self> {
        if bridge {
            bridge::create().map(Self::Bridge)
        } else {
            bridge::loopback().map(Arc::new).map(Self::Local)
        }
    }

    fn task(&self) -> &Arc<File> {
        match self {
            Self::Local(ns) => ns,
            Self::Bridge(link) => &link.task,
        }
    }

    fn peer(&self) -> &File {
        match self {
            Self::Local(ns) => ns,
            Self::Bridge(link) => &link.peer,
        }
    }

    fn destroy(self) -> io::Result<()> {
        match self {
            Self::Local(_) => Ok(()),
            Self::Bridge(link) => link.destroy(),
        }
    }
}

#[derive(Default)]
struct Spare(Mutex<Option<Endpoint>>);

impl Spare {
    fn lock(&self) -> io::Result<MutexGuard<'_, Option<Endpoint>>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("peer reserve poisoned"))
    }

    fn clear(&self) -> io::Result<()> {
        if let Some(endpoint) = self.lock()?.take() {
            endpoint.destroy()?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Pool {
    local: Spare,
    bridge: Spare,
}

impl Pool {
    pub(super) fn request(
        self: &Arc<Self>,
        port: u16,
        bridge: bool,
        fresh: bool,
        stop: Arc<AtomicBool>,
    ) -> Request {
        Request {
            pool: self.clone(),
            port,
            bridge,
            fresh,
            stop,
        }
    }

    // Only called by the cache's idle cleanup, on a blocking worker.
    pub(super) fn drain(&self) -> io::Result<()> {
        self.local.clear().and(self.bridge.clear())
    }
}

#[derive(Clone)]
pub(super) struct Request {
    pool: Arc<Pool>,
    port: u16,
    bridge: bool,
    fresh: bool,
    stop: Arc<AtomicBool>,
}

impl Request {
    fn spare(&self) -> &Spare {
        if self.bridge {
            &self.pool.bridge
        } else {
            &self.pool.local
        }
    }

    fn take(&self) -> io::Result<Endpoint> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("task service is stopping"));
        }
        if !self.fresh
            && let Some(endpoint) = self.spare().lock()?.take()
        {
            return Ok(endpoint);
        }
        Endpoint::create(self.bridge)
    }

    fn bind(&self) -> io::Result<(Endpoint, std::net::TcpListener)> {
        let endpoint = self.take()?;
        match relay::listen(endpoint.peer(), self.port) {
            Ok(listener) => Ok((endpoint, listener)),
            Err(error) => {
                if let Err(cleanup) = endpoint.destroy() {
                    self.stop.store(true, Ordering::Release);
                    return Err(io::Error::other(format!(
                        "peer bind failed ({error}), could not confirm cleanup ({cleanup})",
                    )));
                }
                Err(error)
            }
        }
    }

    pub(super) async fn acquire(self) -> io::Result<Lease> {
        if self.port == 0 {
            return Err(io::Error::other("peer port must be nonzero"));
        }
        let setup = self.clone();
        let (endpoint, listener) =
            spawn_blocking(move || setup.bind())
                .await
                .map_err(|error| {
                    self.stop.store(true, Ordering::Release);
                    io::Error::other(error)
                })??;
        let path = format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            endpoint.task().as_raw_fd(),
        );
        let relay = match Relay::start(listener, self.port) {
            Ok(relay) => relay,
            Err(error) => {
                if !matches!(spawn_blocking(move || endpoint.destroy()).await, Ok(Ok(()))) {
                    self.stop.store(true, Ordering::Release);
                    return Err(io::Error::other(format!(
                        "peer registration failed ({error}), could not confirm cleanup",
                    )));
                }
                return Err(error);
            }
        };
        Ok(Lease {
            request: self,
            path,
            endpoint,
            relay,
        })
    }
}

pub(super) struct Lease {
    request: Request,
    path: String,
    endpoint: Endpoint,
    relay: Relay,
}

impl Lease {
    // Keep the exact descriptor named in the OCI spec valid until crun
    // exits, even when the last process in its namespace has already died.
    pub(super) fn pin(&self) -> Arc<File> {
        self.endpoint.task().clone()
    }

    pub(super) fn is_bridge(&self) -> bool {
        self.request.bridge
    }

    pub(super) fn path(&self) -> String {
        self.path.clone()
    }

    pub(super) fn port(&self) -> u16 {
        self.request.port
    }

    pub(super) fn replenish(&self) -> Option<JoinHandle<io::Result<()>>> {
        if self.request.fresh {
            return None;
        }
        let request = self.request.clone();
        Some(spawn_blocking(move || {
            // Coalesce concurrent refills. The lock is used only on blocking workers.
            let mut slot = request.spare().lock()?;
            if slot.is_none() && !request.stop.load(Ordering::Acquire) {
                *slot = Some(Endpoint::create(request.bridge)?);
            }
            Ok(())
        }))
    }

    pub(super) async fn close(self) -> io::Result<()> {
        let closed = self.relay.close().await;
        let endpoint = self.endpoint;
        let removed = match endpoint {
            Endpoint::Local(_) => Ok(()),
            Endpoint::Bridge(_) => spawn_blocking(move || endpoint.destroy())
                .await
                .map_err(io::Error::other)?,
        };
        closed.and(removed)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::MetadataExt};

    use super::*;

    impl Pool {
        pub(in crate::linux::fast) fn poison_bridge_reserve(&self) {
            let _ = std::panic::catch_unwind(|| {
                let _lock = self.bridge.lock().unwrap();
                panic!("lost reserve worker");
            });
        }
    }

    #[tokio::test]
    async fn stopped_or_invalid_requests_do_not_consume_a_spare() {
        let pool = Arc::<Pool>::default();
        let stop = Arc::new(AtomicBool::new(true));
        let peer = pool.request(80, false, false, stop.clone());
        assert!(peer.acquire().await.is_err());
        stop.store(false, Ordering::Release);
        assert!(pool.request(0, true, false, stop).acquire().await.is_err());
        assert!(pool.local.lock().unwrap().is_none());
        assert!(pool.bridge.lock().unwrap().is_none());
    }

    #[tokio::test]
    #[ignore = "requires root and network namespaces in a disposable Fast guest"]
    async fn endpoints_are_single_use_and_a_fresh_request_preserves_the_spare() {
        let initial = fs::metadata("/proc/thread-self/ns/net").unwrap().ino();
        let pool = Arc::<Pool>::default();
        for bridge in [false, true] {
            let req = pool.request(18080, bridge, false, Arc::default());
            let first = req.clone().acquire().await.unwrap();
            let inode = |lease: &Lease| fs::metadata(lease.path()).unwrap().ino();
            assert_ne!(initial, inode(&first));
            first.replenish().unwrap().await.unwrap().unwrap();
            let spare_inode = || {
                req.spare()
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .task()
                    .metadata()
                    .unwrap()
                    .ino()
            };
            let ready = spare_inode();
            assert_ne!(ready, inode(&first));
            let fresh = pool
                .request(18080, bridge, true, Arc::default())
                .acquire()
                .await
                .unwrap();
            assert!(fresh.replenish().is_none());
            assert_ne!(inode(&fresh), ready);
            assert_ne!(inode(&first), inode(&fresh));
            assert_eq!(spare_inode(), ready);
            let second = req.clone().acquire().await.unwrap();
            assert_eq!(inode(&second), ready);
            assert!(req.spare().lock().unwrap().is_none());
            first.close().await.unwrap();
            fresh.close().await.unwrap();
            second.replenish().unwrap().await.unwrap().unwrap();
            second.close().await.unwrap();
            pool.drain().unwrap();
            assert!(req.spare().lock().unwrap().is_none());
            assert_eq!(
                initial,
                fs::metadata("/proc/thread-self/ns/net").unwrap().ino(),
            );
        }
    }
}
