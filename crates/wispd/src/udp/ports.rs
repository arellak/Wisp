use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
};

use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Listed {
    #[serde(default)]
    ports: Option<Vec<Port>>,
}

#[derive(Deserialize)]
struct Port {
    #[serde(rename = "IP", default)]
    ip: String,
    #[serde(rename = "PublicPort", default)]
    public: u16,
    #[serde(rename = "Type", default)]
    kind: String,
}

/// The Windows loopback address for each published UDP port. A port published on a wildcard
/// or loopback address of a family is served on the loopback address of that family, which is
/// also the relay's target inside the VM. Ports bound to other guest addresses stay private.
pub(super) fn published(list: &[Listed]) -> BTreeSet<SocketAddr> {
    list.iter()
        .flat_map(|container| container.ports.iter().flatten())
        .filter(|port| port.kind == "udp" && port.public != 0)
        .filter_map(|port| {
            let ip = match port.ip.as_str() {
                "" | "0.0.0.0" | "127.0.0.1" => Ipv4Addr::LOCALHOST.into(),
                "::" | "::1" => Ipv6Addr::LOCALHOST.into(),
                _ => return None,
            };
            Some(SocketAddr::new(ip, port.public))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> BTreeSet<SocketAddr> {
        published(&serde_json::from_str::<Vec<Listed>>(json).unwrap())
    }

    #[test]
    fn each_family_maps_to_its_own_loopback() {
        let got = parse(
            r#"[
                {"Ports": [
                    {"IP": "0.0.0.0", "PrivatePort": 53, "PublicPort": 5353, "Type": "udp"},
                    {"IP": "::", "PrivatePort": 53, "PublicPort": 5353, "Type": "udp"}
                ]},
                {"Ports": [{"IP": "127.0.0.1", "PrivatePort": 1, "PublicPort": 4001, "Type": "udp"}]},
                {"Ports": [{"IP": "::1", "PrivatePort": 1, "PublicPort": 4002, "Type": "udp"}]}
            ]"#,
        );
        let want: BTreeSet<SocketAddr> = [
            "127.0.0.1:5353",
            "[::1]:5353",
            "127.0.0.1:4001",
            "[::1]:4002",
        ]
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn tcp_unpublished_and_other_addresses_are_ignored() {
        let got = parse(
            r#"[
                {"Ports": [
                    {"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"},
                    {"PrivatePort": 53, "Type": "udp"},
                    {"IP": "192.168.1.5", "PrivatePort": 53, "PublicPort": 5300, "Type": "udp"},
                    {"IP": "fd00::5", "PrivatePort": 53, "PublicPort": 5301, "Type": "udp"},
                    {"IP": "0.0.0.0", "PrivatePort": 132, "PublicPort": 132, "Type": "sctp"}
                ]},
                {"Ports": null},
                {}
            ]"#,
        );
        assert!(got.is_empty());
    }

    #[test]
    fn an_address_less_entry_is_ipv4() {
        let got = parse(r#"[{"Ports": [{"PrivatePort": 9, "PublicPort": 9009, "Type": "udp"}]}]"#);
        assert_eq!(got, BTreeSet::from(["127.0.0.1:9009".parse().unwrap()]));
    }
}
