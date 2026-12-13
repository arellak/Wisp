//! The guest's IPv4 view for `hello` (GH-28): the default route from `/proc/net/route` and the
//! local addresses from `/proc/net/fib_trie`.

use std::net::Ipv4Addr;

use wisp_agent_proto::GuestNetwork;

const RTF_UP: u16 = 0x1;
const RTF_GATEWAY: u16 = 0x2;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    iface: String,
    destination: Ipv4Addr,
    gateway: Ipv4Addr,
    flags: u16,
    metric: u32,
    mask: Ipv4Addr,
}

impl Route {
    fn is_default(&self) -> bool {
        self.destination.is_unspecified()
            && self.mask.is_unspecified()
            && self.flags & (RTF_UP | RTF_GATEWAY) == RTF_UP | RTF_GATEWAY
    }

    fn contains(&self, address: Ipv4Addr) -> bool {
        let mask = u32::from(self.mask);
        !self.mask.is_unspecified()
            && u32::from(address) & mask == u32::from(self.destination) & mask
    }
}

pub fn guest_network(route: &str, fib_trie: &str) -> GuestNetwork {
    let routes = parse_routes(route);
    let Some(default) = routes
        .iter()
        .filter(|route| route.is_default())
        .min_by_key(|route| route.metric)
    else {
        return GuestNetwork::default();
    };
    let mut uplinks: Vec<&Route> = routes.iter().filter(|route| route.is_default()).collect();
    uplinks.sort_by_key(|route| route.metric);
    let local = local_addresses(fib_trie);
    let mut addresses: Vec<Ipv4Addr> = Vec::new();
    // In mirrored mode a VPN can own the lowest-metric default route with a /32 address
    // outside any subnet; the LAN interface behind it still carries a host address (GH-280).
    for uplink in uplinks {
        let subnets: Vec<&Route> = routes
            .iter()
            .filter(|route| route.iface == uplink.iface && !route.is_default())
            .collect();
        for address in &local {
            if subnets.iter().any(|subnet| subnet.contains(*address))
                && !addresses.contains(address)
            {
                addresses.push(*address);
            }
        }
    }
    GuestNetwork {
        default_gateway: Some(default.gateway),
        addresses,
    }
}

fn parse_routes(text: &str) -> Vec<Route> {
    text.lines().skip(1).filter_map(parse_route).collect()
}

fn parse_route(line: &str) -> Option<Route> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [
        iface,
        destination,
        gateway,
        flags,
        _refcnt,
        _use,
        metric,
        mask,
        ..,
    ] = fields[..]
    else {
        return None;
    };
    Some(Route {
        iface: iface.to_owned(),
        destination: kernel_address(destination)?,
        gateway: kernel_address(gateway)?,
        flags: u16::from_str_radix(flags, 16).ok()?,
        metric: metric.parse().ok()?,
        mask: kernel_address(mask)?,
    })
}

/// The kernel prints the network-order address as a native-endian `%08X`.
fn kernel_address(hex: &str) -> Option<Ipv4Addr> {
    u32::from_str_radix(hex, 16)
        .ok()
        .map(|value| Ipv4Addr::from(value.to_ne_bytes()))
}

