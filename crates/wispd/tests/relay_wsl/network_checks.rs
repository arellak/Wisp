use std::{io, net::Ipv4Addr, process::Output};

pub(super) fn host_listing(output: io::Result<Output>) -> Result<String, String> {
    // Both output streams can contain private host names, including on failure.
    let output =
        output.map_err(|error| format!("cannot list host aliases ({:?})", error.kind()))?;
    if !output.status.success() {
        return Err(format!("cannot list host aliases ({})", output.status));
    }
    String::from_utf8(output.stdout).map_err(|_| "host alias listing is not UTF-8".into())
}

fn mapped_host(hosts: &str, name: &str) -> Result<Ipv4Addr, String> {
    hosts
        .lines()
        .find_map(|line| {
            let mut fields = line.split('#').next()?.split_whitespace();
            let address = fields.next()?;
            if fields.any(|field| field == name) {
                address.parse().ok()
            } else {
                None
            }
        })
        .ok_or_else(|| format!("missing IPv4 mapping for {name}"))
}

pub(super) fn gateway(hosts: &str) -> Result<Ipv4Addr, String> {
    let address = mapped_host(hosts, "host.docker.internal")?;
    if address != mapped_host(hosts, "gateway.docker.internal")? {
        return Err("host.docker.internal and gateway.docker.internal differ".into());
    }
    if address.is_unspecified()
        || address.is_loopback()
        || address.is_multicast()
        || address.is_broadcast()
    {
        return Err("host aliases must map to a usable gateway IPv4 address".into());
    }
    Ok(address)
}

