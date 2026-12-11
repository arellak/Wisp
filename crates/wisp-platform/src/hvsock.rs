//! Hyper-V sockets from Windows into the engine VM (ADR-011): VM discovery through the
//! HostComputeService registry key, the challenge probe, and data connections with the preamble.

#![allow(unsafe_code)]

use std::{
    io,
    os::windows::io::{FromRawSocket, RawSocket},
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};
use tracing::{debug, info};
use windows::{
    Win32::{
        Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS},
        Networking::WinSock::{
            SOCK_STREAM, SOCKADDR, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED, WSADATA,
            WSAEADDRNOTAVAIL, WSAETIMEDOUT, WSAGetLastError, WSASocketW, WSAStartup, connect,
            setsockopt,
        },
        System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        },
    },
    core::{GUID, PWSTR, w},
};
use wisp_agent_proto::{PROBE_NONCE_LEN, Preamble, PreambleKind, ProbeAck, ProbeNonce, Token};

use crate::engine::{ConnectFuture, EngineStream, Transport, TransportError, TransportKind};

const AF_HYPERV: i32 = 34;
const HV_PROTOCOL_RAW: i32 = 1;
const HVSOCKET_CONNECT_TIMEOUT: i32 = 1;
const DATA_CONNECT_TIMEOUT_MS: u32 = 1000;
const PROBE_CONNECT_TIMEOUT_MS: u32 = 500;
const PROBE_ANSWER_TIMEOUT: Duration = Duration::from_secs(1);
const REDISCOVERY: Duration = Duration::from_secs(3);
const VSOCK_TEMPLATE: u128 = 0x0000_0000_facb_11e6_bd58_6400_6a79_86d3;

#[repr(C)]
struct SockaddrHv {
    family: u16,
    reserved: u16,
    vm_id: GUID,
    service_id: GUID,
}

/// One hvsocket per Docker connection to the agent's vsock listener.
pub struct HvSocketTransport {
    port: u32,
    token: Token,
    boot_id: Option<String>,
    vm: Mutex<u128>,
}

impl HvSocketTransport {
    /// Dials every compute system with a probe nonce; the one whose agent proves it knows
    /// `token` (and reports `boot_id`) is the engine VM. The token itself goes only to that VM.
    pub async fn discover(
        port: u32,
        token: Token,
        boot_id: Option<String>,
        deadline: Instant,
    ) -> Result<Self, TransportError> {
        let vm = find_vm(port, &token, boot_id.as_deref(), deadline).await?;
        info!(vm = %format_guid(vm), port, "found the engine VM for Hyper-V sockets");
        Ok(Self {
            port,
            token,
            boot_id,
            vm: Mutex::new(vm),
        })
    }

    fn vm(&self) -> u128 {
        *self.vm.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn open(&self, vm: u128) -> io::Result<EngineStream> {
        let mut stream = connect_async(vm, self.port, DATA_CONNECT_TIMEOUT_MS).await?;
        stream
            .write_all(&Preamble::new(PreambleKind::Data, &self.token).encode())
            .await?;
        Ok(Box::new(stream))
    }
}

impl Transport for HvSocketTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::HvSocket
    }

    fn connect(&self) -> ConnectFuture<'_> {
        Box::pin(async move {
            let vm = self.vm();
            match self.open(vm).await {
                Ok(stream) => Ok(stream),
                Err(e) if is_stale(&e) => {
                    debug!(error = %e, "the engine VM moved, discovering it again");
                    let deadline = Instant::now() + REDISCOVERY;
                    let found =
                        find_vm(self.port, &self.token, self.boot_id.as_deref(), deadline).await?;
                    *self.vm.lock().unwrap_or_else(PoisonError::into_inner) = found;
                    self.open(found).await.map_err(TransportError::Connect)
                }
                Err(e) => Err(TransportError::Connect(e)),
            }
        })
    }
}

fn is_stale(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(code) if code == WSAEADDRNOTAVAIL.0 || code == WSAETIMEDOUT.0)
}

async fn find_vm(
    port: u32,
    token: &Token,
    boot_id: Option<&str>,
    deadline: Instant,
) -> Result<u128, TransportError> {
    let candidates = compute_systems().map_err(|e| {
        TransportError::Discovery(format!(
            "cannot read the HostComputeService registry key: {e}",
        ))
    })?;
    if candidates.is_empty() {
        return Err(TransportError::Discovery(
            "no compute systems are registered".to_owned(),
        ));
    }
    let mut probes = JoinSet::new();
    for vm in candidates.iter().copied() {
        let token = token.clone();
        let boot_id = boot_id.map(str::to_owned);
        probes.spawn(async move {
            probe(vm, port, &token, boot_id.as_deref())
                .await
                .map(|()| vm)
        });
    }
    let mut last_error = None;
    let found = timeout_at(deadline, async {
        while let Some(result) = probes.join_next().await {
            match result {
                Ok(Ok(vm)) => return Some(vm),
                Ok(Err(e)) => last_error = Some(e),
                Err(e) => last_error = Some(io::Error::other(e)),
            }
        }
        None
    })
    .await;
    probes.abort_all();
    match found {
        Ok(Some(vm)) => Ok(vm),
        Ok(None) => Err(TransportError::Discovery(format!(
            "none of {} compute systems answered on vsock port {port}{}",
            candidates.len(),
            last_error.map_or_else(String::new, |e| format!(" (last error: {e})")),
        ))),
        Err(_) => Err(TransportError::Discovery(format!(
            "no answer on vsock port {port} before the start deadline",
        ))),
    }
}

