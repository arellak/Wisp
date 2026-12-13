//! Datagrams of `wisp-agent udp-relay` on its stdio (GH-275). Each frame is a flow id, a
//! payload length and the payload, both integers big-endian. A flow is one Windows client
//! address; the relay answers on the flow the datagram came in on.

pub const UDP_HEADER_LEN: usize = 6;
/// The largest payload of an IPv4 UDP datagram.
pub const MAX_DATAGRAM: usize = 65_507;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpHeader {
    pub flow: u32,
    pub len: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UdpFrameError {
    #[error("a datagram of {0} bytes is larger than {MAX_DATAGRAM}")]
    TooLarge(usize),
}

impl UdpHeader {
    pub fn decode(bytes: [u8; UDP_HEADER_LEN]) -> Result<Self, UdpFrameError> {
        let len = u16::from_be_bytes([bytes[4], bytes[5]]);
        if usize::from(len) > MAX_DATAGRAM {
            return Err(UdpFrameError::TooLarge(len.into()));
        }
        Ok(Self {
            flow: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            len,
        })
    }
}

pub fn encode_datagram(flow: u32, payload: &[u8]) -> Result<Vec<u8>, UdpFrameError> {
    if payload.len() > MAX_DATAGRAM {
        return Err(UdpFrameError::TooLarge(payload.len()));
    }
    let mut out = Vec::with_capacity(UDP_HEADER_LEN + payload.len());
    out.extend_from_slice(&flow.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_datagram_round_trips_with_its_flow() {
        let frame = encode_datagram(0x0102_0304, b"ping").unwrap();
        assert_eq!(frame[..UDP_HEADER_LEN], [1, 2, 3, 4, 0, 4]);
        let header = UdpHeader::decode(frame[..UDP_HEADER_LEN].try_into().unwrap()).unwrap();
        assert_eq!(
            header,
            UdpHeader {
                flow: 0x0102_0304,
                len: 4
            },
        );
        assert_eq!(&frame[UDP_HEADER_LEN..], b"ping");
    }

    #[test]
    fn empty_datagrams_are_frames_too() {
        let frame = encode_datagram(7, b"").unwrap();
        assert_eq!(frame, [0, 0, 0, 7, 0, 0]);
    }

    #[test]
    fn oversized_datagrams_are_refused_both_ways() {
        let big = vec![0; MAX_DATAGRAM + 1];
        assert_eq!(
            encode_datagram(1, &big),
            Err(UdpFrameError::TooLarge(MAX_DATAGRAM + 1)),
        );
        assert!(encode_datagram(1, &big[..MAX_DATAGRAM]).is_ok());
        assert_eq!(
            UdpHeader::decode([0, 0, 0, 1, 0xff, 0xff]),
            Err(UdpFrameError::TooLarge(0xffff)),
        );
    }
}
