//! Frames of the agent carrier: the control channel on stream 0 and, for the stdio fallback,
//! Docker connections as streams. All integers are big-endian.

use std::fmt;

use serde::{Serialize, de::DeserializeOwned};

/// Both sides write this before their first frame. wispd treats anything else as a carrier
/// failure, because `wsl.exe` prints its own errors (UTF-16LE) on stdout.
pub const CARRIER_MAGIC: [u8; 8] = *b"WISPMUX\x01";
/// `stream_id: u32 | kind: u8 | len: u32`.
pub const HEADER_LEN: usize = 9;
/// Largest `DATA` payload on a Docker stream.
pub const MAX_DATA_LEN: usize = 64 * 1024;
/// Largest payload of any frame. Control messages may use all of it.
pub const MAX_PAYLOAD_LEN: usize = 1024 * 1024;
/// Send credit each side starts with per Docker stream.
pub const INITIAL_WINDOW: u32 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamId(pub u32);

impl StreamId {
    pub const CONTROL: Self = Self(0);

    pub fn is_control(self) -> bool {
        self == Self::CONTROL
    }
}

impl fmt::Display for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameKind {
    /// host → agent: open a stream to a [`Target`]; `DATA` may follow at once.
    Open = 1,
    Data = 2,
    /// The sender sends no more `DATA` on this stream (half-close).
    Fin = 3,
    /// Abort the stream: `u32` [`ResetCode`] and an optional UTF-8 reason.
    Rst = 4,
    /// `u32` credit increment for the receiver's `DATA`.
    Window = 5,
    /// `u64` nonce, stream 0 only.
    Ping = 6,
    /// The nonce of the `PING` it answers.
    Pong = 7,
}

impl TryFrom<u8> for FrameKind {
    type Error = MuxError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            1 => Self::Open,
            2 => Self::Data,
            3 => Self::Fin,
            4 => Self::Rst,
            5 => Self::Window,
            6 => Self::Ping,
            7 => Self::Pong,
            other => return Err(MuxError::UnknownKind(other)),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// dockerd's API socket.
    Docker,
}

