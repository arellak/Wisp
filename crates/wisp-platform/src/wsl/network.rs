//! The Windows host's address as the engine's containers reach it (GH-28). The networking
//! mode comes from the guest's routes, not from `.wslconfig`, because WSL falls back to NAT
//! when it cannot mirror.

use std::{
    env, fs,
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    path::PathBuf,
};

use wisp_agent_proto::GuestNetwork;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkingMode {
    Nat,
    Mirrored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostAddress {
    pub mode: NetworkingMode,
    pub address: Ipv4Addr,
}

/// In NAT mode the VM's default gateway is the host's `vEthernet (WSL)` address. In mirrored
/// mode the VM carries the host's own addresses, and WSL hands a connection to one of them to
/// Windows only with `hostAddressLoopback = true`.
pub fn host_address(
    network: &GuestNetwork,
    is_host_address: impl Fn(Ipv4Addr) -> bool,
) -> Option<HostAddress> {
    if let Some(address) = shared_address(network, &is_host_address) {
        return Some(HostAddress {
            mode: NetworkingMode::Mirrored,
            address,
        });
    }
    network
        .default_gateway
        .filter(|gateway| usable(*gateway) && is_host_address(*gateway))
        .map(|address| HostAddress {
            mode: NetworkingMode::Nat,
            address,
        })
}

fn usable(address: Ipv4Addr) -> bool {
    !address.is_unspecified()
        && !address.is_loopback()
        && !address.is_multicast()
        && !address.is_broadcast()
}

/// Once mirrored mode is known, losing the shared address must never select the LAN router.
pub(crate) fn shared_address(
    network: &GuestNetwork,
    is_host_address: impl Fn(Ipv4Addr) -> bool,
) -> Option<Ipv4Addr> {
    network
        .addresses
        .iter()
        .copied()
        .find(|a| usable(*a) && network.default_gateway != Some(*a) && is_host_address(*a))
}

/// A socket binds only to an address of one of the host's own interfaces.
pub fn is_host_address(address: Ipv4Addr) -> bool {
    UdpSocket::bind(SocketAddrV4::new(address, 0)).is_ok()
}

/// `hostAddressLoopback` from `%USERPROFILE%\.wslconfig`; WSL reads it from `[experimental]`.
pub fn host_address_loopback() -> Option<bool> {
    let path = env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".wslconfig"))?;
    parse_host_address_loopback(&fs::read_to_string(path).ok()?)
}

pub(super) fn parse_host_address_loopback(text: &str) -> Option<bool> {
    let mut section = String::new();
    let mut found = None;
    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or_default().trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name.trim().to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if matches!(section.as_str(), "experimental" | "wsl2")
            && key.trim().eq_ignore_ascii_case("hostAddressLoopback")
        {
            found = match value.trim().to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => found,
            };
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const GATEWAY: Ipv4Addr = Ipv4Addr::new(192, 168, 208, 1);
    const GUEST: Ipv4Addr = Ipv4Addr::new(192, 168, 210, 79);
    const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 2, 32);

    fn network(gateway: Option<Ipv4Addr>, addresses: &[Ipv4Addr]) -> GuestNetwork {
        GuestNetwork {
            default_gateway: gateway,
            addresses: addresses.to_vec(),
        }
    }

    #[test]
    fn nat_mode_uses_the_default_gateway() {
        let found = host_address(&network(Some(GATEWAY), &[GUEST]), |a| a == GATEWAY);
        assert_eq!(
            found,
            Some(HostAddress {
                mode: NetworkingMode::Nat,
                address: GATEWAY,
            }),
        );
    }

    #[test]
    fn a_router_is_not_a_windows_gateway_while_the_shared_address_is_missing() {
        assert_eq!(
            host_address(&network(Some(GATEWAY), &[GUEST]), |_| false),
            None,
        );
        for invalid in [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(224, 0, 0, 1),
        ] {
            assert_eq!(host_address(&network(Some(invalid), &[]), |_| true), None);
        }
    }

    #[test]
    fn mirrored_mode_uses_the_shared_host_address() {
        let router = Ipv4Addr::new(192, 168, 2, 1);
        let found = host_address(&network(Some(router), &[LAN]), |a| a == LAN);
        assert_eq!(
            found,
            Some(HostAddress {
                mode: NetworkingMode::Mirrored,
                address: LAN,
            }),
        );
    }

    #[test]
    fn without_a_usable_route_there_is_no_address() {
        assert_eq!(host_address(&GuestNetwork::default(), |_| false), None);
        assert_eq!(
            host_address(&network(Some(Ipv4Addr::UNSPECIFIED), &[GUEST]), |_| false),
            None,
        );
    }

    #[test]
    fn only_host_addresses_bind() {
        assert!(is_host_address(Ipv4Addr::LOCALHOST));
        assert!(!is_host_address(Ipv4Addr::new(192, 0, 2, 77)));
    }

    #[test]
    fn host_address_loopback_is_read_from_the_experimental_section() {
        let cases = [
            ("[wsl2]\nnetworkingMode=mirrored\n", None),
            (
                "[wsl2]\nnetworkingMode = mirrored\n[experimental]\nhostAddressLoopback = true # dev\n",
                Some(true),
            ),
            ("[Experimental]\nHOSTADDRESSLOOPBACK=False\n", Some(false)),
            ("[wsl2]\nhostAddressLoopback=true\n", Some(true)),
            ("[general]\nhostAddressLoopback=true\n", None),
            ("[experimental]\nhostAddressLoopback=maybe\n", None),
            ("", None),
        ];
        for (text, expected) in cases {
            assert_eq!(parse_host_address_loopback(text), expected, "{text:?}");
        }
    }
}
