use std::{
    collections::BTreeSet,
    time::{SystemTime, UNIX_EPOCH},
};

use super::types::{PortMapping, Protocol};

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

pub fn ago(created: i64, now: i64) -> String {
    let seconds = now.saturating_sub(created).max(0);
    let (amount, unit) = match seconds {
        0..60 => return "Less than a minute ago".to_owned(),
        60..3_600 => (seconds / 60, "minute"),
        3_600..86_400 => (seconds / 3_600, "hour"),
        86_400..2_592_000 => (seconds / 86_400, "day"),
        2_592_000..31_536_000 => (seconds / 2_592_000, "month"),
        _ => (seconds / 31_536_000, "year"),
    };
    let plural = if amount == 1 { "" } else { "s" };
    format!("{amount} {unit}{plural} ago")
}

/// Decimal units, as the docker CLI prints them.
pub fn size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = bytes.max(0) as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0}{}", UNITS[unit])
    } else if value < 10.0 {
        format!("{value:.2}{}", UNITS[unit])
    } else if value < 100.0 {
        format!("{value:.1}{}", UNITS[unit])
    } else {
        format!("{value:.0}{}", UNITS[unit])
    }
}

pub fn short_id(id: &str) -> &str {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    hex.get(..12).unwrap_or(hex)
}

pub fn ports(ports: &[PortMapping]) -> String {
    ports
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|port| match port.public {
            Some(public) => format!(
                "{public}\u{2192}{}/{}",
                port.private,
                port.protocol.as_str(),
            ),
            None => format!("{}/{}", port.private, port.protocol.as_str()),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortLinkText {
    pub label: String,
    pub url: Option<String>,
}

/// Published TCP ports link to `http://localhost:<port>`; the engine forwards them to the host.
pub fn port_links(ports: &[PortMapping]) -> Vec<PortLinkText> {
    ports
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|port| {
            let protocol = match port.protocol {
                Protocol::Tcp => String::new(),
                other => format!("/{}", other.as_str()),
            };
            match port.public {
                Some(public) => PortLinkText {
                    label: format!("{public}:{}{protocol}", port.private),
                    url: (port.protocol == Protocol::Tcp)
                        .then(|| format!("http://localhost:{public}")),
                },
                None => PortLinkText {
                    label: format!("{}{protocol}", port.private),
                    url: None,
                },
            }
        })
        .collect()
}

/// `units.HumanSize` from docker/go-units, which `docker pull` uses for its progress: decimal
/// units with four significant digits and no trailing zeros.
pub fn human_size(bytes: i64) -> String {
    const UNITS: [&str; 7] = ["B", "kB", "MB", "GB", "TB", "PB", "EB"];
    let mut value = bytes.max(0) as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    let digits = if value < 10.0 {
        3
    } else if value < 100.0 {
        2
    } else {
        1
    };
    let mut text = format!("{value:.digits$}");
    if text.contains('.') {
        text.truncate(text.trim_end_matches('0').trim_end_matches('.').len());
    }
    format!("{text}{}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_round_down_to_the_largest_unit() {
        assert_eq!(ago(100, 130), "Less than a minute ago");
        assert_eq!(ago(0, 60), "1 minute ago");
        assert_eq!(ago(0, 7_300), "2 hours ago");
        assert_eq!(ago(0, 86_400 * 3), "3 days ago");
        assert_eq!(ago(500, 0), "Less than a minute ago");
    }

    #[test]
    fn sizes_use_decimal_units() {
        assert_eq!(size(0), "0B");
        assert_eq!(size(999), "999B");
        assert_eq!(size(7_800_000), "7.80MB");
        assert_eq!(size(77_900_000), "77.9MB");
        assert_eq!(size(1_230_000_000), "1.23GB");
    }

    #[test]
    fn short_ids_drop_the_digest_prefix() {
        assert_eq!(short_id("sha256:0123456789abcdef"), "0123456789ab");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn human_sizes_match_go_units() {
        assert_eq!(human_size(0), "0B");
        assert_eq!(human_size(512), "512B");
        assert_eq!(human_size(3_623_000), "3.623MB");
        assert_eq!(human_size(29_150_000), "29.15MB");
        assert_eq!(human_size(1_000_000), "1MB");
        assert_eq!(human_size(152_400_000), "152.4MB");
        assert_eq!(human_size(1_230_000_000), "1.23GB");
    }

    #[test]
    fn published_tcp_ports_link_to_localhost() {
        let links = port_links(&[
            PortMapping {
                public: Some(8080),
                private: 80,
                protocol: Protocol::Tcp,
            },
            PortMapping {
                public: Some(5353),
                private: 53,
                protocol: Protocol::Udp,
            },
            PortMapping {
                public: None,
                private: 6379,
                protocol: Protocol::Tcp,
            },
        ]);
        assert_eq!(
            links,
            [
                PortLinkText {
                    label: "6379".to_owned(),
                    url: None,
                },
                PortLinkText {
                    label: "5353:53/udp".to_owned(),
                    url: None,
                },
                PortLinkText {
                    label: "8080:80".to_owned(),
                    url: Some("http://localhost:8080".to_owned()),
                },
            ],
        );
    }

    #[test]
    fn ports_are_deduplicated_and_sorted() {
        let mapped = PortMapping {
            public: Some(8080),
            private: 80,
            protocol: Protocol::Tcp,
        };
        let exposed = PortMapping {
            public: None,
            private: 53,
            protocol: Protocol::Udp,
        };
        assert_eq!(
            ports(&[mapped, exposed, mapped]),
            "53/udp, 8080\u{2192}80/tcp",
        );
    }
}
