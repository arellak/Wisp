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

/// Never allow a spec to direct stats, process listing, or cgroup.kill at
/// another task, a shared parent, or a WSL utility VM cgroup.
pub fn cgroup(config: &[u8], id: &str) -> Result<PathBuf> {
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
    Ok(PathBuf::from("/sys/fs/cgroup")
        .join(crate::cgroup::CONTAINERS)
        .join(id))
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

pub struct Record {
    pub pid: u32,
    pub phase: Phase,
    pub io: Io,
    pub input_closed: bool,
    pub geometry: Option<(u16, u16)>,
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

    pub fn started(&mut self, pid: u32) -> Result<()> {
        self.require(Phase::Created)?;
        self.pid = pid;
        self.phase = Phase::Running;
        Ok(())
    }

    pub fn stopped(&mut self, exit: Exit) {
        if self.phase != Phase::Stopped {
            self.phase = Phase::Stopped;
            self.exit.send_replace(Some(exit));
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
        assert_eq!(leaf, PathBuf::from("/sys/fs/cgroup/wisp/containers/abc"));
        for id in [
            "", "-h", "../bin", "a/b", ".", "..", "a\nb", "abc;true", "a\\b",
        ] {
            assert!(check_id(id).is_err(), "{id:?}");
        }
        check_id("moby").unwrap();
        check_id(&"d".repeat(64)).unwrap();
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
