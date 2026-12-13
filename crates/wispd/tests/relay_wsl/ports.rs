//! A short-lived echo service, reached through Docker's randomly allocated host port.
//! Only the per-run test marker gets a response, even on wildcard publishes.
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use super::{Docker, wait_with_input};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
};

const SERVER: &str = r#"
import socket, sys
udp = sys.argv[1] == "udp"
marker = sys.argv[2].encode()
s = socket.socket(type=socket.SOCK_DGRAM if udp else socket.SOCK_STREAM)
s.bind(("0.0.0.0", 12000))
if not udp:
    s.listen()
s.settimeout(30)
print("ready", flush=True)
while True:
    if udp:
        data, peer = s.recvfrom(1024)
        if data == marker:
            s.sendto(data, peer)
    else:
        conn, peer = s.accept()
        with conn:
            conn.settimeout(2)
            try:
                data = conn.recv(len(marker), socket.MSG_WAITALL)
                if data == marker:
                    conn.sendall(data)
            except OSError:
                pass
"#;

const INSIDE: &str = r#"
import socket, sys, time
marker = sys.argv[2].encode()
udp = sys.argv[1] == "udp"
for attempt in range(10):
    with socket.socket(type=socket.SOCK_DGRAM if udp else socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        try:
            s.connect(("127.0.0.1",12000))
            s.sendall(marker)
            if s.recv(1024, 0 if udp else socket.MSG_WAITALL) == marker:
                sys.exit(0)
        except OSError:
            time.sleep(0.1)
sys.exit("container loopback did not echo the marker")
"#;

async fn exchange(addr: SocketAddr, udp: bool, marker: &[u8]) -> std::io::Result<()> {
    let mut reply = vec![0; marker.len() + 1];
    let count = if udp {
        let local = SocketAddr::new(addr.ip(), 0);
        let socket = UdpSocket::bind(local).await?;
        socket.connect(addr).await?;
        socket.send(marker).await?;
        socket.recv(&mut reply).await?
    } else {
        let mut stream = TcpStream::connect(addr).await?;
        stream.write_all(marker).await?;
        let mut reader = stream.take(reply.len() as u64);
        reply.clear();
        reader.read_to_end(&mut reply).await?
    };
    if &reply[..count] != marker {
        return Err(std::io::Error::other("wrong echo payload"));
    }
    Ok(())
}

fn target(mapping: &str, requested: IpAddr) -> Result<SocketAddr, String> {
    let addr: SocketAddr = mapping
        .trim()
        .parse()
        .map_err(|_| format!("unexpected mapping {mapping:?}"))?;
    if addr.ip() != requested || addr.port() == 0 {
        return Err(format!("expected {requested}, got {addr}"));
    }
    let ip = if requested.is_ipv4() {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
    };
    Ok(SocketAddr::new(ip, addr.port()))
}

fn command(docker: &Docker, args: &[&str]) -> Result<String, String> {
    let seconds = if args.first() == Some(&"pull") {
        600
    } else {
        60
    };
    let output = tokio::task::block_in_place(|| {
        wait_with_input(docker.command(args), None, Duration::from_secs(seconds))
    })
    .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn cell(
    docker: &Docker,
    host: &str,
    protocol: &str,
    marker: &str,
) -> Result<SocketAddr, String> {
    let ip: IpAddr = host.parse().unwrap();
    let service = format!("12000/{protocol}");
    let publish = if ip.is_ipv6() {
        format!("[{host}]::{service}")
    } else {
        format!("{host}::{service}")
    };
    let id = command(
        docker,
        &[
            "run",
            "--rm",
            "-d",
            "--publish",
            &publish,
            "python:3-alpine",
            "python",
            "-c",
            SERVER,
            protocol,
            marker,
        ],
    )?;
    let result = async {
        command(
            docker,
            &["exec", &id, "python", "-c", INSIDE, protocol, marker],
        )
        .map_err(|e| format!("container readiness: {e}"))?;
        let mapping = command(docker, &["port", &id, &service])?;
        let addr = target(&mapping, ip)?;
        tokio::time::timeout(
            Duration::from_secs(2),
            exchange(addr, protocol == "udp", marker.as_bytes()),
        )
        .await
        .map_err(|_| format!("{addr} timed out"))?
        .map_err(|e| format!("{addr} {e}"))?;
        Ok(addr)
    }
    .await;
    command(docker, &["rm", "--force", &id])?;
    result
}

pub(super) async fn loopback(docker: &Docker) -> Result<(), String> {
    command(docker, &["pull", "python:3-alpine"])?;
    cell(docker, "127.0.0.1", "tcp", &docker.host).await?;
    Ok(())
}

fn verified_mode<'a>(requested: Option<&str>, observed: &'a str) -> Result<&'a str, String> {
    let actual = observed.trim();
    if !matches!(actual, "nat" | "mirrored") {
        return Err(format!(
            "cannot record network results for WSL mode {actual:?}",
        ));
    }
    if let Some(requested) = requested.filter(|mode| *mode != actual) {
        return Err(format!(
            "WISP_TEST_PORT_MATRIX requested {requested:?} but WSL is running in {actual:?} mode",
        ));
    }
    Ok(actual)
}

