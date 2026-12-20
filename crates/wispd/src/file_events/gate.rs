//! Holds a container start until the agent has pinned the container's drive bind sources. A
//! watcher that starts with the container would otherwise watch directories that are not
//! pinned yet and miss their changes (GH-74 TC-74-3).
//!
//! Only starts of containers with bind sources on Windows drives wait, and only while the bridge
//! runs. The relay asks before every start; the answer comes from the last container listing
//! or a targeted inspection. A container created through the relay since that listing is
//! unknown: it waits only if a create with drive binds went through shortly before.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tracing::debug;
use wisp_engine::{
    ApiRoute, Outcome, RequestRewriter, RewriteError,
    relay::{StartGate, StartHold},
    rewrite::ContainerStart,
};
use wisp_platform::wsl::SharedHostPaths;

use super::sources::{is_full_id, windows_path};

/// A start of an unknown container waits only this long after a create with drive binds.
const CREATE_WINDOW: Duration = Duration::from_secs(30);

/// A request to the bridge to pin a container's sources; `done` is answered once they are.
pub struct Hold {
    pub container: String,
    pub done: Option<oneshot::Sender<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Pass,
    /// A restart: no wait, but its sources stay pinned while it is stopped.
    Keep,
    Wait,
}

#[derive(Default)]
struct GateState {
    session: Option<mpsc::UnboundedSender<Hold>>,
    known: Known,
    drive_create: Option<Instant>,
}

/// What the last listing and subsequent inspections said, and what the agent has pinned.
#[derive(Default)]
pub struct Known {
    sources: HashMap<String, Vec<String>>,
    /// Full IDs only. An inspection cannot establish which names or prefixes are unique.
    inspected: HashMap<String, Vec<String>>,
    names: HashMap<String, String>,
    pinned: BTreeSet<String>,
}

impl Known {
    /// Docker's order: full ID, then name, then a unique ID prefix.
    pub fn resolve(&self, container: &str) -> Option<&str> {
        if let Some((id, _)) = self
            .sources
            .get_key_value(container)
            .or_else(|| self.inspected.get_key_value(container))
        {
            return Some(id);
        }
        if let Some(id) = self.names.get(container.trim_start_matches('/')) {
            return Some(id);
        }
        if is_full_id(container) || self.inspected.keys().any(|id| id.starts_with(container)) {
            return None;
        }
        let mut matches = self.sources.keys().filter(|id| id.starts_with(container));
        let id = matches.next()?;
        matches.next().is_none().then_some(id.as_str())
    }

    fn by_id(&self, id: &str) -> Option<&[String]> {
        self.sources
            .get(id)
            .or_else(|| self.inspected.get(id))
            .map(Vec::as_slice)
    }

    fn is_pinned(&self, source: &str) -> bool {
        self.pinned.contains(source)
            || source
                .match_indices('/')
                .any(|(i, _)| self.pinned.contains(&source[..i]))
    }

    fn decide(
        &self,
        start: &ContainerStart,
        drive_create: Option<Instant>,
        now: Instant,
    ) -> Decision {
        match self.resolve(&start.container) {
            Some(id) => {
                let sources = self.by_id(id).unwrap_or_default();
                if sources.is_empty() {
                    Decision::Pass
                } else if start.restart {
                    Decision::Keep
                } else if sources.iter().all(|source| self.is_pinned(source)) {
                    Decision::Pass
                } else {
                    Decision::Wait
                }
            }
            None if start.restart => Decision::Pass,
            None => {
                let recent = drive_create.is_some_and(|at| now.duration_since(at) < CREATE_WINDOW);
                if recent {
                    Decision::Wait
                } else {
                    Decision::Pass
                }
            }
        }
    }
}

/// Shared by the relay, which asks it before starts and tells it about creates, and the bridge,
/// which answers its holds.
#[derive(Clone, Default)]
pub struct BindGate {
    state: Arc<Mutex<GateState>>,
}

impl BindGate {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn open_session(&self, holds: mpsc::UnboundedSender<Hold>) {
        self.lock().session = Some(holds);
    }

    pub fn close_session(&self) {
        let mut state = self.lock();
        state.session = None;
        state.known = Known::default();
    }

    /// Records one listing: each container's ID, names and drive bind sources.
    pub fn listed(&self, containers: impl IntoIterator<Item = (String, Vec<String>, Vec<String>)>) {
        // Build and retire snapshots outside the lock taken on every relay start.
        let mut known = Known::default();
        for (id, names, sources) in containers {
            for name in names {
                known
                    .names
                    .insert(name.trim_start_matches('/').to_owned(), id.clone());
            }
            known.sources.insert(id, sources);
        }
        let mut state = self.lock();
        known.pinned = std::mem::take(&mut state.known.pinned);
        std::mem::swap(&mut state.known, &mut known);
    }

