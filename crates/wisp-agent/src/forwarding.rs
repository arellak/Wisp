//! The IP forwarding switches dockerd's iptables backend turns on itself and its nftables
//! backend only checks (GH-191). They belong to the agent's network namespace, on WSL the one
//! every distro shares; the agent writes the values the iptables backend would write.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub const PROC_SYS: &str = "/proc/sys";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Ipv4,
    Ipv6,
}

impl Family {
    /// The same switches, in the same order, as moby's `setupIPv4Forwarding` and
    /// `setupIPv6Forwarding`.
    pub fn switches(self) -> &'static [&'static str] {
        match self {
            Self::Ipv4 => &["net/ipv4/ip_forward"],
            Self::Ipv6 => &[
                "net/ipv6/conf/default/forwarding",
                "net/ipv6/conf/all/forwarding",
            ],
        }
    }

    fn root(self) -> &'static str {
        match self {
            Self::Ipv4 => "net/ipv4",
            Self::Ipv6 => "net/ipv6",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    AlreadyOn,
    Enabled(Vec<&'static str>),
    /// The kernel runs without this address family, e.g. with `ipv6.disable=1`.
    Unavailable,
}

#[derive(Debug, thiserror::Error)]
#[error("cannot {action} {}: {source}", path.display())]
pub struct ForwardingError {
    pub action: &'static str,
    pub path: PathBuf,
    #[source]
    pub source: io::Error,
}

pub fn enable(sys: &Path, family: Family) -> Result<Outcome, ForwardingError> {
    if !sys.join(family.root()).is_dir() {
        return Ok(Outcome::Unavailable);
    }
    let mut enabled = Vec::new();
    for switch in family.switches() {
        let path = sys.join(switch);
        let failed = |action| {
            let path = path.clone();
            move |source| ForwardingError {
                action,
                path,
                source,
            }
        };
        let current = fs::read_to_string(&path).map_err(failed("read"))?;
        if current.trim() == "1" {
            continue;
        }
        fs::write(&path, "1\n").map_err(failed("write"))?;
        enabled.push(*switch);
    }
    Ok(if enabled.is_empty() {
        Outcome::AlreadyOn
    } else {
        Outcome::Enabled(enabled)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sys(values: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (switch, value) in values {
            let path = dir.path().join(switch);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value).unwrap();
        }
        dir
    }

    fn read(dir: &Path, switch: &str) -> String {
        fs::read_to_string(dir.join(switch)).unwrap()
    }

    #[test]
    fn turns_on_every_switch_that_is_off() {
        let dir = sys(&[
            ("net/ipv4/ip_forward", "0\n"),
            ("net/ipv6/conf/default/forwarding", "0\n"),
            ("net/ipv6/conf/all/forwarding", "1\n"),
        ]);
        assert_eq!(
            enable(dir.path(), Family::Ipv6).unwrap(),
            Outcome::Enabled(vec!["net/ipv6/conf/default/forwarding"]),
        );
        assert_eq!(read(dir.path(), "net/ipv6/conf/default/forwarding"), "1\n");
        assert_eq!(read(dir.path(), "net/ipv4/ip_forward"), "0\n");
        assert_eq!(
            enable(dir.path(), Family::Ipv4).unwrap(),
            Outcome::Enabled(vec!["net/ipv4/ip_forward"]),
        );
        assert_eq!(read(dir.path(), "net/ipv4/ip_forward"), "1\n");
    }

    #[test]
    fn leaves_switches_that_are_on_alone() {
        let dir = sys(&[
            ("net/ipv6/conf/default/forwarding", "1\n"),
            ("net/ipv6/conf/all/forwarding", "1"),
        ]);
        assert_eq!(
            enable(dir.path(), Family::Ipv6).unwrap(),
            Outcome::AlreadyOn,
        );
    }

    #[test]
    fn a_kernel_without_ipv6_is_not_an_error() {
        let dir = sys(&[("net/ipv4/ip_forward", "1\n")]);
        assert_eq!(
            enable(dir.path(), Family::Ipv6).unwrap(),
            Outcome::Unavailable,
        );
    }

    #[test]
    fn a_missing_switch_names_its_path() {
        let dir = sys(&[("net/ipv6/conf/all/forwarding", "0\n")]);
        let error = enable(dir.path(), Family::Ipv6).unwrap_err();
        assert_eq!(error.action, "read");
        assert!(error.path.ends_with("net/ipv6/conf/default/forwarding"));
    }
}