impl Target {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Docker => "docker",
        }
    }

    pub fn parse(name: &[u8]) -> Option<Self> {
        match name {
            b"docker" => Some(Self::Docker),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResetCode {
    Aborted,
    ConnectFailed,
    UnknownTarget,
    UnknownStream,
    FlowControl,
    Protocol,
    Other(u32),
}

impl ResetCode {
    pub fn to_u32(self) -> u32 {
        match self {
            Self::Aborted => 1,
            Self::ConnectFailed => 2,
            Self::UnknownTarget => 3,
            Self::UnknownStream => 4,
            Self::FlowControl => 5,
            Self::Protocol => 6,
            Self::Other(code) => code,
        }
    }

    pub fn from_u32(code: u32) -> Self {
        match code {
            1 => Self::Aborted,
            2 => Self::ConnectFailed,
            3 => Self::UnknownTarget,
            4 => Self::UnknownStream,
            5 => Self::FlowControl,
            6 => Self::Protocol,
            other => Self::Other(other),
        }
    }
}

impl fmt::Display for ResetCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Aborted => "aborted",
            Self::ConnectFailed => "connect_failed",
            Self::UnknownTarget => "unknown_target",
            Self::UnknownStream => "unknown_stream",
            Self::FlowControl => "flow_control",
            Self::Protocol => "protocol",
            Self::Other(code) => return write!(f, "code {code}"),
        };
        f.write_str(name)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MuxError {
    #[error("the carrier did not start with the WISPMUX magic (got {0:02x?})")]
    BadMagic(Vec<u8>),
    #[error("unknown frame kind {0}")]
    UnknownKind(u8),
    #[error("frame payload of {len} bytes exceeds the limit of {max} bytes")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("invalid {kind:?} payload: {reason}")]
    InvalidPayload {
        kind: FrameKind,
        reason: &'static str,
    },
    #[error("cannot encode a control message: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("cannot decode a control message: {0}")]
    Decode(#[source] serde_json::Error),
}

pub fn check_magic(bytes: &[u8]) -> Result<(), MuxError> {
    if bytes == CARRIER_MAGIC {
        Ok(())
    } else {
        Err(MuxError::BadMagic(bytes.to_vec()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub stream: StreamId,
    pub kind: FrameKind,
    pub len: usize,
}

impl FrameHeader {
    pub fn parse(bytes: &[u8; HEADER_LEN]) -> Result<Self, MuxError> {
        let [s0, s1, s2, s3, kind, l0, l1, l2, l3] = *bytes;
        let len = u32::from_be_bytes([l0, l1, l2, l3]) as usize;
        let kind = FrameKind::try_from(kind)?;
        check_len(kind, len)?;
        Ok(Self {
            stream: StreamId(u32::from_be_bytes([s0, s1, s2, s3])),
            kind,
            len,
        })
    }
}

fn check_len(kind: FrameKind, len: usize) -> Result<(), MuxError> {
    let max = match kind {
        FrameKind::Open | FrameKind::Data | FrameKind::Rst => MAX_PAYLOAD_LEN,
        FrameKind::Fin => 0,
        FrameKind::Window => 4,
        FrameKind::Ping | FrameKind::Pong => 8,
    };
    if len > max {
        return Err(MuxError::PayloadTooLarge { len, max });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub stream: StreamId,
    pub kind: FrameKind,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(stream: StreamId, kind: FrameKind, payload: Vec<u8>) -> Self {
        Self {
            stream,
            kind,
            payload,
        }
    }

    /// A control message: one `DATA` frame on stream 0 holding one JSON document.
    pub fn control<T: Serialize>(message: &T) -> Result<Self, MuxError> {
        let payload = serde_json::to_vec(message).map_err(MuxError::Encode)?;
        check_len(FrameKind::Data, payload.len())?;
        Ok(Self::new(StreamId::CONTROL, FrameKind::Data, payload))
    }

    pub fn open(stream: StreamId, target: Target) -> Self {
        Self::new(stream, FrameKind::Open, target.as_str().as_bytes().to_vec())
    }

    pub fn data(stream: StreamId, payload: Vec<u8>) -> Self {
        Self::new(stream, FrameKind::Data, payload)
    }

    pub fn fin(stream: StreamId) -> Self {
        Self::new(stream, FrameKind::Fin, Vec::new())
    }

    pub fn rst(stream: StreamId, code: ResetCode, reason: &str) -> Self {
        let mut payload = code.to_u32().to_be_bytes().to_vec();
        payload.extend_from_slice(reason.as_bytes());
        payload.truncate(MAX_PAYLOAD_LEN);
        Self::new(stream, FrameKind::Rst, payload)
    }

    pub fn window(stream: StreamId, increment: u32) -> Self {
        Self::new(stream, FrameKind::Window, increment.to_be_bytes().to_vec())
    }

    pub fn ping(nonce: u64) -> Self {
        Self::new(
            StreamId::CONTROL,
            FrameKind::Ping,
            nonce.to_be_bytes().to_vec(),
        )
    }

    pub fn pong(nonce: u64) -> Self {
        Self::new(
            StreamId::CONTROL,
            FrameKind::Pong,
            nonce.to_be_bytes().to_vec(),
        )
    }

    pub fn decode_control<T: DeserializeOwned>(&self) -> Result<T, MuxError> {
        if !self.stream.is_control() || self.kind != FrameKind::Data {
            return Err(MuxError::InvalidPayload {
                kind: self.kind,
                reason: "control messages are DATA frames on stream 0",
            });
        }
        serde_json::from_slice(&self.payload).map_err(MuxError::Decode)
    }

    pub fn target(&self) -> Result<Option<Target>, MuxError> {
        self.expect_kind(FrameKind::Open)?;
        Ok(Target::parse(&self.payload))
    }

    pub fn window_increment(&self) -> Result<u32, MuxError> {
        self.expect_kind(FrameKind::Window)?;
        self.payload
            .as_slice()
            .try_into()
            .map(u32::from_be_bytes)
            .map_err(|_| MuxError::InvalidPayload {
                kind: self.kind,
                reason: "WINDOW carries a u32",
            })
    }

    pub fn nonce(&self) -> Result<u64, MuxError> {
        if !matches!(self.kind, FrameKind::Ping | FrameKind::Pong) {
            return Err(self.wrong_kind());
        }
        self.payload
            .as_slice()
            .try_into()
            .map(u64::from_be_bytes)
            .map_err(|_| MuxError::InvalidPayload {
                kind: self.kind,
                reason: "PING and PONG carry a u64",
            })
    }

    pub fn reset(&self) -> Result<(ResetCode, String), MuxError> {
        self.expect_kind(FrameKind::Rst)?;
        let Some((code, reason)) = self.payload.split_first_chunk::<4>() else {
            return Err(MuxError::InvalidPayload {
                kind: self.kind,
                reason: "RST carries a u32 code",
            });
        };
        Ok((
            ResetCode::from_u32(u32::from_be_bytes(*code)),
            String::from_utf8_lossy(reason).into_owned(),
        ))
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), MuxError> {
        check_len(self.kind, self.payload.len())?;
        out.reserve(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.stream.0.to_be_bytes());
        out.push(self.kind as u8);
        out.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.payload);
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, MuxError> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    fn expect_kind(&self, kind: FrameKind) -> Result<(), MuxError> {
        if self.kind == kind {
            Ok(())
        } else {
            Err(self.wrong_kind())
        }
    }

    fn wrong_kind(&self) -> MuxError {
        MuxError::InvalidPayload {
            kind: self.kind,
            reason: "accessor called on the wrong frame kind",
        }
    }
}

/// Incremental decoder: feed it whatever the carrier returned and take complete frames out.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    start: usize,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if self.start > 0 && self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes received but not yet returned as a frame.
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.start
    }

    pub fn next_frame(&mut self) -> Result<Option<Frame>, MuxError> {
        let pending = &self.buf[self.start..];
        let Some(header) = pending.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        let header = FrameHeader::parse(header)?;
        let end = HEADER_LEN + header.len;
        if pending.len() < end {
            return Ok(None);
        }
        let payload = pending[HEADER_LEN..end].to_vec();
        self.start += end;
        if self.start > 64 * 1024 && self.start * 2 > self.buf.len() {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        Ok(Some(Frame::new(header.stream, header.kind, payload)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{AgentHello, AgentMessage, PROTOCOL_VERSION};

    #[test]
    fn reset_codes_display_their_wire_names() {
        let cases = [
            (ResetCode::Aborted, "aborted"),
            (ResetCode::ConnectFailed, "connect_failed"),
            (ResetCode::UnknownTarget, "unknown_target"),
            (ResetCode::UnknownStream, "unknown_stream"),
            (ResetCode::FlowControl, "flow_control"),
            (ResetCode::Protocol, "protocol"),
            (ResetCode::Other(77), "code 77"),
        ];
        for (code, name) in cases {
            assert_eq!(code.to_string(), name);
            assert_eq!(ResetCode::from_u32(code.to_u32()), code);
        }
    }

    #[test]
    fn header_layout_is_big_endian() {
        let bytes = Frame::window(StreamId(0x0102_0304), 0x0a0b_0c0d)
            .encode()
            .unwrap();
        assert_eq!(bytes, [1, 2, 3, 4, 5, 0, 0, 0, 4, 0x0a, 0x0b, 0x0c, 0x0d]);
    }

    #[test]
    fn decoder_handles_split_and_batched_input() {
        let frames = [
            Frame::open(StreamId(1), Target::Docker),
            Frame::data(StreamId(1), b"GET /_ping HTTP/1.1\r\n\r\n".to_vec()),
            Frame::fin(StreamId(1)),
            Frame::rst(StreamId(3), ResetCode::ConnectFailed, "no docker.sock"),
            Frame::ping(42),
        ];
        let mut wire = Vec::new();
        for frame in &frames {
            frame.encode_into(&mut wire).unwrap();
        }
        let mut decoder = FrameDecoder::new();
        let mut got = Vec::new();
        for byte in &wire {
            decoder.push(std::slice::from_ref(byte));
            while let Some(frame) = decoder.next_frame().unwrap() {
                got.push(frame);
            }
        }
        assert_eq!(got, frames);
        assert_eq!(decoder.buffered(), 0);

        let mut decoder = FrameDecoder::new();
        decoder.push(&wire);
        let mut count = 0;
        while decoder.next_frame().unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, frames.len());
    }

    #[test]
    fn accessors_parse_payloads() {
        assert_eq!(Frame::window(StreamId(1), 7).window_increment().unwrap(), 7);
        assert_eq!(Frame::pong(9).nonce().unwrap(), 9);
        assert_eq!(
            Frame::open(StreamId(1), Target::Docker).target().unwrap(),
            Some(Target::Docker),
        );
        let (code, reason) = Frame::rst(StreamId(1), ResetCode::UnknownStream, "gone")
            .reset()
            .unwrap();
        assert_eq!(code, ResetCode::UnknownStream);
        assert_eq!(reason, "gone");
        assert!(Frame::fin(StreamId(1)).window_increment().is_err());
    }

    #[test]
    fn control_messages_ride_on_stream_zero() {
        let message = AgentMessage::Hello(AgentHello {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "0.1.0".to_owned(),
            boot_id: None,
            mem_total: None,
            network: None,
        });
        let frame = Frame::control(&message).unwrap();
        assert_eq!(frame.stream, StreamId::CONTROL);
        assert_eq!(frame.kind, FrameKind::Data);
        assert_eq!(frame.decode_control::<AgentMessage>().unwrap(), message);
        assert!(
            Frame::data(StreamId(1), frame.payload.clone())
                .decode_control::<AgentMessage>()
                .is_err(),
        );
    }

    #[test]
    fn oversized_and_unknown_frames_are_rejected() {
        let mut header = [0u8; HEADER_LEN];
        header[4] = FrameKind::Data as u8;
        header[5..].copy_from_slice(&((MAX_PAYLOAD_LEN + 1) as u32).to_be_bytes());
        assert!(matches!(
            FrameHeader::parse(&header),
            Err(MuxError::PayloadTooLarge { .. }),
        ));
        header[4] = 99;
        assert!(matches!(
            FrameHeader::parse(&header),
            Err(MuxError::UnknownKind(99)),
        ));
        header[4] = FrameKind::Fin as u8;
        header[5..].copy_from_slice(&1u32.to_be_bytes());
        assert!(FrameHeader::parse(&header).is_err());
        let too_big = Frame::data(StreamId(1), vec![0; MAX_PAYLOAD_LEN + 1]);
        assert!(too_big.encode().is_err());
    }

    #[test]
    fn magic_check() {
        check_magic(&CARRIER_MAGIC).unwrap();
        let utf16_error = "Wsl"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        assert!(matches!(
            check_magic(&utf16_error),
            Err(MuxError::BadMagic(_)),
        ));
    }
}