pub(super) fn compare_build_aliases(during_build: &str, runtime: &str) -> Result<Ipv4Addr, String> {
    let built = gateway(during_build).map_err(|error| format!("build: {error}"))?;
    let running = gateway(runtime).map_err(|error| format!("runtime: {error}"))?;
    if built != running {
        return Err("build and runtime IPv4 gateway mappings differ".into());
    }
    Ok(built)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum NetworkCheck {
    Aliases,
    Loopback,
    Matrix(String),
    HostHttp(u16),
    InvalidHostPort,
}

pub(super) fn network_checks(
    integration: bool,
    mode: Option<String>,
    port: Option<&str>,
) -> Vec<NetworkCheck> {
    let mut checks = Vec::new();
    if integration {
        checks.push(NetworkCheck::Aliases);
    }
    if let Some(mode) = mode {
        checks.push(NetworkCheck::Matrix(mode));
    } else if integration {
        checks.push(NetworkCheck::Loopback);
    }
    if let Some(port) = port {
        checks.push(match port.parse() {
            Ok(port) => NetworkCheck::HostHttp(port),
            Err(_) => NetworkCheck::InvalidHostPort,
        });
    }
    checks
}

pub(super) fn network_result(failures: &[String]) -> Result<(), String> {
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

pub(super) async fn run_network_checks(
    checks: &[NetworkCheck],
    mut run: impl AsyncFnMut(&NetworkCheck) -> Result<(), String>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    for check in checks {
        if let Err(error) = run(check).await {
            eprintln!("{check:?} FAIL {error}");
            failures.push(format!("{check:?}: {error}"));
        }
    }
    network_result(&failures)
}

#[test]
fn host_mapping_matches_a_whole_alias() {
    let hosts = "10.1.1.9 host.docker.internal.test # host.docker.internal\n192.168.3.1\tgateway.docker.internal host.docker.internal\n";
    assert_eq!(gateway(hosts).unwrap().octets(), [192, 168, 3, 1]);
}

#[test]
fn alias_listing_failures_do_not_disclose_command_output() {
    use std::os::windows::process::ExitStatusExt;
    let error = io::Error::new(io::ErrorKind::TimedOut, "private-host");
    let message = host_listing(Err(error)).unwrap_err();
    assert!(message.contains("TimedOut"));
    assert!(!message.contains("private-host"));
    for code in [0, 1] {
        let error = host_listing(Ok(Output {
            status: std::process::ExitStatus::from_raw(code),
            stdout: b"private-host\xff".to_vec(),
            stderr: b"private-diagnostic".to_vec(),
        }))
        .unwrap_err();
        assert!(!error.contains("private"));
        assert_eq!(error.contains("UTF-8"), code == 0);
    }
}

const VALID_ALIASES: &str = "192.0.2.1 host.docker.internal gateway.docker.internal";

#[test]
fn gateway_requires_matching_usable_ipv4_aliases_without_dumping_hosts() {
    for invalid in [
        "192.0.2.1 host.docker.internal",
        "192.0.2.1 gateway.docker.internal",
        "192.0.2.1 host.docker.internal\n192.0.2.2 gateway.docker.internal",
        "::1 host.docker.internal gateway.docker.internal",
        "0.0.0.0 host.docker.internal gateway.docker.internal",
        "127.0.0.1 host.docker.internal gateway.docker.internal",
        "224.0.0.1 host.docker.internal gateway.docker.internal",
        "255.255.255.255 host.docker.internal gateway.docker.internal",
    ] {
        let error = gateway(&format!("{invalid}\n192.0.2.3 private-host")).unwrap_err();
        assert!(!error.contains("private-host"));
    }
}

#[test]
fn missing_build_and_runtime_aliases_cannot_compare_equal() {
    compare_build_aliases(VALID_ALIASES, VALID_ALIASES).unwrap();
    let missing = "192.0.2.1 host.docker.internal";
    assert!(compare_build_aliases(missing, missing).is_err());
    assert!(compare_build_aliases(missing, VALID_ALIASES).is_err());
    assert!(compare_build_aliases(VALID_ALIASES, missing).is_err());
    let different = "192.0.2.1 host.docker.internal\n192.0.2.2 gateway.docker.internal";
    assert!(compare_build_aliases(VALID_ALIASES, different).is_err());
    assert!(compare_build_aliases(different, different).is_err());
    let changed = "192.0.2.2 host.docker.internal gateway.docker.internal";
    assert!(compare_build_aliases(VALID_ALIASES, changed).is_err());
}

#[test]
fn matrix_and_host_http_run_together_in_both_scenarios() {
    use NetworkCheck::*;
    assert_eq!(
        network_checks(true, Some("nat".into()), Some("8080")),
        [Aliases, Matrix("nat".into()), HostHttp(8080)],
    );
    assert_eq!(
        network_checks(false, Some("nat".into()), Some("8080")),
        [Matrix("nat".into()), HostHttp(8080)],
    );
    assert_eq!(network_checks(true, None, None), [Aliases, Loopback]);
    assert_eq!(network_checks(false, None, Some("0")), [HostHttp(0)]);
    assert!(network_checks(false, None, None).is_empty());
}

#[test]
fn invalid_http_port_keeps_aliases_and_matrix_selected() {
    use NetworkCheck::*;
    for invalid in ["", "invalid", "65536", "-1"] {
        assert_eq!(
            network_checks(true, Some("nat".into()), Some(invalid)),
            [Aliases, Matrix("nat".into()), InvalidHostPort],
        );
    }
}

#[tokio::test]
async fn failed_alias_listing_or_mapping_still_runs_matrix_and_host_http() {
    let checks = network_checks(true, Some("nat".into()), Some("8080"));
    for listing_fails in [false, true] {
        let mut attempted = Vec::new();
        let error = run_network_checks(&checks, async |check| match check {
            NetworkCheck::Aliases => {
                attempted.push("aliases");
                if listing_fails {
                    host_listing(Err(io::Error::other("private-host")))?;
                }
                gateway("192.0.2.1 private-host").map(|_| ())
            }
            NetworkCheck::Matrix(_) => {
                attempted.push("matrix");
                Err("nat ::1 udp timed out".into())
            }
            NetworkCheck::HostHttp(8080) => {
                attempted.push("http");
                Err("host refused".into())
            }
            _ => panic!("unexpected check"),
        })
        .await
        .unwrap_err();
        assert_eq!(attempted, ["aliases", "matrix", "http"]);
        assert!(error.contains(if listing_fails {
            "cannot list host aliases"
        } else {
            "missing IPv4 mapping"
        }));
        assert!(error.contains("nat ::1 udp timed out"));
        assert!(error.contains("host refused"));
        assert!(!error.contains("private-host"));
    }
}

#[tokio::test]
async fn failed_matrix_still_runs_host_http_and_preserves_each_failure() {
    let checks = network_checks(false, Some("nat".into()), Some("8080"));
    for host_fails in [false, true] {
        let mut attempted = false;
        let error = run_network_checks(&checks, async |check| match check {
            NetworkCheck::Matrix(_) => Err("nat ::1 udp timed out".into()),
            NetworkCheck::HostHttp(8080) => {
                attempted = true;
                if host_fails {
                    Err("host refused".into())
                } else {
                    Ok(())
                }
            }
            _ => panic!("unexpected check"),
        })
        .await
        .unwrap_err();
        assert!(attempted);
        assert!(error.contains("nat ::1 udp timed out"));
        assert_eq!(error.contains("host refused"), host_fails);
    }
}