pub(super) async fn active_mode(
    distro: &wisp_platform::wsl::DistroName,
    requested: Option<&str>,
) -> Result<String, String> {
    // A mirrored-mode request in .wslconfig can fall back to NAT (GH-21).
    assert!(distro.is_test());
    let observed = wisp_platform::wsl::cli::exec(distro, "/bin/wslinfo", &["--networking-mode"])
        .await
        .map_err(|error| format!("cannot read the disposable distro's WSL mode: {error}"))?;
    verified_mode(requested, &observed).map(str::to_owned)
}

pub(super) async fn check(docker: &Docker, mode: &str) -> Result<(), String> {
    command(docker, &["pull", "python:3-alpine"])?;
    let mut failures = Vec::new();
    for host in ["0.0.0.0", "127.0.0.1", "::", "::1"] {
        for protocol in ["tcp", "udp"] {
            let marker = format!("{}-{host}-{protocol}", docker.host);
            let case = format!("{mode} {host} {protocol}");
            if mode == "mirrored" && host.contains(':') {
                eprintln!("{case} SKIP: WSL's mirrored mode does not carry Windows ::1 (GH-281)");
                continue;
            }
            match cell(docker, host, protocol, &marker).await {
                Ok(addr) => eprintln!("{case} PASS via {addr}"),
                Err(error) => failures.push(format!("{case} FAIL {error}")),
            }
        }
    }
    super::network_result(&failures)
}

#[test]
fn port_results_require_a_matching_active_wsl_mode() {
    assert_eq!(verified_mode(None, "nat\r\n").unwrap(), "nat");
    assert_eq!(verified_mode(None, "mirrored\n").unwrap(), "mirrored");
    assert_eq!(verified_mode(Some("nat"), "nat\r\n").unwrap(), "nat");
    assert_eq!(
        verified_mode(Some("mirrored"), "mirrored\n").unwrap(),
        "mirrored",
    );
    let fallback = verified_mode(Some("mirrored"), "nat\n").unwrap_err();
    assert!(fallback.contains("mirrored") && fallback.contains("nat"));
    assert!(verified_mode(Some("nat"), "mirrored").is_err());
    for unsupported in ["", "none", "virtioproxy", "bridged", "nat\nmirrored"] {
        assert!(verified_mode(Some(unsupported), unsupported).is_err());
        assert!(verified_mode(Some("nat"), unsupported).is_err());
        assert!(verified_mode(None, unsupported).is_err());
    }
}

#[test]
fn only_probe_the_exact_requested_mapping_over_loopback() {
    let any = "0.0.0.0".parse().unwrap();
    assert_eq!(
        target("0.0.0.0:1234", any).unwrap(),
        "127.0.0.1:1234".parse().unwrap(),
    );
    assert_eq!(
        target("[::]:4567", "::".parse().unwrap()).unwrap(),
        "[::1]:4567".parse().unwrap(),
    );
    for bad in [
        "127.0.0.1:1234",
        "0.0.0.0:0",
        "0.0.0.0:123\n0.0.0.0:456",
        "",
    ] {
        assert!(target(bad, any).is_err());
    }
}

#[tokio::test]
async fn requires_the_exact_echo_on_tcp_and_udp() {
    use tokio::net::TcpListener;
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut client, _) = tcp.accept().await.unwrap();
        let mut message = [0; 4];
        client.read_exact(&mut message).await.unwrap();
        client.write_all(&message).await.unwrap();
    });
    exchange(addr, false, b"test").await.unwrap();
    server.await.unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = udp.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut message = [0; 4];
        let (_, peer) = udp.recv_from(&mut message).await.unwrap();
        udp.send_to(b"fake", peer).await.unwrap();
    });
    assert!(exchange(addr, true, b"test").await.is_err());
    server.await.unwrap();
}