    pub fn pinned(&self, roots: impl IntoIterator<Item = String>) {
        let pinned = roots.into_iter().collect();
        self.lock().known.pinned = pinned;
    }

    /// Bind sources are immutable for a container ID. Names and prefixes can change
    /// between the start request and the bridge servicing it, so never resolve them here.
    pub fn known_sources(&self, id: &str) -> Option<Vec<String>> {
        self.lock().known.by_id(id).map(<[String]>::to_vec)
    }

    pub fn inspected(&self, id: &str, sources: Vec<String>) {
        self.lock().known.inspected.insert(id.to_owned(), sources);
    }

    /// Resolves a held container against the last listing.
    pub fn resolve(&self, container: &str) -> Option<String> {
        self.lock().known.resolve(container).map(str::to_owned)
    }

    pub fn known_without_drives(&self, container: &str) -> bool {
        let state = self.lock();
        state
            .known
            .resolve(container)
            .and_then(|id| state.known.by_id(id))
            .is_some_and(<[String]>::is_empty)
    }

    /// For the create hint, which only sees request bodies.
    pub fn create_rewriter(&self, host_paths: SharedHostPaths) -> CreateHint {
        CreateHint {
            gate: self.clone(),
            host_paths,
        }
    }
}

impl StartGate for BindGate {
    fn hold(&self, start: &ContainerStart) -> Option<StartHold> {
        let state = self.lock();
        let session = state.session.as_ref()?;
        let decision = state
            .known
            .decide(start, state.drive_create, Instant::now());
        match decision {
            Decision::Pass => None,
            Decision::Keep => {
                let _ = session.send(Hold {
                    container: start.container.clone(),
                    done: None,
                });
                None
            }
            Decision::Wait => {
                let (done, pinned) = oneshot::channel();
                session
                    .send(Hold {
                        container: start.container.clone(),
                        done: Some(done),
                    })
                    .ok()?;
                debug!(
                    container = %start.container,
                    "holding a container start until its bind sources are pinned",
                );
                Some(Box::pin(async move {
                    let _ = pinned.await;
                }))
            }
        }
    }
}

/// Notes creates whose bind sources lie on Windows drives. Runs after the path rewriter, so the
/// sources are already guest paths. It never changes the body.
pub struct CreateHint {
    gate: BindGate,
    host_paths: SharedHostPaths,
}

impl RequestRewriter for CreateHint {
    fn handles(&self, route: ApiRoute) -> bool {
        route == ApiRoute::ContainerCreate
    }

    fn rewrite(&self, _route: ApiRoute, body: &mut Value) -> Result<Outcome, RewriteError> {
        let mount_root = self.host_paths.get().root().as_str().to_owned();
        if has_drive_binds(body, &mount_root) {
            self.gate.lock().drive_create = Some(Instant::now());
        }
        Ok(Outcome::Unchanged)
    }
}

