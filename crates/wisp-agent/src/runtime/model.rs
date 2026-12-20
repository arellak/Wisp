//! State shared between request handling, child reaping and exit waiters.

use std::path::PathBuf;

use prost_types::Any;
use tokio::sync::watch;

use super::{
    rpc::{Error, Result},
    wire::{Deleted, Exit, Io, State},
};

/// Identifiers are used as single path components and positional runc
/// arguments. Reject options, separators, empty path components and traversal.
pub fn check_id(value: &str) -> Result<()> {
    if value.len() > 76
        || !value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(Error::invalid("invalid task, exec or namespace identifier"));
    }
    Ok(())
}

pub fn json(bytes: &[u8]) -> Result<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| Error::invalid(format!("invalid OCI JSON: {error}")))?;
    if !value.is_object() {
        return Err(Error::invalid("expected an OCI object"));
    }
    Ok(value)
}

pub struct Cgroup {
    pub path: PathBuf,
    pub private_pid: bool,
    pub isolated_delete: bool,
}

/// Never allow a spec to direct stats, process listing, or cgroup.kill at
/// another task, a shared parent, or a WSL utility VM cgroup.
pub fn cgroup(config: &[u8], id: &str) -> Result<Cgroup> {
    check_id(id)?;
    let spec = json(config)?;
    let path = spec
        .pointer("/linux/cgroupsPath")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| Error::invalid("missing OCI cgroupsPath"))?;
    let expected = format!("/{}/{id}", crate::cgroup::CONTAINERS);
    if path != expected {
        return Err(Error::invalid(format!(
            "Wisp tasks require cgroupsPath {expected}",
        )));
    }
    let private = |kind: &str| {
        let mut matches = spec["linux"]["namespaces"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|ns| ns["type"] == kind);
        matches
            .next()
            .is_some_and(|ns| ns.get("path").is_none_or(|path| path == ""))
            && matches.next().is_none()
    };
    let private_pid = private("pid");
    Ok(Cgroup {
        path: PathBuf::from("/sys/fs/cgroup")
            .join(crate::cgroup::CONTAINERS)
            .join(id),
        private_pid,
        // Hooks and host mounts must see the ordinary runtime environment.
        isolated_delete: private_pid
            && private("mount")
            && spec.get("hooks").is_none()
            && spec["linux"].get("intelRdt").is_none(),
    })
}

