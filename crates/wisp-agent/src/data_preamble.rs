//! The preamble of a vsock data connection (docs/agent-protocol.md). `D` presents the token
//! and gets dockerd; `H` brings a nonce and gets a [`ProbeAck`] that proves the token, so wispd
//! never sends the token to a VM before the agent there has proven itself (GH-24).

use std::{io, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};
use wisp_agent_proto::{PREAMBLE_LEN, Preamble, PreambleError, PreambleKind, ProbeAck, Token};

pub const PREAMBLE_TIMEOUT: Duration = Duration::from_secs(2);

/// What the agent tells a probing host besides the proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeIdentity {
    pub agent_version: String,
    pub boot_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accepted {
    /// The host presented the token: splice the connection to dockerd.
    Data,
    /// The probe was answered; the connection is done.
    Probed,
}

#[derive(Debug, thiserror::Error)]
pub enum DataPreambleError {
    #[error("no preamble within {0:?}")]
    Timeout(Duration),
    #[error("cannot read the preamble: {0}")]
    Read(#[source] io::Error),
    #[error(transparent)]
    Preamble(#[from] PreambleError),
    #[error("a {0:?} preamble on a data connection")]
    WrongKind(PreambleKind),
    #[error("wrong token")]
    WrongToken,
    #[error("cannot answer the probe: {0}")]
    Answer(#[source] io::Error),
}

/// Reads the 37-byte preamble within `limit`. Answers a probe; checks a data token in
/// constant time. The caller closes the connection on an error, without an answer.
pub async fn accept<S>(
    stream: &mut S,
    token: &Token,
    identity: &ProbeIdentity,
    limit: Duration,
) -> Result<Accepted, DataPreambleError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut bytes = [0; PREAMBLE_LEN];
    timeout(limit, stream.read_exact(&mut bytes))
        .await
        .map_err(|_| DataPreambleError::Timeout(limit))?
        .map_err(DataPreambleError::Read)?;
    let preamble = Preamble::decode(&bytes)?;
    match preamble.kind {
        PreambleKind::Data if token.ct_eq(&preamble.token) => Ok(Accepted::Data),
        PreambleKind::Data => Err(DataPreambleError::WrongToken),
        PreambleKind::Probe => {
            let nonce = preamble
                .nonce()
                .ok_or(DataPreambleError::WrongKind(preamble.kind))?;
            let ack = ProbeAck::answer(
                token,
                &nonce,
                identity.agent_version.clone(),
                identity.boot_id.clone(),
            )
            .encode()?;
            stream
                .write_all(&ack)
                .await
                .map_err(DataPreambleError::Answer)?;
            let _ = stream.shutdown().await;
            Ok(Accepted::Probed)
        }
        PreambleKind::Control => Err(DataPreambleError::WrongKind(preamble.kind)),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;
    use wisp_agent_proto::{PROTOCOL_VERSION, ProbeError, ProbeNonce, TOKEN_LEN};

    use super::*;

    const TOKEN: Token = Token::from_bytes([0x11; TOKEN_LEN]);
    const NONCE: ProbeNonce = ProbeNonce::from_bytes([0x99; 32]);

    fn identity() -> ProbeIdentity {
        ProbeIdentity {
            agent_version: "0.1.0".to_owned(),
            boot_id: Some("boot-1".to_owned()),
        }
    }

    async fn read_ack(host: &mut tokio::io::DuplexStream) -> ProbeAck {
        let mut answer = Vec::new();
        host.read_to_end(&mut answer).await.unwrap();
        let header = answer.first_chunk::<{ ProbeAck::HEADER_LEN }>().unwrap();
        let len = ProbeAck::body_len(header).unwrap();
        assert_eq!(answer.len(), ProbeAck::HEADER_LEN + len);
        ProbeAck::decode_body(&answer[ProbeAck::HEADER_LEN..]).unwrap()
    }

    #[tokio::test]
    async fn a_probe_gets_a_proof_without_presenting_the_token() {
        let (mut host, mut agent) = duplex(4096);
        host.write_all(&Preamble::probe(&NONCE).encode())
            .await
            .unwrap();
        let accepted = accept(&mut agent, &TOKEN, &identity(), PREAMBLE_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(accepted, Accepted::Probed);
        drop(agent);
        let ack = read_ack(&mut host).await;
        assert_eq!(ack.protocol_version, PROTOCOL_VERSION);
        assert_eq!(ack.boot_id.as_deref(), Some("boot-1"));
        assert_eq!(ack.verify(&TOKEN, &NONCE, Some("boot-1")), Ok(()));
        let other = Token::from_bytes([0x12; TOKEN_LEN]);
        assert_eq!(
            ack.verify(&other, &NONCE, Some("boot-1")),
            Err(ProbeError::WrongProof),
        );
    }

    #[tokio::test]
    async fn data_needs_the_token() {
        let (mut host, mut agent) = duplex(4096);
        host.write_all(&Preamble::new(PreambleKind::Data, &TOKEN).encode())
            .await
            .unwrap();
        assert_eq!(
            accept(&mut agent, &TOKEN, &identity(), PREAMBLE_TIMEOUT)
                .await
                .unwrap(),
            Accepted::Data,
        );

        let (mut host, mut agent) = duplex(4096);
        let other = Token::from_bytes([0x12; TOKEN_LEN]);
        host.write_all(&Preamble::new(PreambleKind::Data, &other).encode())
            .await
            .unwrap();
        assert!(matches!(
            accept(&mut agent, &TOKEN, &identity(), PREAMBLE_TIMEOUT).await,
            Err(DataPreambleError::WrongToken),
        ));
    }

    #[tokio::test]
    async fn control_preambles_and_garbage_get_no_answer() {
        let (mut host, mut agent) = duplex(4096);
        host.write_all(&Preamble::new(PreambleKind::Control, &TOKEN).encode())
            .await
            .unwrap();
        assert!(matches!(
            accept(&mut agent, &TOKEN, &identity(), PREAMBLE_TIMEOUT).await,
            Err(DataPreambleError::WrongKind(PreambleKind::Control)),
        ));
        drop(agent);
        let mut answer = Vec::new();
        host.read_to_end(&mut answer).await.unwrap();
        assert!(answer.is_empty());

        let mut garbage = &[b'X'; PREAMBLE_LEN][..];
        let mut stream = tokio::io::join(&mut garbage, tokio::io::sink());
        assert!(matches!(
            accept(&mut stream, &TOKEN, &identity(), PREAMBLE_TIMEOUT).await,
            Err(DataPreambleError::Preamble(PreambleError::BadMagic)),
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_a_silent_peer() {
        let (_host, mut agent) = duplex(64);
        assert!(matches!(
            accept(&mut agent, &TOKEN, &identity(), PREAMBLE_TIMEOUT).await,
            Err(DataPreambleError::Timeout(_)),
        ));
    }
}
