use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use serde::Deserialize;
use tokio::{net::TcpStream, task::JoinSet, time::timeout};

use crate::facts::PublishedPorts;

#[derive(Deserialize)]
pub(super) struct Port {
    #[serde(rename = "IP")]
    ip: Option<String>,
    #[serde(rename = "PublicPort")]
    public: Option<u16>,
    #[serde(rename = "Type")]
    protocol: String,
}

fn loopback(ip: &str) -> Option<IpAddr> {
    match ip.parse::<IpAddr>().ok()? {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED) => Some(Ipv4Addr::LOCALHOST.into()),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED) => Some(Ipv6Addr::LOCALHOST.into()),
        addr if addr.is_loopback() => Some(addr),
        _ => None,
    }
}

const MAX_PROBES: usize = 128;

fn plan<'a>(ports: impl Iterator<Item = &'a Port>, result: &mut PublishedPorts) -> Vec<SocketAddr> {
    let (mut v4, mut v6) = (BTreeSet::new(), BTreeSet::new());
    for port in ports {
        let Some(public) = port.public.filter(|&p| p != 0) else {
            continue;
        };
        // Never dial an arbitrary address supplied by the engine.
        match (
            port.protocol.as_str(),
            port.ip.as_deref().and_then(loopback),
        ) {
            ("tcp", Some(ip)) => {
                let targets = if ip.is_ipv4() { &mut v4 } else { &mut v6 };
                targets.insert(SocketAddr::new(ip, public));
            }
            ("tcp", None) => result.unsupported_address += 1,
            ("udp", _) => result.udp += 1,
            _ => result.other_protocol += 1,
        }
    }

    // Alternate families before applying the cap so the IPv4 set cannot exhaust
    // either the count limit or the time budget before the first IPv6 check.
    let total = v4.len() + v6.len();
    let (mut v4, mut v6) = (v4.into_iter(), v6.into_iter());
    let mut selected = Vec::with_capacity(total.min(MAX_PROBES));
    while selected.len() < total.min(MAX_PROBES) {
        selected.extend(v4.next());
        if selected.len() < MAX_PROBES {
            selected.extend(v6.next());
        }
    }
    result.incomplete = total - selected.len();
    selected
}

pub(super) async fn probe<'a>(ports: impl Iterator<Item = &'a Port>) -> PublishedPorts {
    let mut result = PublishedPorts::default();
    let targets = plan(ports, &mut result);
    let mut probes = JoinSet::new();
    let total = targets.len();
    let mut targets = targets.into_iter();
    let work = async {
        loop {
            while probes.len() < 8 {
                let Some(addr) = targets.next() else { break };
                probes.spawn(async move {
                    let connected = matches!(
                        timeout(Duration::from_millis(400), TcpStream::connect(addr)).await,
                        Ok(Ok(_)),
                    );
                    (addr, connected)
                });
            }
            match probes.join_next().await {
                Some(Ok((_, true))) => result.reachable += 1,
                Some(Ok((addr, false))) => result.failed.push(addr),
                Some(Err(_)) => {}
                None => break,
            }
        }
    };
    let _ = timeout(Duration::from_secs(2), work).await;
    result.incomplete += total - result.reachable - result.failed.len();
    result.failed.sort_unstable();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckId, Status, evaluate, fixtures::healthy};

    #[test]
    fn wildcard_binds_stay_in_their_address_family() {
        assert_eq!(loopback("0.0.0.0"), Some(Ipv4Addr::LOCALHOST.into()));
        assert_eq!(loopback("::"), Some(Ipv6Addr::LOCALHOST.into()));
        assert_eq!(loopback("::1"), Some(Ipv6Addr::LOCALHOST.into()));
        assert_eq!(loopback("192.0.2.1"), None);
        assert_eq!(loopback("example.invalid"), None);
    }

    #[tokio::test]
    async fn exposed_only_is_ignored_and_nonlocal_or_udp_is_skipped() {
        let ports: Vec<Port> = serde_json::from_str(
            r#"[
            {"PrivatePort":80,"Type":"tcp"},
            {"PublicPort":8080,"IP":"192.0.2.1","Type":"tcp"},
            {"PublicPort":5353,"IP":"0.0.0.0","Type":"udp"}
        ]"#,
        )
        .unwrap();
        let result = probe(ports.iter()).await;
        assert_eq!(result.skipped(), 2);
        assert_eq!((result.udp, result.unsupported_address), (1, 1));
        assert_eq!(result.reachable, 0);
        assert!(result.failed.is_empty());
        let mut facts = healthy();
        facts.published_ports = Some(result);
        assert!(
            evaluate(&facts)
                .iter()
                .any(|c| c.id == CheckId::PublishedPorts && c.status == Status::Skipped),
        );
    }

    #[test]
    fn both_families_get_probes_before_the_limit() {
        let tcp = |ip: &str, public| Port {
            ip: Some(ip.into()),
            public: Some(public),
            protocol: "tcp".into(),
        };
        let mut ports: Vec<_> = (1..=128).map(|p| tcp("0.0.0.0", p)).collect();
        ports.extend([tcp("127.0.0.1", 1), tcp("::", 80), tcp("::1", 80)]);
        let mut report = PublishedPorts::default();
        let targets = plan(ports.iter(), &mut report);
        assert_eq!(targets.len(), MAX_PROBES);
        assert_eq!(targets[0], SocketAddr::from((Ipv4Addr::LOCALHOST, 1)));
        assert_eq!(targets[1], SocketAddr::from((Ipv6Addr::LOCALHOST, 80)));
        assert_eq!(report.incomplete, 1);
        ports.reverse();
        assert_eq!(targets, plan(ports.iter(), &mut PublishedPorts::default()));
        let mut report = PublishedPorts::default();
        assert_eq!(plan(ports.iter().take(2), &mut report).len(), 1);
        assert_eq!(report.skipped(), 0);
    }

    #[test]
    fn failed_ports_keep_the_reasons_for_unchecked_mappings() {
        let mut facts = healthy();
        facts.published_ports = Some(PublishedPorts {
            failed: vec![SocketAddr::from((Ipv6Addr::LOCALHOST, 443))],
            udp: 1,
            unsupported_address: 2,
            other_protocol: 3,
            incomplete: 4,
            ..Default::default()
        });
        let check = evaluate(&facts)
            .into_iter()
            .find(|c| c.id == CheckId::PublishedPorts)
            .unwrap();
        assert_eq!(check.status, Status::Warn);
        for expected in [
            "[::1]:443",
            "10 untested",
            "1 UDP",
            "2 non-loopback or unknown",
            "3 other protocol",
            "4 incomplete",
        ] {
            assert!(check.summary.contains(expected), "{check:?}");
        }
    }

    #[tokio::test]
    async fn loopback_accepts_then_refuses_and_duplicates_count_once() {
        let socket = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = socket.local_addr().unwrap();
        let ports = ["127.0.0.1", "0.0.0.0"].map(|ip| Port {
            ip: Some(ip.to_owned()),
            public: Some(addr.port()),
            protocol: "tcp".to_owned(),
        });
        let result = probe(ports.iter()).await;
        assert_eq!(result.reachable, 1);
        assert!(result.failed.is_empty());
        drop(socket);
        let mut facts = healthy();
        facts.published_ports = Some(probe(ports.iter()).await);
        let check = evaluate(&facts)
            .into_iter()
            .find(|c| c.id == CheckId::PublishedPorts)
            .unwrap();
        assert_eq!(check.status, Status::Warn);
        assert!(check.summary.contains(&addr.to_string()));
    }
}