pub fn exec_spec(spec: Option<Any>, terminal: bool) -> Result<Vec<u8>> {
    let bytes = spec
        .ok_or_else(|| Error::invalid("missing exec process"))?
        .value;
    let process = json(&bytes)?;
    if process["terminal"].as_bool().unwrap_or(false) != terminal {
        return Err(Error::invalid(
            "exec terminal flag disagrees with OCI process",
        ));
    }
    if !process["args"]
        .as_array()
        .is_some_and(|args| !args.is_empty())
    {
        return Err(Error::invalid("missing exec command"));
    }
    Ok(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Created = 1,
    Running = 2,
    Stopped = 3,
    Paused = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delete {
    Force,
    Exited,
}

pub(super) fn empty_group(events: &str) -> bool {
    let mut empty = false;
    let mut unfrozen = false;
    for line in events.lines() {
        let mut fields = line.split_ascii_whitespace();
        match (fields.next(), fields.next(), fields.next()) {
            (Some("populated"), Some("0"), None) if !empty => empty = true,
            (Some("frozen"), Some("0"), None) if !unfrozen => unfrozen = true,
            (Some("populated" | "frozen"), _, _) => return false,
            (Some(_), Some(value), None) if value.parse::<u64>().is_ok() => {}
            _ => return false,
        }
    }
    empty && unfrozen
}

pub struct Record {
    pub pid: u32,
    pub phase: Phase,
    pub io: Io,
    pub input_closed: bool,
    pub geometry: Option<(u16, u16)>,
    launch: Option<u64>,
    reaped_running: bool,
    exit: watch::Sender<Option<Exit>>,
}

impl Record {
    pub fn new(pid: u32, io: Io) -> Self {
        Self {
            pid,
            phase: Phase::Created,
            io,
            input_closed: false,
            geometry: None,
            launch: None,
            reaped_running: false,
            exit: watch::channel(None).0,
        }
    }

    pub fn require(&self, phase: Phase) -> Result<()> {
        if self.phase != phase {
            return Err(Error::state(format!(
                "process is {:?}, expected {phase:?}",
                self.phase,
            )));
        }
        Ok(())
    }

    pub fn starting(&self) -> bool {
        self.launch.is_some()
    }

    pub fn reserve(&mut self, generation: u64) -> Result<()> {
        self.require(Phase::Created)?;
        if self.starting() {
            return Err(Error::state("process is already starting"));
        }
        self.launch = Some(generation);
        Ok(())
    }

    pub fn release(&mut self, generation: u64) -> Result<()> {
        if self.launch != Some(generation) {
            return Err(Error::internal("unexpected exec launch completion"));
        }
        self.launch = None;
        Ok(())
    }

    pub fn started(&mut self, pid: u32) -> Result<()> {
        self.require(Phase::Created)?;
        if self.starting() {
            return Err(Error::state("exec launch has not completed"));
        }
        self.pid = pid;
        self.phase = Phase::Running;
        Ok(())
    }

    pub fn stopped(&mut self, exit: Exit) {
        if self.phase != Phase::Stopped {
            self.reaped_running = self.phase == Phase::Running;
            self.phase = Phase::Stopped;
            self.exit.send_replace(Some(exit));
        }
    }

    pub fn deletion(&self, private_pid: bool, all_stopped: bool, events: Option<&str>) -> Delete {
        if self.reaped_running && private_pid && all_stopped && events.is_some_and(empty_group) {
            Delete::Exited
        } else {
            Delete::Force
        }
    }

    pub fn wait(&self) -> watch::Receiver<Option<Exit>> {
        self.exit.subscribe()
    }

    pub fn state(&self, id: &str, exec_id: &str, bundle: &str) -> State {
        let exit = self.exit.borrow().unwrap_or_default();
        State {
            id: id.into(),
            bundle: bundle.into(),
            pid: self.pid,
            status: self.phase as i32,
            stdin: self.io.stdin.clone(),
            stdout: self.io.stdout.clone(),
            stderr: self.io.stderr.clone(),
            terminal: self.io.terminal,
            exit_status: exit.exit_status,
            exited_at: exit.exited_at,
            exec_id: exec_id.into(),
        }
    }

    pub fn deleted(&self) -> Deleted {
        let exit = self.exit.borrow().unwrap_or_default();
        Deleted {
            pid: self.pid,
            exit_status: exit.exit_status,
            exited_at: exit.exited_at,
        }
    }
}

pub fn geometry(width: u32, height: u32) -> Result<(u16, u16)> {
    let dimension =
        |value| u16::try_from(value).map_err(|_| Error::invalid("invalid terminal size"));
    Ok((dimension(width)?, dimension(height)?))
}

#[cfg(test)]
mod tests {
    use super::super::events::now;
    use super::*;

    #[test]
    fn only_a_leaf_owned_by_this_task_is_accepted() {
        let spec = |path| {
            serde_json::to_vec(&serde_json::json!({"linux": {"cgroupsPath": path}})).unwrap()
        };
        for path in [
            "/",
            "/wisp",
            "/wisp/containers",
            "/wisp/containers/other",
            "/wisp/containers/../abc",
            "/wisp/containers/abc/..",
            "wisp/containers/abc",
        ] {
            assert!(cgroup(&spec(path), "abc").is_err(), "{path}");
        }
        let leaf = cgroup(&spec("/wisp/containers/abc"), "abc").unwrap();
        assert_eq!(
            leaf.path,
            PathBuf::from("/sys/fs/cgroup/wisp/containers/abc"),
        );
        assert!(!leaf.private_pid);
        for id in [
            "", "-h", "../bin", "a/b", ".", "..", "a\nb", "abc;true", "a\\b",
        ] {
            assert!(check_id(id).is_err(), "{id:?}");
        }
        check_id("moby").unwrap();
        check_id(&"d".repeat(64)).unwrap();
    }

    #[test]
    fn only_a_new_pid_namespace_allows_ordinary_cleanup() {
        let private = |namespaces| {
            let config = serde_json::json!({
                "linux": {
                    "cgroupsPath": "/wisp/containers/abc",
                    "namespaces": namespaces,
                },
            });
            cgroup(config.to_string().as_bytes(), "abc")
                .unwrap()
                .private_pid
        };
        assert!(private(
            serde_json::json!([{"type":"mount"}, {"type":"pid"}])
        ));
        assert!(private(serde_json::json!([{"type":"pid", "path":""}])));
        for shared in [
            serde_json::json!([]),
            serde_json::json!([{"type":"mount"}]),
            serde_json::json!([{"type":"pid", "path":"/proc/42/ns/pid"}]),
            serde_json::json!([{"type":"pid"}, {"type":"pid"}]),
            serde_json::json!([{"type":"pid", "path":null}]),
        ] {
            assert!(!private(shared));
        }
    }

    #[test]
    fn isolated_cleanup_requires_private_namespaces_and_no_hooks_or_rdt() {
        let mut config = serde_json::json!({
            "linux": {
                "cgroupsPath": "/wisp/containers/abc",
                "namespaces": [{"type":"mount"}, {"type":"pid"}],
            },
        });
        let eligible = |config: &serde_json::Value| {
            cgroup(config.to_string().as_bytes(), "abc")
                .unwrap()
                .isolated_delete
        };
        assert!(eligible(&config));
        for kind in ["prestart", "poststop", "unknown"] {
            let mut hooked = config.clone();
            hooked["hooks"][kind] = serde_json::json!([{"path": "/bin/true"}]);
            assert!(!eligible(&hooked));
        }
        for index in [0, 1] {
            let mut shared = config.clone();
            shared["linux"]["namespaces"][index]["path"] = "/proc/42/ns/shared".into();
            assert!(!eligible(&shared));
        }
        config["linux"]["intelRdt"] = serde_json::json!({});
        assert!(!eligible(&config));
    }

    #[test]
    fn ordinary_delete_requires_a_running_init_reaped_in_an_empty_private_group() {
        let mut init = Record::new(54, Io::default());
        let empty = Some("populated 0\nfrozen 0\n");
        assert_eq!(init.deletion(true, true, empty), Delete::Force);
        init.started(54).unwrap();
        assert_eq!(init.deletion(true, true, empty), Delete::Force);
        init.stopped(Exit::default());
        assert_eq!(init.deletion(true, true, empty), Delete::Exited);
        assert_eq!(init.deletion(false, true, empty), Delete::Force);
        assert_eq!(init.deletion(true, false, empty), Delete::Force);
        for events in [
            None,
            Some(""),
            Some("frozen 0\n"),
            Some("populated 1\nfrozen 0\n"),
            Some("populated 0\nfrozen 1\n"),
            Some("populated 0\npopulated 0\nfrozen 0\n"),
            Some("populated 0 1\nfrozen 0\n"),
            Some("populated 0\nfrozen unknown\n"),
        ] {
            assert_eq!(init.deletion(true, true, events), Delete::Force);
        }
        for phase in [Phase::Created, Phase::Paused] {
            let mut init = Record::new(54, Io::default());
            init.phase = phase;
            init.stopped(Exit::default());
            assert_eq!(init.deletion(true, true, empty), Delete::Force);
        }
    }

    #[test]
    fn exec_reservation_is_exclusive_until_its_own_launch_returns() {
        let mut process = Record::new(0, Io::default());
        process.reserve(5).unwrap();
        assert!(process.reserve(6).is_err());
        assert!(process.started(42).is_err());
        assert!(process.release(6).is_err());
        assert_eq!(process.state("a", "b", "/bundle").status, 1);
        assert!(process.starting());
        process.release(5).unwrap();
        process.started(54).unwrap();
        assert!(!process.starting());
        assert!(process.reserve(7).is_err());
        assert_eq!(process.state("a", "b", "/bundle").pid, 54);
    }

    #[tokio::test]
    async fn waiters_before_start_and_after_exit_observe_the_same_result_even_after_delete() {
        let mut process = Record::new(0, Io::default());
        let mut early = process.wait();
        process.started(54).unwrap();
        assert!(process.started(55).is_err());
        let exit = Exit {
            exit_status: 37,
            exited_at: Some(now()),
        };
        process.stopped(exit);
        process.stopped(Exit::default());
        let late = process.wait();
        let state = process.state("a", "b", "/bundle");
        assert_eq!(state.status, 3);
        assert_eq!(state.pid, 54);
        assert_eq!(state.exited_at, exit.exited_at);
        assert_eq!(process.deleted().exit_status, 37);
        drop(process);
        early.changed().await.unwrap();
        assert_eq!(*early.borrow(), Some(exit));
        assert_eq!(*late.borrow(), Some(exit));
    }

    #[test]
    fn validates_but_does_not_rewrite_the_oci_process() {
        let bytes =
            br#"{ "args": ["/bin/true"], "env": ["V=space quote'"], "user": {"uid": 1001} }"#;
        let spec = Any {
            value: bytes.to_vec(),
            ..Default::default()
        };
        assert_eq!(exec_spec(Some(spec.clone()), false).unwrap(), bytes);
        assert!(exec_spec(Some(spec), true).is_err());
        assert_eq!(geometry(132, 40).unwrap(), (132, 40));
        assert!(geometry(u32::MAX, 1).is_err());
    }
}
