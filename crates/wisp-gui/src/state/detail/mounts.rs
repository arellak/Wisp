use wisp_platform::{HostPaths, wsl::WslHostPaths};

use crate::{
    services::docker::detail::{MountKind, MountPoint, PublishedPort},
    state::resources::Protocol,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountView {
    pub kind: &'static str,
    /// Windows form for binds (`C:\src`), the volume name for volumes.
    pub source: String,
    pub destination: String,
    pub mode: &'static str,
}

/// Bind sources are engine paths; #27's mapping turns `/mnt/c/src` back into `C:\src` and other
/// paths into `\\wsl.localhost\wisp\...`. The GUI assumes WSL's default automount root.
pub fn mounts(mounts: &[MountPoint], paths: &impl HostPaths) -> Vec<MountView> {
    mounts
        .iter()
        .map(|mount| MountView {
            kind: mount.kind.as_str(),
            source: match mount.kind {
                MountKind::Bind => paths
                    .host_display(&mount.source)
                    .unwrap_or_else(|| mount.source.clone()),
                MountKind::Volume => mount.name.clone().unwrap_or_else(|| mount.source.clone()),
                MountKind::Tmpfs => "tmpfs".to_owned(),
                MountKind::Npipe | MountKind::Other => mount.source.clone(),
            },
            destination: mount.destination.clone(),
            mode: if mount.read_only {
                "read-only"
            } else {
                "read-write"
            },
        })
        .collect()
}

pub fn wsl_paths() -> WslHostPaths {
    WslHostPaths::default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortView {
    pub label: String,
    pub url: Option<String>,
}

/// `0.0.0.0:8080 → 80/tcp`; published TCP ports link to `http://localhost:<port>`.
pub fn ports(ports: &[PublishedPort]) -> Vec<PortView> {
    ports
        .iter()
        .map(|port| {
            let target = format!("{}/{}", port.container_port, port.protocol.as_str());
            match port.host_port {
                Some(host_port) => {
                    let ip = match port.host_ip.as_deref() {
                        Some(ip) if ip.contains(':') => format!("[{ip}]"),
                        Some(ip) => ip.to_owned(),
                        None => "0.0.0.0".to_owned(),
                    };
                    PortView {
                        label: format!("{ip}:{host_port} \u{2192} {target}"),
                        url: (port.protocol == Protocol::Tcp)
                            .then(|| format!("http://localhost:{host_port}")),
                    }
                }
                None => PortView {
                    label: format!("{target} (not published)"),
                    url: None,
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(kind: MountKind, source: &str, name: Option<&str>) -> MountPoint {
        MountPoint {
            kind,
            name: name.map(ToOwned::to_owned),
            source: source.to_owned(),
            destination: "/app".to_owned(),
            read_only: false,
        }
    }

    #[test]
    fn bind_sources_show_in_windows_form() {
        let views = mounts(
            &[
                mount(MountKind::Bind, "/mnt/c/Users/me/src", None),
                mount(MountKind::Bind, "/var/run/docker.sock", None),
                mount(
                    MountKind::Volume,
                    "/var/lib/docker/volumes/data/_data",
                    Some("data"),
                ),
                mount(MountKind::Tmpfs, "", None),
            ],
            &wsl_paths(),
        );
        let sources: Vec<&str> = views.iter().map(|v| v.source.as_str()).collect();
        assert_eq!(
            sources,
            [
                r"C:\Users\me\src",
                r"\\wsl.localhost\wisp\var\run\docker.sock",
                "data",
                "tmpfs",
            ],
        );
        assert_eq!(views[0].mode, "read-write");
    }

    #[test]
    fn ports_link_published_tcp_ports() {
        let views = ports(&[
            PublishedPort {
                container_port: 80,
                protocol: Protocol::Tcp,
                host_ip: Some("0.0.0.0".to_owned()),
                host_port: Some(8080),
            },
            PublishedPort {
                container_port: 53,
                protocol: Protocol::Udp,
                host_ip: Some("::".to_owned()),
                host_port: Some(5353),
            },
            PublishedPort {
                container_port: 9000,
                protocol: Protocol::Tcp,
                host_ip: None,
                host_port: None,
            },
        ]);
        assert_eq!(views[0].label, "0.0.0.0:8080 \u{2192} 80/tcp");
        assert_eq!(views[0].url.as_deref(), Some("http://localhost:8080"));
        assert_eq!(views[1].label, "[::]:5353 \u{2192} 53/udp");
        assert_eq!(views[1].url, None);
        assert_eq!(views[2].label, "9000/tcp (not published)");
    }
}
