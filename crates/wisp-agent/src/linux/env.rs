//! Prepares the guest before the engine starts: mounts, runtime directories, iptables.

use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use tokio::process::Command;
use wisp_agent_proto::daemon::FirewallBackend;

use crate::{
    forwarding::{self, Family, ForwardingError, Outcome, PROC_SYS},
    log::Logger,
    mountinfo,
};

pub const DOCKER_CONFIG_DIR: &str = "/etc/docker";

#[derive(Debug, thiserror::Error)]
pub enum EnvError {
    #[error("{path} is a {found} mount, but the engine needs cgroup v2")]
    NotCgroup2 { path: PathBuf, found: String },
    #[error("cannot {action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("mount {target} failed: {detail}")]
    Mount { target: String, detail: String },
}

fn io_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> EnvError {
    let path = path.to_path_buf();
    move |source| EnvError::Io {
        action,
        path,
        source,
    }
}

pub async fn prepare(
    logger: &Logger,
    cgroup_root: &Path,
    firewall: FirewallBackend,
) -> Result<(), EnvError> {
    let mountinfo_path = Path::new("/proc/self/mountinfo");
    let mounts = fs::read_to_string(mountinfo_path).map_err(io_error("read", mountinfo_path))?;
    let cgroup_point = cgroup_root.to_string_lossy();
    match mountinfo::fs_type(&mounts, &cgroup_point) {
        Some("cgroup2") => {}
        Some(other) => {
            return Err(EnvError::NotCgroup2 {
                path: cgroup_root.to_path_buf(),
                found: other.to_owned(),
            });
        }
        None => {
            fs::create_dir_all(cgroup_root).map_err(io_error("create", cgroup_root))?;
            mount("cgroup2", "cgroup2", &cgroup_point, "nsdelegate").await?;
            logger.info(format!("mounted cgroup2 at {cgroup_point}"));
        }
    }
    if mountinfo::fs_type(&mounts, "/run").is_none() {
        mount("tmpfs", "tmpfs", "/run", "mode=755,nosuid,nodev").await?;
        logger.info("mounted tmpfs at /run");
    }
    create_dir(Path::new(DOCKER_CONFIG_DIR), 0o755)?;
    create_dir(Path::new("/tmp"), 0o1777)?;
    let var_run = Path::new("/var/run");
    if !var_run.exists() {
        std::os::unix::fs::symlink("/run", var_run).map_err(io_error("link", var_run))?;
    }
    tokio::spawn(check_firewall(logger.clone(), firewall));
    tokio::spawn(mirrored_loopback(
        logger.clone(),
        firewall,
        Path::new(MIRRORED_LOOPBACK).exists(),
    ));
    Ok(())
}

/// WSL's mirrored mode delivers a connection to Windows `127.0.0.1` through this interface,
/// still addressed to and from `127.0.0.1`.
const MIRRORED_LOOPBACK: &str = "/sys/class/net/loopback0";

/// Docker's NAT rule would send such a connection to the container with a loopback source the
/// reply cannot return to, so it times out; skipping NAT lets docker-proxy, which listens on the
/// published port, take it as in NAT mode. Docker also drops traffic to a `127.0.0.1` publish
/// that arrives anywhere but `lo`; only Windows itself sends on `loopback0` (GH-281).
const LOOPBACK_RULES: [(&str, [&str; 7]); 2] = [
    (
        "nat",
        [
            "PREROUTING",
            "-i",
            "loopback0",
            "-d",
            "127.0.0.0/8",
            "-j",
            "RETURN",
        ],
    ),
    (
        "raw",
        [
            "PREROUTING",
            "-i",
            "loopback0",
            "-d",
            "127.0.0.0/8",
            "-j",
            "ACCEPT",
        ],
    ),
];

#[derive(Debug, PartialEq, Eq)]
enum LoopbackPlan {
    NotMirrored,
    Iptables,
    NftablesUnsupported,
}

fn loopback_plan(firewall: FirewallBackend, mirrored: bool) -> LoopbackPlan {
    match (mirrored, firewall) {
        (false, _) => LoopbackPlan::NotMirrored,
        (true, FirewallBackend::Iptables) => LoopbackPlan::Iptables,
        (true, FirewallBackend::Nftables) => LoopbackPlan::NftablesUnsupported,
    }
}

async fn mirrored_loopback(logger: Logger, firewall: FirewallBackend, mirrored: bool) {
    match loopback_plan(firewall, mirrored) {
        LoopbackPlan::NotMirrored => {}
        LoopbackPlan::NftablesUnsupported => logger.warn(
            "mirrored networking with dockerd's nftables backend: ports published on Windows \
             127.0.0.1 are not reachable; use the default iptables backend",
        ),
        LoopbackPlan::Iptables => {
            for (table, rule) in LOOPBACK_RULES {
                add_rule(&logger, table, &rule).await;
            }
        }
    }
}

fn create_dir(path: &Path, mode: u32) -> Result<(), EnvError> {
    if path.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(path).map_err(io_error("create", path))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(io_error("chmod", path))
}

