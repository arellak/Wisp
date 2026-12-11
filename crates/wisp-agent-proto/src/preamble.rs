//! The first bytes on every vsock connection (ADR-011): `magic | kind | token`, or
//! `magic | H | nonce` for a probe, which the agent answers with a [`ProbeAck`] that proves it
//! knows the token without revealing it.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{
    control::{PROTOCOL_VERSION, ProtocolVersion},
    hmac::{MAC_LEN, hmac_sha256},
    token::{self, TOKEN_LEN, Token},
};

pub const PREAMBLE_MAGIC: [u8; 4] = *b"WSPD";
pub const PREAMBLE_LEN: usize = PREAMBLE_MAGIC.len() + 1 + TOKEN_LEN;
pub const PROBE_ACK_MAGIC: [u8; 4] = *b"WSPA";
const PROBE_ACK_MAX_LEN: usize = 4096;
pub const PROBE_NONCE_LEN: usize = TOKEN_LEN;
const PROBE_PROOF_LABEL: &[u8] = b"wisp-probe-v1\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreambleKind {
    /// Splice the rest of the connection to dockerd's socket.
    Data,
    /// VM discovery: the 32 bytes are a [`ProbeNonce`]; the agent answers with a [`ProbeAck`]
    /// and closes.
    Probe,
    /// `--control vsock:<port>`: the token is the control secret delivered out of band.
    Control,
}

impl PreambleKind {
    fn to_byte(self) -> u8 {
        match self {
            Self::Data => b'D',
            Self::Probe => b'H',
            Self::Control => b'C',
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            b'D' => Some(Self::Data),
            b'H' => Some(Self::Probe),
            b'C' => Some(Self::Control),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreambleError {
    #[error("bad preamble magic")]
    BadMagic,
    #[error("unknown preamble kind {0:#04x}")]
    UnknownKind(u8),
    #[error("probe answer of {0} bytes is too large")]
    TooLarge(usize),
    #[error("cannot decode the probe answer: {0}")]
    Decode(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preamble {
    pub kind: PreambleKind,
    /// The token (`D`), the control secret (`C`) or the probe nonce (`H`).
    pub token: [u8; TOKEN_LEN],
}

impl Preamble {
    pub fn new(kind: PreambleKind, token: &Token) -> Self {
        Self {
            kind,
            token: *token.as_bytes(),
        }
    }

    pub fn probe(nonce: &ProbeNonce) -> Self {
        Self {
            kind: PreambleKind::Probe,
            token: nonce.0,
        }
    }

    pub fn nonce(&self) -> Option<ProbeNonce> {
        (self.kind == PreambleKind::Probe).then_some(ProbeNonce(self.token))
    }

    pub fn encode(&self) -> [u8; PREAMBLE_LEN] {
        let mut out = [0; PREAMBLE_LEN];
        out[..4].copy_from_slice(&PREAMBLE_MAGIC);
        out[4] = self.kind.to_byte();
        out[5..].copy_from_slice(&self.token);
        out
    }

    /// Parses the layout only. The receiver checks the token with [`Token::ct_eq`].
    pub fn decode(bytes: &[u8; PREAMBLE_LEN]) -> Result<Self, PreambleError> {
        if bytes[..4] != PREAMBLE_MAGIC {
            return Err(PreambleError::BadMagic);
        }
        let kind = PreambleKind::from_byte(bytes[4]).ok_or(PreambleError::UnknownKind(bytes[4]))?;
        let mut token = [0; TOKEN_LEN];
        token.copy_from_slice(&bytes[5..]);
        Ok(Self { kind, token })
    }
}

/// A fresh random challenge per probe, chosen by wispd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeNonce([u8; PROBE_NONCE_LEN]);

impl ProbeNonce {
    pub const fn from_bytes(bytes: [u8; PROBE_NONCE_LEN]) -> Self {
        Self(bytes)
    }
}

/// `HMAC-SHA256(token, "wisp-probe-v1\0" | nonce)`: shows that the agent knows the token
/// without revealing it. On the wire it is 64 hex digits.
#[derive(Clone, PartialEq, Eq)]
pub struct ProbeProof([u8; MAC_LEN]);

impl ProbeProof {
    pub fn new(token: &Token, nonce: &ProbeNonce) -> Self {
        Self(hmac_sha256(
            token.as_bytes(),
            &[PROBE_PROOF_LABEL, &nonce.0],
        ))
    }

    pub fn verify(&self, token: &Token, nonce: &ProbeNonce) -> bool {
        token::ct_eq(&self.0, &Self::new(token, nonce).0)
    }
}

impl fmt::Debug for ProbeProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ProbeProof({})", token::to_hex(&self.0))
    }
}

impl Serialize for ProbeProof {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&token::to_hex(&self.0))
    }
}

impl<'de> Deserialize<'de> for ProbeProof {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        token::from_hex(&text)
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom("a probe proof is 64 hex digits"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProbeError {
    #[error("the agent sent no proof of the token (protocol {0})")]
    MissingProof(ProtocolVersion),
    #[error("the peer does not know the token")]
    WrongProof,
    #[error("an agent with another boot id ({}) answered", found.as_deref().unwrap_or("none"))]
    OtherBoot { found: Option<String> },
}

/// The agent's answer to a probe: `"WSPA" | len: u16 BE | JSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeAck {
    pub protocol_version: ProtocolVersion,
    pub agent_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    /// Since protocol 1.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<ProbeProof>,
}

impl ProbeAck {
    pub const HEADER_LEN: usize = 6;