/// Addresses of `/32 host LOCAL` leaves, without loopback, in order of appearance.
fn local_addresses(fib_trie: &str) -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    let mut leaf = None;
    for line in fib_trie.lines() {
        let line = line.trim_start_matches([' ', '|', '+', '-']).trim();
        if let Ok(address) = line.parse::<Ipv4Addr>() {
            leaf = Some(address);
        } else if line.starts_with("/32 host LOCAL")
            && let Some(address) = leaf
            && !address.is_loopback()
            && !found.contains(&address)
        {
            found.push(address);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAT_ROUTE: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t01D0A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t00D0A8C0\t00000000\t0001\t0\t0\t0\t00F0FFFF\t0\t0\t0
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
";

    const NAT_FIB_TRIE: &str = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 0.0.0.0
        /0 universe UNICAST
     +-- 127.0.0.0/8 2 0 2
        +-- 127.0.0.0/31 1 0 0
           |-- 127.0.0.0
              /8 host LOCAL
           |-- 127.0.0.1
              /32 host LOCAL
        |-- 127.255.255.255
           /32 link BROADCAST
     +-- 172.17.0.0/16 2 0 2
        |-- 172.17.0.1
           /32 host LOCAL
     +-- 192.168.208.0/20 2 0 2
        |-- 192.168.208.0
           /20 link UNICAST
        |-- 192.168.214.170
           /32 host LOCAL
        |-- 192.168.223.255
           /32 link BROADCAST
Local:
  +-- 0.0.0.0/0 3 0 5
     |-- 0.0.0.0
        /0 universe UNICAST
     +-- 127.0.0.0/8 2 0 2
        |-- 127.0.0.1
           /32 host LOCAL
     |-- 172.17.0.1
        /32 host LOCAL
     +-- 192.168.208.0/20 2 0 2
        |-- 192.168.214.170
           /32 host LOCAL
";

    #[test]
    fn nat_mode_reports_the_gateway_and_the_eth0_address() {
        let network = guest_network(NAT_ROUTE, NAT_FIB_TRIE);
        assert_eq!(
            network,
            GuestNetwork {
                default_gateway: Some(Ipv4Addr::new(192, 168, 208, 1)),
                addresses: vec![Ipv4Addr::new(192, 168, 214, 170)],
            },
        );
    }

    #[test]
    fn the_default_route_with_the_lowest_metric_wins() {
        let route = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth1\t00000000\t0101A8C0\t0003\t0\t0\t25\t00000000\t0\t0\t0
eth1\t0001A8C0\t00000000\t0001\t0\t0\t25\t00FFFFFF\t0\t0\t0
eth0\t00000000\t01D0A8C0\t0003\t0\t0\t5\t00000000\t0\t0\t0
eth0\t00D0A8C0\t00000000\t0001\t0\t0\t5\t00F0FFFF\t0\t0\t0
";
        let fib = "|-- 192.168.1.40\n   /32 host LOCAL\n|-- 192.168.214.170\n   /32 host LOCAL\n";
        let network = guest_network(route, fib);
        assert_eq!(
            network.default_gateway,
            Some(Ipv4Addr::new(192, 168, 208, 1)),
        );
        assert_eq!(
            network.addresses,
            [
                Ipv4Addr::new(192, 168, 214, 170),
                Ipv4Addr::new(192, 168, 1, 40),
            ],
        );
    }

    #[test]
    fn a_vpn_route_first_still_reports_the_lan_address_behind_it() {
        let route = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0100400A\t0003\t0\t0\t1\t00000000\t0\t0\t0
eth0\t0100400A\t0100400A\t0007\t0\t0\t1\tFFFFFFFF\t0\t0\t0
eth1\t00000000\t0102A8C0\t0003\t0\t0\t35\t00000000\t0\t0\t0
eth1\t0002A8C0\t00000000\t0001\t0\t0\t291\t00FFFFFF\t0\t0\t0
eth4\t16004064\t00000000\t0005\t0\t0\t5\tFFFFFFFF\t0\t0\t0
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
";
        let fib = "\
|-- 10.141.83.132\n   /32 host LOCAL\n|-- 192.168.2.32\n   /32 host LOCAL\n\
|-- 100.64.0.120\n   /32 host LOCAL\n|-- 172.17.0.1\n   /32 host LOCAL\n";
        let network = guest_network(route, fib);
        assert_eq!(network.default_gateway, Some(Ipv4Addr::new(10, 64, 0, 1)));
        assert_eq!(network.addresses, [Ipv4Addr::new(192, 168, 2, 32)]);
    }

    #[test]
    fn no_default_route_means_no_facts() {
        let route = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00D0A8C0\t00000000\t0001\t0\t0\t0\t00F0FFFF\t0\t0\t0
eth0\t00000000\t01D0A8C0\t0001\t0\t0\t0\t00000000\t0\t0\t0
";
        assert_eq!(guest_network(route, NAT_FIB_TRIE), GuestNetwork::default());
        assert_eq!(guest_network("", ""), GuestNetwork::default());
        assert_eq!(
            guest_network("Iface\nbroken line\n", "garbage"),
            GuestNetwork::default(),
        );
    }

    #[test]
    fn kernel_addresses_are_native_endian_hex() {
        assert_eq!(
            kernel_address("01D0A8C0"),
            Some(Ipv4Addr::new(192, 168, 208, 1)),
        );
        assert_eq!(kernel_address("zz"), None);
    }
}
