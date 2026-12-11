//! The first bytes on every vsock connection (ADR-011): `magic | kind | token`.

use serde::{Deserialize, Serialize};

use crate::{
    control::ProtocolVersion,
    token::{TOKEN_LEN, Token},
};

pub const PREAMBLE_MAGIC: [u8; 4] = *b"WSPD";
pub const PREAMBLE_LEN: usize = PREAMBLE_MAGIC.len() + 1 + TOKEN_LEN;
pub const PROBE_ACK_MAGIC: [u8; 4] = *b"WSPA";
const PROBE_ACK_MAX_LEN: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreambleKind {
    /// Splice the rest of the connection to dockerd's socket.
    Data,
    /// VM discovery: the agent answers with a [`ProbeAck`] and closes.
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
    pub token: [u8; TOKEN_LEN],
}

impl Preamble {
    pub fn new(kind: PreambleKind, token: &Token) -> Self {
        Self {
            kind,
            token: *token.as_bytes(),
        }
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

/// The agent's answer to a probe: `"WSPA" | len: u16 BE | JSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeAck {
    pub protocol_version: ProtocolVersion,
    pub agent_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

impl ProbeAck {
    pub const HEADER_LEN: usize = 6;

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
    use crate::control::PROTOCOL_VERSION;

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

    #[test]
    fn probe_ack_round_trip() {
        let ack = ProbeAck {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "0.1.0".to_owned(),
            boot_id: Some("b7e0d2c4-0000-4000-8000-000000000000".to_owned()),
        };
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