    pub fn answer(
        token: &Token,
        nonce: &ProbeNonce,
        agent_version: impl Into<String>,
        boot_id: Option<String>,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            agent_version: agent_version.into(),
            boot_id,
            proof: Some(ProbeProof::new(token, nonce)),
        }
    }

    /// wispd's check: the answer proves the token for this nonce, and comes from the boot the
    /// carrier's `hello` reported, when it reported one.
    pub fn verify(
        &self,
        token: &Token,
        nonce: &ProbeNonce,
        boot_id: Option<&str>,
    ) -> Result<(), ProbeError> {
        let proof = self
            .proof
            .as_ref()
            .ok_or(ProbeError::MissingProof(self.protocol_version))?;
        if !proof.verify(token, nonce) {
            return Err(ProbeError::WrongProof);
        }
        match boot_id {
            Some(expected) if self.boot_id.as_deref() != Some(expected) => {
                Err(ProbeError::OtherBoot {
                    found: self.boot_id.clone(),
                })
            }
            _ => Ok(()),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, PreambleError> {
        let body = serde_json::to_vec(self).map_err(|e| PreambleError::Decode(e.to_string()))?;
        let len = u16::try_from(body.len())
            .ok()
            .filter(|len| usize::from(*len) <= PROBE_ACK_MAX_LEN)
            .ok_or(PreambleError::TooLarge(body.len()))?;
        let mut out = Vec::with_capacity(Self::HEADER_LEN + body.len());
        out.extend_from_slice(&PROBE_ACK_MAGIC);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Returns the length of the JSON body that follows the header.
    pub fn body_len(header: &[u8; Self::HEADER_LEN]) -> Result<usize, PreambleError> {
        if header[..4] != PROBE_ACK_MAGIC {
            return Err(PreambleError::BadMagic);
        }
        let len = usize::from(u16::from_be_bytes([header[4], header[5]]));
        if len > PROBE_ACK_MAX_LEN {
            return Err(PreambleError::TooLarge(len));
        }
        Ok(len)
    }

    pub fn decode_body(body: &[u8]) -> Result<Self, PreambleError> {
        serde_json::from_slice(body).map_err(|e| PreambleError::Decode(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preamble_is_37_bytes() {
        let token = Token::from_bytes([7; TOKEN_LEN]);
        let bytes = Preamble::new(PreambleKind::Data, &token).encode();
        assert_eq!(bytes.len(), 37);
        assert_eq!(&bytes[..5], b"WSPDD");
        let decoded = Preamble::decode(&bytes).unwrap();
        assert_eq!(decoded.kind, PreambleKind::Data);
        assert!(token.ct_eq(&decoded.token));
    }

    #[test]
    fn rejects_bad_preambles() {
        let token = Token::from_bytes([7; TOKEN_LEN]);
        let mut bytes = Preamble::new(PreambleKind::Probe, &token).encode();
        bytes[4] = b'X';
        assert_eq!(
            Preamble::decode(&bytes),
            Err(PreambleError::UnknownKind(b'X')),
        );
        bytes[0] = b'G';
        assert_eq!(Preamble::decode(&bytes), Err(PreambleError::BadMagic));
    }

    #[test]
    fn control_preamble_round_trip() {
        let secret = Token::from_bytes([9; TOKEN_LEN]);
        let bytes = Preamble::new(PreambleKind::Control, &secret).encode();
        assert_eq!(&bytes[..5], b"WSPDC");
        let decoded = Preamble::decode(&bytes).unwrap();
        assert_eq!(decoded.kind, PreambleKind::Control);
        assert!(secret.ct_eq(&decoded.token));
    }

    const TOKEN: Token = Token::from_bytes([7; TOKEN_LEN]);
    const NONCE: ProbeNonce = ProbeNonce::from_bytes([0x42; PROBE_NONCE_LEN]);
    const BOOT: &str = "b7e0d2c4-0000-4000-8000-000000000000";

    #[test]
    fn probe_preamble_carries_the_nonce_not_the_token() {
        let bytes = Preamble::probe(&NONCE).encode();
        assert_eq!(&bytes[..5], b"WSPDH");
        assert_eq!(&bytes[5..], &[0x42; PROBE_NONCE_LEN]);
        let decoded = Preamble::decode(&bytes).unwrap();
        assert_eq!(decoded.nonce(), Some(NONCE));
        assert_eq!(Preamble::new(PreambleKind::Data, &TOKEN).nonce(), None);
    }

    #[test]
    fn a_proof_binds_the_token_and_the_nonce() {
        let proof = ProbeProof::new(&TOKEN, &NONCE);
        assert!(proof.verify(&TOKEN, &NONCE));
        assert!(!proof.verify(&Token::from_bytes([8; TOKEN_LEN]), &NONCE));
        assert!(!proof.verify(&TOKEN, &ProbeNonce::from_bytes([0x43; PROBE_NONCE_LEN])));
        let hex = serde_json::to_string(&proof).unwrap();
        assert!(!hex.contains(&TOKEN.to_hex()));
        assert_eq!(serde_json::from_str::<ProbeProof>(&hex).unwrap(), proof);
        assert!(serde_json::from_str::<ProbeProof>("\"00\"").is_err());
    }

    #[test]
    fn verify_needs_the_proof_and_the_boot_id() {
        let ack = ProbeAck::answer(&TOKEN, &NONCE, "0.1.0", Some(BOOT.to_owned()));
        assert_eq!(ack.verify(&TOKEN, &NONCE, Some(BOOT)), Ok(()));
        assert_eq!(ack.verify(&TOKEN, &NONCE, None), Ok(()));
        assert_eq!(
            ack.verify(&Token::from_bytes([8; TOKEN_LEN]), &NONCE, Some(BOOT)),
            Err(ProbeError::WrongProof),
        );
        assert_eq!(
            ack.verify(&TOKEN, &NONCE, Some("other")),
            Err(ProbeError::OtherBoot {
                found: Some(BOOT.to_owned()),
            }),
        );

        let anonymous = ProbeAck::answer(&TOKEN, &NONCE, "0.1.0", None);
        assert_eq!(
            anonymous.verify(&TOKEN, &NONCE, Some(BOOT)),
            Err(ProbeError::OtherBoot { found: None }),
        );

        let old = ProbeAck {
            protocol_version: ProtocolVersion { major: 1, minor: 0 },
            agent_version: "0.1.0".to_owned(),
            boot_id: Some(BOOT.to_owned()),
            proof: None,
        };
        assert_eq!(
            old.verify(&TOKEN, &NONCE, Some(BOOT)),
            Err(ProbeError::MissingProof(old.protocol_version)),
        );
    }

    #[test]
    fn probe_ack_round_trip() {
        let ack = ProbeAck::answer(&TOKEN, &NONCE, "0.1.0", Some(BOOT.to_owned()));
        let bytes = ack.encode().unwrap();
        let header = bytes.first_chunk::<{ ProbeAck::HEADER_LEN }>().unwrap();
        let len = ProbeAck::body_len(header).unwrap();
        assert_eq!(len, bytes.len() - ProbeAck::HEADER_LEN);
        assert_eq!(
            ProbeAck::decode_body(&bytes[ProbeAck::HEADER_LEN..]).unwrap(),
            ack,
        );
    }
}
