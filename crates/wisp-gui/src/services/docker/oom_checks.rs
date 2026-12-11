//! `State.OOMKilled` for the container list, which lacks it. Exit code 137 also comes from
//! `docker kill` and stop timeouts, so there can be many candidates.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Mutex, PoisonError},
};

use futures_util::{StreamExt, stream};

use crate::state::resources::Container;

pub const INSPECT_CONCURRENCY: usize = 4;

/// What one `inspect` said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OomCheck {
    pub finished_at: Option<String>,
    pub oom_killed: bool,
}

/// Remembers the answers per container id together with their `FinishedAt`.
#[derive(Debug, Default)]
pub struct OomChecks {
    known: Mutex<HashMap<String, OomCheck>>,
}

/// A process killed for memory exits with SIGKILL, so the status reads `Exited (137) ...`.
pub fn maybe_oom_killed(status: &str) -> bool {
    status.starts_with("Exited (137)")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listing {
    /// Every container: answers from earlier lists are reused.
    Full,
    /// The containers of a Docker event: a container that ran again since its last check has a
    /// new `FinishedAt`, so these are inspected again.
    Refresh,
}

impl OomChecks {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, OomCheck>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets `oom_killed`, with at most [`INSPECT_CONCURRENCY`] inspects at a time. A failed
    /// inspect counts as not killed and is tried again with the next list.
    pub async fn resolve<F, Fut>(&self, containers: &mut [Container], listing: Listing, inspect: F)
    where
        F: Fn(String) -> Fut,
        Fut: Future<Output = Option<OomCheck>>,
    {
        let wanted: Vec<String> = {
            let known = self.lock();
            containers
                .iter()
                .filter(|c| maybe_oom_killed(&c.status))
                .filter(|c| listing == Listing::Refresh || !known.contains_key(&c.id))
                .map(|c| c.id.clone())
                .collect()
        };
        let answers: Vec<(String, Option<OomCheck>)> = stream::iter(wanted)
            .map(|id| {
                let check = inspect(id.clone());
                async move { (id, check.await) }
            })
            .buffer_unordered(INSPECT_CONCURRENCY)
            .collect()
            .await;
        let mut known = self.lock();
        for (id, check) in answers {
            match check {
                Some(check) => {
                    known.insert(id, check);
                }
                None => {
                    known.remove(&id);
                }
            }
        }
        if listing == Listing::Full {
            known.retain(|id, _| {
                containers
                    .iter()
                    .any(|c| &c.id == id && maybe_oom_killed(&c.status))
            });
        }
        for container in containers {
            container.oom_killed = maybe_oom_killed(&container.status)
                && known
                    .get(&container.id)
                    .is_some_and(|check| check.oom_killed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use super::*;
    use crate::state::resources::ContainerState;

    fn container(id: usize, status: &str) -> Container {
        Container {
            id: format!("c{id}"),
            name: format!("n{id}"),
            image: "alpine".to_owned(),
            image_id: "sha256:1".to_owned(),
            state: ContainerState::Exited,
            oom_killed: false,
            status: status.to_owned(),
            created: 0,
            ports: Vec::new(),
            compose: None,
        }
    }

    #[derive(Default)]
    struct Inspector {
        running: AtomicUsize,
        peak: AtomicUsize,
        calls: AtomicUsize,
    }

    impl Inspector {
        async fn inspect(&self, id: String, finished_at: &str) -> Option<OomCheck> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            Some(OomCheck {
                finished_at: Some(finished_at.to_owned()),
                oom_killed: id.ends_with('7'),
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn many_killed_containers_are_inspected_four_at_a_time_and_once() {
        let checks = OomChecks::default();
        let inspector = Inspector::default();
        let mut containers: Vec<Container> = (0..300)
            .map(|i| container(i, "Exited (137) 2 minutes ago"))
            .chain([container(1000, "Exited (0) 1 minute ago")])
            .collect();
        checks
            .resolve(&mut containers, Listing::Full, |id| {
                inspector.inspect(id, "2026-12-11T10:00:00Z")
            })
            .await;
        assert_eq!(inspector.calls.load(Ordering::SeqCst), 300);
        assert_eq!(inspector.peak.load(Ordering::SeqCst), INSPECT_CONCURRENCY);
        assert_eq!(containers.iter().filter(|c| c.oom_killed).count(), 30);
        assert!(!containers[300].oom_killed);

        let mut again = containers.clone();
        again.iter_mut().for_each(|c| c.oom_killed = false);
        checks
            .resolve(&mut again, Listing::Full, |id| {
                inspector.inspect(id, "2026-12-11T10:00:00Z")
            })
            .await;
        assert_eq!(
            inspector.calls.load(Ordering::SeqCst),
            300,
            "a repeated list does not inspect again",
        );
        assert_eq!(again, containers);
    }

    #[tokio::test(start_paused = true)]
    async fn a_container_that_ran_again_is_inspected_again() {
        let checks = OomChecks::default();
        let inspector = Inspector::default();
        let mut listed = vec![container(7, "Exited (137) 1 minute ago")];
        checks
            .resolve(&mut listed, Listing::Full, |id| {
                inspector.inspect(id, "2026-12-11T10:00:00Z")
            })
            .await;
        assert!(listed[0].oom_killed);
        checks
            .resolve(&mut listed, Listing::Refresh, |_| async {
                Some(OomCheck {
                    finished_at: Some("2026-12-11T11:00:00Z".to_owned()),
                    oom_killed: false,
                })
            })
            .await;
        assert!(!listed[0].oom_killed, "killed by `docker kill` this time");
        assert_eq!(
            checks.lock()["c7"].finished_at.as_deref(),
            Some("2026-12-11T11:00:00Z"),
        );
        let mut restarted = vec![container(7, "Up 3 seconds")];
        checks
            .resolve(&mut restarted, Listing::Full, |_| async { None })
            .await;
        assert!(
            checks.lock().is_empty(),
            "running containers leave the cache"
        );
    }
}