async fn probe(vm: u128, port: u32, token: &Token, boot_id: Option<&str>) -> io::Result<()> {
    let mut stream = connect_async(vm, port, PROBE_CONNECT_TIMEOUT_MS).await?;
    let nonce = random_nonce()?;
    challenge(&mut stream, token, &nonce, boot_id, PROBE_ANSWER_TIMEOUT).await
}

/// Sends the nonce and checks the agent's proof: whatever listens on the port learns nothing
/// about the token.
async fn challenge<S>(
    stream: &mut S,
    token: &Token,
    nonce: &ProbeNonce,
    boot_id: Option<&str>,
    limit: Duration,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream.write_all(&Preamble::probe(nonce).encode()).await?;
    let ack = timeout(limit, async {
        let mut header = [0; ProbeAck::HEADER_LEN];
        stream.read_exact(&mut header).await?;
        let len = ProbeAck::body_len(&header).map_err(io::Error::other)?;
        let mut body = vec![0; len];
        stream.read_exact(&mut body).await?;
        ProbeAck::decode_body(&body).map_err(io::Error::other)
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    ack.verify(token, nonce, boot_id).map_err(io::Error::other)
}

fn random_nonce() -> io::Result<ProbeNonce> {
    let mut bytes = [0; PROBE_NONCE_LEN];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(ProbeNonce::from_bytes(bytes))
}

async fn connect_async(vm: u128, port: u32, timeout_ms: u32) -> io::Result<TcpStream> {
    let stream = tokio::task::spawn_blocking(move || connect_blocking(vm, port, timeout_ms))
        .await
        .map_err(io::Error::other)??;
    stream.set_nonblocking(true)?;
    TcpStream::from_std(stream)
}

fn connect_blocking(vm: u128, port: u32, timeout_ms: u32) -> io::Result<std::net::TcpStream> {
    ensure_winsock()?;
    let socket = unsafe {
        WSASocketW(
            AF_HYPERV,
            SOCK_STREAM.0,
            HV_PROTOCOL_RAW,
            None,
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        )
    }
    .map_err(io::Error::from)?;
    // SAFETY: WSASocketW returned a fresh socket that nothing else owns; the TcpStream closes it.
    let stream = unsafe { std::net::TcpStream::from_raw_socket(socket.0 as RawSocket) };
    let timeout = timeout_ms.to_ne_bytes();
    if unsafe {
        setsockopt(
            socket,
            HV_PROTOCOL_RAW,
            HVSOCKET_CONNECT_TIMEOUT,
            Some(&timeout),
        )
    } != 0
    {
        return Err(last_error());
    }
    let address = SockaddrHv {
        family: AF_HYPERV as u16,
        reserved: 0,
        vm_id: GUID::from_u128(vm),
        service_id: service_id(port),
    };
    let len = i32::try_from(size_of::<SockaddrHv>()).map_err(io::Error::other)?;
    if unsafe { connect(socket, (&raw const address).cast::<SOCKADDR>(), len) } != 0 {
        return Err(last_error());
    }
    Ok(stream)
}

fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0)
}

fn ensure_winsock() -> io::Result<()> {
    static STARTED: OnceLock<i32> = OnceLock::new();
    let status = *STARTED.get_or_init(|| {
        let mut data = WSADATA::default();
        unsafe { WSAStartup(0x0202, &raw mut data) }
    });
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status))
    }
}

fn service_id(port: u32) -> GUID {
    GUID::from_u128(VSOCK_TEMPLATE | (u128::from(port) << 96))
}

/// Subkeys of the volatile HCS store, one per running compute system; readable unelevated.
fn compute_systems() -> io::Result<Vec<u128>> {
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!(
                r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\HostComputeService\VolatileStore\ComputeSystem"
            ),
            Some(0),
            KEY_READ,
            &raw mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let key = OwnedKey(key);
    let mut found = Vec::new();
    for index in 0.. {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &raw mut len,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status.0 as i32));
        }
        let name = String::from_utf16_lossy(&name[..len as usize]);
        if let Some(guid) = parse_guid(&name) {
            found.push(guid);
        }
    }
    Ok(found)
}

struct OwnedKey(HKEY);