fn has_drive_binds(body: &Value, mount_root: &str) -> bool {
    let host = &body["HostConfig"];
    let binds = host["Binds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|bind| bind.split_once(':').map_or(bind, |(source, _)| source));
    let mounts = host["Mounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|mount| mount["Type"].as_str().is_none_or(|kind| kind == "bind"))
        .filter_map(|mount| mount["Source"].as_str());
    binds
        .chain(mounts)
        .any(|source| windows_path(source, mount_root).is_some())
}

#[cfg(all(test, windows))]
mod tests {
    use serde_json::json;

    use super::*;

    fn known() -> Known {
        let gate = BindGate::default();
        gate.listed([
            (
                "aaa111".to_owned(),
                vec!["/web".to_owned()],
                vec!["/mnt/c/src/app".to_owned()],
            ),
            ("aab222".to_owned(), vec!["/db".to_owned()], vec![]),
            (
                "bbb333".to_owned(),
                vec!["/nested".to_owned()],
                vec!["/mnt/c/src/app/web".to_owned()],
            ),
        ]);
        std::mem::take(&mut gate.lock().known)
    }

    fn start(container: &str) -> ContainerStart {
        ContainerStart {
            container: container.to_owned(),
            restart: false,
        }
    }

    #[test]
    fn containers_resolve_like_dockerd() {
        let known = known();
        assert_eq!(known.resolve("aaa111"), Some("aaa111"));
        assert_eq!(known.resolve("web"), Some("aaa111"));
        assert_eq!(known.resolve("/db"), Some("aab222"));
        assert_eq!(known.resolve("bb"), Some("bbb333"));
        assert_eq!(known.resolve("aa"), None, "an ambiguous prefix");
        assert_eq!(known.resolve("zzz"), None);
    }

    #[test]
    fn a_targeted_inspection_only_seeds_the_matching_id_until_the_next_listing() {
        let gate = BindGate::default();
        let id = "a".repeat(64);
        let other = "b".repeat(64);
        gate.listed([(other.clone(), vec!["/web".to_owned()], vec![])]);
        assert_eq!(gate.known_sources(&id), None);
        gate.inspected(&id, vec!["/mnt/c/app".to_owned()]);
        assert_eq!(gate.known_sources(&id).unwrap(), ["/mnt/c/app"]);
        assert_eq!(gate.known_sources(&other).unwrap(), Vec::<String>::new());
        assert_eq!(gate.known_sources("web"), None);
        assert_eq!(gate.known_sources("aaaa"), None);
        assert_eq!(gate.resolve("aaaa"), None, "it might be an unlisted name");
        assert_eq!(gate.resolve(&id).as_deref(), Some(id.as_str()));
        assert_eq!(gate.resolve("web").as_deref(), Some(other.as_str()));
        gate.listed([]);
        assert_eq!(gate.known_sources(&id), None);
        gate.inspected(&id, vec![]);
        gate.close_session();
        assert_eq!(gate.known_sources(&id), None);
    }

    #[test]
    fn only_starts_with_unpinned_drive_sources_wait() {
        let now = Instant::now();
        let mut known = known();
        assert_eq!(known.decide(&start("db"), None, now), Decision::Pass);
        assert_eq!(known.decide(&start("web"), None, now), Decision::Wait);
        assert_eq!(known.decide(&start("nested"), None, now), Decision::Wait);

        known.pinned.insert("/mnt/c/src/app".to_owned());
        assert_eq!(known.decide(&start("web"), None, now), Decision::Pass);
        assert_eq!(
            known.decide(&start("nested"), None, now),
            Decision::Pass,
            "a source inside a pinned one is pinned",
        );
        known.pinned = ["/mnt/c/src/ap".to_owned()].into();
        assert_eq!(known.decide(&start("web"), None, now), Decision::Wait);

        let restart = ContainerStart {
            container: "web".to_owned(),
            restart: true,
        };
        assert_eq!(known.decide(&restart, None, now), Decision::Keep);
    }

    #[test]
    fn an_unknown_container_waits_only_after_a_recent_drive_create() {
        let known = known();
        let now = Instant::now();
        assert_eq!(known.decide(&start("new"), None, now), Decision::Pass);
        assert_eq!(
            known.decide(&start("new"), Some(now - Duration::from_secs(1)), now),
            Decision::Wait,
        );
        assert_eq!(
            known.decide(&start("new"), Some(now - CREATE_WINDOW), now),
            Decision::Pass,
        );
    }

    #[tokio::test]
    async fn starts_pass_without_a_session_and_wait_for_the_bridge_with_one() {
        let gate = BindGate::default();
        gate.listed([(
            "aaa111".to_owned(),
            vec!["/web".to_owned()],
            vec!["/mnt/c/src".to_owned()],
        )]);
        assert!(gate.hold(&start("web")).is_none(), "the bridge is off");

        let (holds, mut held) = mpsc::unbounded_channel();
        gate.open_session(holds);
        gate.listed([(
            "aaa111".to_owned(),
            vec!["/web".to_owned()],
            vec!["/mnt/c/src".to_owned()],
        )]);
        let wait = gate.hold(&start("web")).expect("the start waits");
        let hold = held.try_recv().unwrap();
        assert_eq!(hold.container, "web");
        gate.pinned(["/mnt/c/src".to_owned()]);
        hold.done.unwrap().send(()).unwrap();
        wait.await;
        assert!(gate.hold(&start("web")).is_none(), "its sources are pinned");

        gate.close_session();
        assert!(gate.hold(&start("web")).is_none());
    }

    #[test]
    fn creates_with_drive_binds_are_noticed() {
        for (body, expected) in [
            (
                json!({"HostConfig": {"Binds": ["/mnt/c/src:/app:ro"]}}),
                true,
            ),
            (
                json!({"HostConfig": {"Mounts": [{"Type": "bind", "Source": "/mnt/d/x", "Target": "/x"}]}}),
                true,
            ),
            (
                json!({"HostConfig": {"Binds": ["data:/data", "/srv:/srv"]}}),
                false,
            ),
            (
                json!({"HostConfig": {"Mounts": [{"Type": "volume", "Source": "/mnt/c/x"}]}}),
                false,
            ),
            (json!({"Image": "alpine"}), false),
        ] {
            assert_eq!(has_drive_binds(&body, "/mnt/"), expected, "{body}");
        }
    }
}