async fn mount(fs_type: &str, source: &str, target: &str, options: &str) -> Result<(), EnvError> {
    let output = Command::new("mount")
        .args(["-t", fs_type, "-o", options, source, target])
        .output()
        .await
        .map_err(|e| EnvError::Mount {
            target: target.to_owned(),
            detail: e.to_string(),
        })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(EnvError::Mount {
            target: target.to_owned(),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// For dockerd's nftables backend, which checks IPv4 forwarding but leaves it to the host.
pub fn enable_ipv4_forwarding(logger: &Logger) -> Result<(), ForwardingError> {
    if let Outcome::Enabled(_) = forwarding::enable(Path::new(PROC_SYS), Family::Ipv4)? {
        logger.info("enabled IPv4 forwarding for dockerd's nftables firewall backend");
    }
    Ok(())
}

/// Only IPv6 networks need it, so a failure is a warning: the engine and IPv4 networks work.
pub fn enable_ipv6_forwarding(logger: &Logger) {
    match forwarding::enable(Path::new(PROC_SYS), Family::Ipv6) {
        Ok(Outcome::Enabled(_)) => {
            logger.info("enabled IPv6 forwarding for dockerd's nftables firewall backend");
        }
        Ok(Outcome::AlreadyOn) => {}
        Ok(Outcome::Unavailable) => {
            logger.info("the kernel has no IPv6; IPv6 networks are unavailable");
        }
        Err(e) => logger.warn(format!(
            "{e}; IPv6 networks fail with dockerd's nftables firewall backend",
        )),
    }
}

/// Only a warning, so it runs beside the engine start instead of before it.
async fn check_firewall(logger: Logger, firewall: FirewallBackend) {
    match firewall {
        FirewallBackend::Iptables => check_iptables(&logger).await,
        FirewallBackend::Nftables => check_nft(&logger).await,
    }
}

async fn check_nft(logger: &Logger) {
    match Command::new("nft").arg("--version").output().await {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            logger.info(format!("firewall backend: nftables, {version}"));
        }
        Ok(output) => logger.warn(format!(
            "`nft --version` failed ({}); dockerd's nftables backend needs it",
            output.status,
        )),
        Err(e) => logger.warn(format!(
            "nft is missing ({e}); dockerd's nftables backend cannot start",
        )),
    }
}

/// dockerd uses whichever `iptables` is on PATH; the distro ships the nft variant (ADR-010).
async fn check_iptables(logger: &Logger) {
    match Command::new("iptables").arg("-V").output().await {
        Ok(output) => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if version.contains("nf_tables") {
                logger.info(format!("firewall backend: iptables, {version}"));
            } else {
                logger.warn(format!(
                    "iptables is not the nf_tables variant ({version}); container networking may fail",
                ));
            }
        }
        Err(e) => logger.warn(format!("iptables is missing: {e}")),
    }
}

/// Inserted first, so the rules dockerd appends later for new containers come after it.
async fn add_rule(logger: &Logger, table: &str, rule: &[&str]) {
    let present = Command::new("iptables")
        .args(["-w", "-t", table, "-C"])
        .args(rule)
        .output()
        .await
        .is_ok_and(|output| output.status.success());
    if present {
        return;
    }
    match Command::new("iptables")
        .args(["-w", "-t", table, "-I"])
        .args(rule)
        .output()
        .await
    {
        Ok(output) if output.status.success() => logger.info(format!(
            "mirrored networking: {table} rule added so published ports answer on Windows 127.0.0.1",
        )),
        Ok(output) => logger.warn(format!(
            "mirrored networking: cannot add the {table} loopback rule ({}); published ports \
             may not answer on Windows 127.0.0.1",
            String::from_utf8_lossy(&output.stderr).trim(),
        )),
        Err(e) => logger.warn(format!(
            "mirrored networking: iptables is missing ({e}); published ports do not answer on \
             Windows 127.0.0.1",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_mirrored_mode_with_iptables_gets_the_loopback_rule() {
        assert_eq!(
            loopback_plan(FirewallBackend::Iptables, false),
            LoopbackPlan::NotMirrored,
        );
        assert_eq!(
            loopback_plan(FirewallBackend::Nftables, false),
            LoopbackPlan::NotMirrored,
        );
        assert_eq!(
            loopback_plan(FirewallBackend::Iptables, true),
            LoopbackPlan::Iptables,
        );
        assert_eq!(
            loopback_plan(FirewallBackend::Nftables, true),
            LoopbackPlan::NftablesUnsupported,
        );
        let rules: Vec<String> = LOOPBACK_RULES
            .iter()
            .map(|(table, rule)| format!("{table}: {}", rule.join(" ")))
            .collect();
        assert_eq!(
            rules,
            [
                "nat: PREROUTING -i loopback0 -d 127.0.0.0/8 -j RETURN",
                "raw: PREROUTING -i loopback0 -d 127.0.0.0/8 -j ACCEPT",
            ],
        );
    }
}