impl Drop for OwnedKey {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn parse_guid(text: &str) -> Option<u128> {
    let text = text.trim().trim_start_matches('{').trim_end_matches('}');
    let groups: Vec<&str> = text.split('-').collect();
    let lengths: Vec<usize> = groups.iter().map(|g| g.len()).collect();
    if lengths != [8, 4, 4, 4, 12] {
        return None;
    }
    u128::from_str_radix(&groups.concat(), 16).ok()
}

fn format_guid(value: u128) -> String {
    let hex = format!("{value:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    )
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;
    use wisp_agent_proto::{PREAMBLE_LEN, ProbeError, ProtocolVersion, TOKEN_LEN};

    use super::*;

    #[test]
    fn port_service_ids_use_the_vsock_template() {
        let id = service_id(0x4000_1234);
        assert_eq!(
            id,
            GUID::from_u128(0x4000_1234_facb_11e6_bd58_6400_6a79_86d3),
        );
        assert_eq!(id.data1, 0x4000_1234);
        assert_eq!(id.data2, 0xfacb);
    }

    #[test]
    fn parses_registry_guid_names() {
        let value = 0xda06_b9d2_0000_4000_8000_0123_4567_89ab;
        for text in [
            "DA06B9D2-0000-4000-8000-0123456789AB",
            "{da06b9d2-0000-4000-8000-0123456789ab}",
        ] {
            assert_eq!(parse_guid(text), Some(value), "{text}");
        }
        assert_eq!(format_guid(value), "da06b9d2-0000-4000-8000-0123456789ab");
        for text in ["", "not-a-guid", "DA06B9D2000040008000012345678 9AB"] {
            assert_eq!(parse_guid(text), None, "{text}");
        }
    }

    const TOKEN: Token = Token::from_bytes([0x3c; TOKEN_LEN]);
    const LIMIT: Duration = Duration::from_secs(5);

    /// Runs [`challenge`] against a fake listener that answers with `answer(nonce)`. Returns
    /// the result and every byte the host sent.
    async fn challenge_fake(
        answer: impl FnOnce(ProbeNonce) -> ProbeAck + Send + 'static,
        boot_id: Option<&str>,
    ) -> (io::Result<()>, Vec<u8>) {
        let (mut host, mut agent) = duplex(4096);
        let fake = tokio::spawn(async move {
            let mut bytes = [0; PREAMBLE_LEN];
            agent.read_exact(&mut bytes).await.unwrap();
            let nonce = Preamble::decode(&bytes).unwrap().nonce().unwrap();
            agent
                .write_all(&answer(nonce).encode().unwrap())
                .await
                .unwrap();
            let mut rest = Vec::new();
            agent.shutdown().await.unwrap();
            agent.read_to_end(&mut rest).await.unwrap();
            [&bytes[..], &rest].concat()
        });
        let nonce = random_nonce().unwrap();
        let result = challenge(&mut host, &TOKEN, &nonce, boot_id, LIMIT).await;
        drop(host);
        (result, fake.await.unwrap())
    }

    fn probe_error(result: io::Result<()>) -> ProbeError {
        let error = result.unwrap_err();
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<ProbeError>())
            .unwrap_or_else(|| panic!("not a probe error: {error}"))
            .clone()
    }

    #[tokio::test]
    async fn the_engine_vm_proves_the_token_without_receiving_it() {
        let (result, sent) = challenge_fake(
            |nonce| ProbeAck::answer(&TOKEN, &nonce, "0.1.0", Some("boot".to_owned())),
            Some("boot"),
        )
        .await;
        result.unwrap();
        assert_eq!(sent.len(), PREAMBLE_LEN);
        assert!(
            !sent.windows(TOKEN_LEN).any(|w| w == TOKEN.as_bytes()),
            "the probe must not carry the token",
        );
    }

    #[tokio::test]
    async fn a_listener_without_the_token_is_not_the_engine_vm() {
        let other = Token::from_bytes([0x3d; TOKEN_LEN]);
        let (result, _) = challenge_fake(
            move |nonce| ProbeAck::answer(&other, &nonce, "0.1.0", Some("boot".to_owned())),
            Some("boot"),
        )
        .await;
        assert_eq!(probe_error(result), ProbeError::WrongProof);
    }

    #[tokio::test]
    async fn an_answer_without_proof_or_boot_id_does_not_pass() {
        let (result, _) = challenge_fake(
            |_| ProbeAck {
                protocol_version: ProtocolVersion { major: 1, minor: 0 },
                agent_version: "0.1.0".to_owned(),
                boot_id: Some("boot".to_owned()),
                proof: None,
            },
            Some("boot"),
        )
        .await;
        assert!(matches!(probe_error(result), ProbeError::MissingProof(_)));

        let (result, _) = challenge_fake(
            |nonce| ProbeAck::answer(&TOKEN, &nonce, "0.1.0", None),
            Some("boot"),
        )
        .await;
        assert_eq!(probe_error(result), ProbeError::OtherBoot { found: None });

        let (result, _) = challenge_fake(
            |nonce| ProbeAck::answer(&TOKEN, &nonce, "0.1.0", Some("old".to_owned())),
            Some("boot"),
        )
        .await;
        assert_eq!(
            probe_error(result),
            ProbeError::OtherBoot {
                found: Some("old".to_owned()),
            },
        );
    }

    #[test]
    fn nonces_are_fresh() {
        assert_ne!(random_nonce().unwrap(), random_nonce().unwrap());
    }

    #[test]
    fn reads_the_compute_system_key() {
        match compute_systems() {
            Ok(systems) => eprintln!("{} compute systems", systems.len()),
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}"),
        }
    }
}
