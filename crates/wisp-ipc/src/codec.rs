use std::io;

use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use wisp_core::{ErrorCode, HasErrorCode};

pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
const HEADER_LEN: usize = 4;

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("frame of {len} bytes exceeds the limit of {max} bytes")]
    FrameTooLarge { len: usize, max: usize },
    #[error("cannot encode message: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("cannot decode message: {0}")]
    Decode(#[source] serde_json::Error),
    #[error("connection closed in the middle of a frame")]
    Truncated,
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl HasErrorCode for CodecError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Io(_) => ErrorCode::Io,
            _ => ErrorCode::IpcProtocol,
        }
    }
}

pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, CodecError> {
    let mut frame = vec![0; HEADER_LEN];
    serde_json::to_writer(&mut frame, message).map_err(CodecError::Encode)?;
    let len = frame.len() - HEADER_LEN;
    if len > MAX_FRAME_LEN {
        return Err(CodecError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    frame[..HEADER_LEN].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(frame)
}

pub async fn write_message<W, T>(writer: &mut W, message: &T) -> Result<(), CodecError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let frame = encode(message)?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R>(reader: &mut R) -> Result<Option<Vec<u8>>, CodecError>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        match reader.read(&mut header[filled..]).await {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(CodecError::Truncated),
            Ok(n) => filled += n,
            Err(e) if filled == 0 && e.kind() == io::ErrorKind::BrokenPipe => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME_LEN {
        return Err(CodecError::FrameTooLarge {
            len,
            max: MAX_FRAME_LEN,
        });
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await.map_err(|e| {
        if matches!(
            e.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe,
        ) {
            CodecError::Truncated
        } else {
            CodecError::Io(e)
        }
    })?;
    Ok(Some(body))
}

pub async fn read_message<R, T>(reader: &mut R) -> Result<Option<T>, CodecError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    match read_frame(reader).await? {
        Some(frame) => serde_json::from_slice(&frame)
            .map(Some)
            .map_err(CodecError::Decode),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::duplex;

    use super::*;
    use crate::protocol::{ClientMessage, Hello, Method, PROTOCOL_VERSION, PeerInfo};

    #[tokio::test]
    async fn round_trip() {
        let (mut a, mut b) = duplex(1024);
        let messages = [
            ClientMessage::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                client: PeerInfo::new("test"),
            }),
            ClientMessage::Request {
                id: 1,
                method: Method::GetState,
            },
            ClientMessage::Request {
                id: 2,
                method: Method::SetConfig(Box::default()),
            },
        ];
        let writer = {
            let messages = messages.clone();
            tokio::spawn(async move {
                for message in &messages {
                    write_message(&mut a, message).await.unwrap();
                }
            })
        };
        for expected in &messages {
            let got: ClientMessage = read_message(&mut b).await.unwrap().unwrap();
            assert_eq!(&got, expected);
        }
        writer.await.unwrap();
        assert!(
            read_message::<_, ClientMessage>(&mut b)
                .await
                .unwrap()
                .is_none(),
        );
    }

    #[test]
    fn header_is_u32_little_endian() {
        let frame = encode(&"hi").unwrap();
        assert_eq!(frame, [4, 0, 0, 0, b'"', b'h', b'i', b'"']);
    }

    #[tokio::test]
    async fn oversized_incoming_frame_is_rejected() {
        let (mut a, mut b) = duplex(64);
        let len = u32::try_from(MAX_FRAME_LEN + 1).unwrap();
        a.write_all(&len.to_le_bytes()).await.unwrap();
        let err = read_frame(&mut b).await.unwrap_err();
        assert!(
            matches!(err, CodecError::FrameTooLarge { len, max } if len == MAX_FRAME_LEN + 1 && max == MAX_FRAME_LEN),
            "{err:?}",
        );
        assert_eq!(err.code(), ErrorCode::IpcProtocol);
    }

    #[test]
    fn oversized_outgoing_message_is_rejected() {
        let payload = "x".repeat(MAX_FRAME_LEN);
        let err = encode(&payload).unwrap_err();
        assert!(matches!(err, CodecError::FrameTooLarge { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn truncated_frame_is_an_error() {
        let (mut a, mut b) = duplex(64);
        a.write_all(&[10, 0, 0, 0, b'{']).await.unwrap();
        drop(a);
        assert!(matches!(
            read_frame(&mut b).await,
            Err(CodecError::Truncated),
        ));

        let (mut a, mut b) = duplex(64);
        a.write_all(&[10, 0]).await.unwrap();
        drop(a);
        assert!(matches!(
            read_frame(&mut b).await,
            Err(CodecError::Truncated),
        ));
    }

    #[tokio::test]
    async fn invalid_json_is_a_decode_error() {
        let (mut a, mut b) = duplex(64);
        a.write_all(&[3, 0, 0, 0, b'{', b'{', b'{']).await.unwrap();
        assert!(matches!(
            read_message::<_, ClientMessage>(&mut b).await,
            Err(CodecError::Decode(_)),
        ));
    }
}
