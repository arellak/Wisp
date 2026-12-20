//! containerd launches a short-lived "start" helper in the bundle directory.
//! It passes both Go-style flags and (from containerd 2.3) a protobuf on stdin.

use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

use prost::Message;
use sha2::{Digest, Sha256};

use super::{
    model,
    rpc::{Error, Result},
    wire::Bootstrap,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Version,
    Info,
    Start,
    Serve,
    Delete,
}

impl FromStr for Action {
    type Err = Error;

    fn from_str(action: &str) -> Result<Self> {
        match action {
            "-v" | "-version" | "--version" => Ok(Self::Version),
            "-info" | "--info" => Ok(Self::Info),
            "start" => Ok(Self::Start),
            "serve" => Ok(Self::Serve),
            "delete" => Ok(Self::Delete),
            _ => Err(Error::invalid("unknown runtime action")),
        }
    }
}

#[derive(Debug)]
pub struct Args {
    pub action: Action,
    pub crun: bool,
    pub namespace: String,
    pub id: String,
    pub bundle: Option<PathBuf>,
}

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut args = args.into_iter();
        let program = args
            .next()
            .ok_or_else(|| Error::invalid("missing runtime program"))?;
        // The Fast bundle installs the same binary under both names. A
        // re-exec through /proc/self/exe can lose the name, so the worker
        // and older launchers can also select crun explicitly.
        let crun_alias = Path::new(&program)
            .file_name()
            .is_some_and(|name| name == "containerd-shim-wisp-crun-v2");
        let mut namespace = String::new();
        let mut id = String::new();
        let mut action = None;
        let mut bundle = None;
        let mut crun = false;
        while let Some(flag) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| Error::invalid("missing runtime argument"))
            };
            match flag.as_str() {
                "-namespace" => namespace = value()?,
                "-id" => id = value()?,
                "-bundle" => bundle = Some(PathBuf::from(value()?)),
                "-address" | "-publish-binary" => {
                    value()?;
                }
                "-debug" => {}
                "--crun" if !crun => crun = true,
                _ if action.is_none() => action = Some(flag.parse()?),
                _ => return Err(Error::invalid("unexpected runtime argument")),
            }
        }
        let action = action.ok_or_else(|| Error::invalid("missing runtime action"))?;
        if !matches!(action, Action::Info | Action::Version) {
            model::check_id(&namespace)?;
            model::check_id(&id)?;
        }
        Ok(Self {
            action,
            crun: crun_alias || crun,
            namespace,
            id,
            bundle,
        })
    }

    pub fn key(&self) -> String {
        let prefix = if self.crun { "crun\0" } else { "" };
        Sha256::digest(format!("{prefix}{}\0{}", self.namespace, self.id).as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn events(&self, input: &[u8], fallback: Option<String>) -> Result<String> {
        let bootstrap = Bootstrap::decode(input)?;
        if !input.is_empty()
            && (bootstrap.instance_id != self.id || bootstrap.namespace != self.namespace)
        {
            return Err(Error::invalid(
                "bootstrap identity differs from command line",
            ));
        }
        let address = if bootstrap.events.is_empty() {
            fallback.ok_or_else(|| Error::invalid("missing event address"))?
        } else {
            bootstrap.events
        };
        let address = address.strip_prefix("unix://").unwrap_or(&address);
        if !address.starts_with('/') || address.contains('\0') {
            return Err(Error::invalid(
                "expected a Unix socket for containerd events",
            ));
        }
        Ok(address.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args> {
        Args::parse(
            std::iter::once("containerd-shim-wisp-v2")
                .chain(args.iter().copied())
                .map(str::to_owned),
        )
    }

    #[test]
    fn direct_crun_entry_point_matches_the_legacy_launcher_and_worker() {
        let direct = |program: &str, action: &str| {
            Args::parse([program, "-namespace", "moby", "-id", "abc", action].map(str::to_owned))
        };
        let alias = "/usr/local/bin/containerd-shim-wisp-crun-v2";
        for action in ["start", "serve", "delete", "--version", "-info"] {
            let named = direct(alias, action).unwrap();
            let legacy = parse(&["--crun", "-namespace", "moby", "-id", "abc", action]).unwrap();
            assert!(named.crun);
            assert_eq!(named.key(), legacy.key());
            assert!(direct("containerd-shim-wisp-crun-v2", action).unwrap().crun);
            assert!(
                !direct("containerd-shim-wisp-crun-v2.old", action)
                    .unwrap()
                    .crun,
            );
        }
        assert!(
            Args::parse([alias, "--crun", "--version"].map(str::to_owned))
                .unwrap()
                .crun,
        );
        assert!(Args::parse([alias, "--crun", "--crun", "--version"].map(str::to_owned)).is_err());
        assert!(
            Args::parse([alias, "--crun=/tmp/custom", "--version"].map(str::to_owned)).is_err(),
        );
    }

    #[test]
    fn alternate_oci_runtime_is_fixed_for_start_worker_and_recovery() {
        let original = parse(&["-namespace", "moby", "-id", "abc", "start"]).unwrap();
        assert!(!original.crun);
        let mut keys = std::collections::BTreeSet::new();
        for action in ["start", "serve", "delete"] {
            let args = parse(&["--crun", "-namespace", "moby", "-id", "abc", action]).unwrap();
            assert!(args.crun);
            assert_ne!(args.key(), original.key());
            keys.insert(args.key());
        }
        assert_eq!(keys.len(), 1);
        assert!(parse(&["--crun", "--crun", "--version"]).is_err());
        assert!(parse(&["--crun=/tmp/custom", "--version"]).is_err());
    }

    #[test]
    fn validates_both_bootstrap_transports_and_separates_namespaces() {
        let args = parse(&[
            "-namespace",
            "moby",
            "-address",
            "/run/grpc",
            "-publish-binary",
            "containerd",
            "-id",
            "abc",
            "-debug",
            "start",
        ])
        .unwrap();
        assert_eq!(args.action, Action::Start);
        assert_eq!(
            args.events(&[], Some("/run/legacy".into())).unwrap(),
            "/run/legacy",
        );
        let mut config = Bootstrap {
            instance_id: "abc".into(),
            namespace: "moby".into(),
            events: "unix:///run/events".into(),
        };
        assert_eq!(
            args.events(&config.encode_to_vec(), None).unwrap(),
            "/run/events",
        );
        config.namespace = "other".into();
        assert!(args.events(&config.encode_to_vec(), None).is_err());
        let other = parse(&["-namespace", "other", "-id", "abc", "delete"]).unwrap();
        assert_ne!(args.key(), other.key());
        assert_eq!(args.key().len(), 64);
        assert!(parse(&["-id", "a", "-namespace", "../escape", "start"]).is_err());
        assert!(parse(&["-id", "-x", "-namespace", "moby", "delete"]).is_err());
        assert!(parse(&["-info"]).is_ok());
        assert!(parse(&["--version"]).is_ok());
    }
}
