//! Just enough HTTP/1.1 to find message boundaries on a Docker API connection, buffer the
//! bodies the rewriter needs and pass everything else through byte for byte.

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_HEAD_LEN: usize = 64 * 1024;
const MAX_CHUNK_LINE_LEN: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("the HTTP header is larger than {MAX_HEAD_LEN} bytes")]
    HeadTooLarge,
    #[error("malformed HTTP message: {0}")]
    Malformed(&'static str),
    #[error("the request body is larger than {limit} bytes")]
    BodyTooLarge { limit: usize },
    #[error("the connection closed in the middle of a message")]
    UnexpectedEof,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
    pub method: String,
    pub target: String,
    pub headers: Vec<Header>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: Vec<Header>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    Empty,
    Length(u64),
    Chunked,
    UntilClose,
}

impl Framing {
    /// The complete wire body if it fits in the bytes already read. Leave incomplete
    /// or malformed chunks to the streaming path, which reports the framing error.
    pub(super) fn buffered_body(self, bytes: &[u8]) -> Option<&[u8]> {
        match self {
            Self::Length(n) => bytes.get(..usize::try_from(n).ok()?),
            Self::Chunked => {
                let mut rest = bytes;
                loop {
                    let size = chunk_size(buffered_line(&mut rest)?).ok()?;
                    if size == 0 {
                        while !trim_line(buffered_line(&mut rest)?).is_empty() {}
                        return Some(&bytes[..bytes.len() - rest.len()]);
                    }
                    rest = rest
                        .get(usize::try_from(size).ok()?..)?
                        .strip_prefix(b"\r\n")?;
                }
            }
            Self::Empty | Self::UntilClose => None,
        }
    }
}

fn buffered_line<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = bytes
        .iter()
        .take(MAX_CHUNK_LINE_LEN)
        .position(|&b| b == b'\n')?;
    let (line, rest) = bytes.split_at(end + 1);
    *bytes = rest;
    Some(line)
}

/// Reads one message head including the blank line. `None` means the peer closed the
/// connection cleanly before the first byte.
pub async fn read_head<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, HttpError> {
    let mut head = Vec::new();
    loop {
        let start = head.len();
        let read = (&mut *reader)
            .take((MAX_HEAD_LEN + 1 - start) as u64)
            .read_until(b'\n', &mut head)
            .await?;
        if read == 0 {
            return if head.iter().all(u8::is_ascii_whitespace) {
                Ok(None)
            } else {
                Err(HttpError::UnexpectedEof)
            };
        }
        if head.len() > MAX_HEAD_LEN {
            return Err(HttpError::HeadTooLarge);
        }
        if !head[start..].ends_with(b"\n") {
            continue;
        }
        let line = trim_line(&head[start..]);
        if line.is_empty() {
            if start == 0 || head[..start].iter().all(u8::is_ascii_whitespace) {
                head.clear();
                continue;
            }
            return Ok(Some(head));
        }
    }
}

fn trim_line(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn lines(head: &[u8]) -> Result<impl Iterator<Item = &str>, HttpError> {
    let text = std::str::from_utf8(head).map_err(|_| HttpError::Malformed("non-UTF-8 header"))?;
    Ok(text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .take_while(|line| !line.is_empty()))
}

fn parse_headers<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Vec<Header>, HttpError> {
    lines
        .map(|line| {
            if line.starts_with([' ', '\t']) {
                return Err(HttpError::Malformed("folded header line"));
            }
            let (name, value) = line
                .split_once(':')
                .ok_or(HttpError::Malformed("header line without a colon"))?;
            if name.is_empty() || name.contains([' ', '\t']) {
                return Err(HttpError::Malformed("invalid header name"));
            }
            Ok(Header {
                name: name.to_owned(),
                value: value.trim().to_owned(),
            })
        })
        .collect()
}

pub fn parse_request(head: &[u8]) -> Result<RequestHead, HttpError> {
    parse_request_with_version(head).map(|(request, _)| request)
}

pub(super) fn parse_request_with_version(head: &[u8]) -> Result<(RequestHead, &str), HttpError> {
    let mut lines = lines(head)?;
    let line = lines.next().ok_or(HttpError::Malformed("empty request"))?;
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpError::Malformed("invalid request line"));
    };
    if method.is_empty() || target.is_empty() || !version.starts_with("HTTP/1.") {
        return Err(HttpError::Malformed("invalid request line"));
    }
    let request = RequestHead {
        method: method.to_owned(),
        target: target.to_owned(),
        headers: parse_headers(lines)?,
    };
    Ok((request, version))
}

pub fn parse_response(head: &[u8]) -> Result<ResponseHead, HttpError> {
    let mut lines = lines(head)?;
    let line = lines.next().ok_or(HttpError::Malformed("empty response"))?;
    let mut parts = line.splitn(3, ' ');
    let (Some(version), Some(status)) = (parts.next(), parts.next()) else {
        return Err(HttpError::Malformed("invalid status line"));
    };
    if !version.starts_with("HTTP/1.") || status.len() != 3 {
        return Err(HttpError::Malformed("invalid status line"));
    }
    let status = status
        .parse()
        .map_err(|_| HttpError::Malformed("invalid status code"))?;
    Ok(ResponseHead {
        status,
        headers: parse_headers(lines)?,
    })
}

fn values<'a>(headers: &'a [Header], name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .iter()
        .filter(move |h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn content_length(headers: &[Header]) -> Result<Option<u64>, HttpError> {
    let mut found = None;
    for value in values(headers, "content-length").flat_map(|v| v.split(',')) {
        let length: u64 = value
            .trim()
            .parse()
            .map_err(|_| HttpError::Malformed("invalid Content-Length"))?;
        if found.is_some_and(|f| f != length) {
            return Err(HttpError::Malformed("conflicting Content-Length headers"));
        }
        found = Some(length);
    }
    Ok(found)
}

fn last_transfer_coding(headers: &[Header]) -> Option<String> {
    values(headers, "transfer-encoding")
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|coding| !coding.is_empty())
        .last()
        .map(str::to_ascii_lowercase)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Connection {
    Implicit,
    KeepAlive,
    Close,
}

impl RequestHead {
    pub(super) fn connection(&self, version: &str) -> Connection {
        let mut keep_alive = false;
        for token in values(&self.headers, "connection").flat_map(|value| value.split(',')) {
            let token = token.trim();
            if token.eq_ignore_ascii_case("close") {
                return Connection::Close;
            }
            keep_alive |= token.eq_ignore_ascii_case("keep-alive");
        }
        match (version, keep_alive) {
            ("HTTP/1.0", true) => Connection::KeepAlive,
            ("HTTP/1.0", false) => Connection::Close,
            _ => Connection::Implicit,
        }
    }

    pub fn framing(&self) -> Result<Framing, HttpError> {
        match last_transfer_coding(&self.headers).as_deref() {
            Some("chunked") => return Ok(Framing::Chunked),
            Some(_) => return Err(HttpError::Malformed("unsupported Transfer-Encoding")),
            None => {}
        }
        Ok(match content_length(&self.headers)? {
            None | Some(0) => Framing::Empty,
            Some(length) => Framing::Length(length),
        })
    }

    pub fn is_head(&self) -> bool {
        self.method == "HEAD"
    }

    /// The client sends its body only after an interim `100 Continue` (or a timeout).
    pub fn expects_continue(&self) -> bool {
        values(&self.headers, "expect").any(|value| value.eq_ignore_ascii_case("100-continue"))
    }

    pub fn path(&self) -> &str {
        self.target
            .split_once('?')
            .map_or(self.target.as_str(), |(path, _)| path)
    }
}

impl ResponseHead {
    pub fn is_switching_protocols(&self) -> bool {
        self.status == 101
    }

    pub fn is_interim(&self) -> bool {
        (100..200).contains(&self.status) && !self.is_switching_protocols()
    }

    pub fn framing(&self, request_was_head: bool) -> Result<Framing, HttpError> {
        if request_was_head || self.status == 204 || self.status == 304 || self.is_interim() {
            return Ok(Framing::Empty);
        }
        match last_transfer_coding(&self.headers).as_deref() {
            Some("chunked") => return Ok(Framing::Chunked),
            Some(_) => return Ok(Framing::UntilClose),
            None => {}
        }
        Ok(match content_length(&self.headers)? {
            Some(0) => Framing::Empty,
            Some(length) => Framing::Length(length),
            None => Framing::UntilClose,
        })
    }
}

/// The interim response that lets a client waiting for it send its body.
pub const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

/// The head with its framing headers replaced by `Content-Length: body_len`, for a body that
/// is sent whole: an `Expect` header goes too, so dockerd sends no second `100 Continue`.
pub fn with_content_length(head: &[u8], body_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(head.len() + 24);
    for line in head.split_inclusive(|b| *b == b'\n') {
        let text = trim_line(line);
        if text.is_empty() {
            break;
        }
        let name = text.split(|b| *b == b':').next().unwrap_or_default();
        if name.eq_ignore_ascii_case(b"content-length")
            || name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"expect")
        {
            continue;
        }
        out.extend_from_slice(text);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("Content-Length: {body_len}\r\n\r\n").as_bytes());
    out
}

async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> Result<(), HttpError> {
    line.clear();
    (&mut *reader)
        .take(MAX_CHUNK_LINE_LEN as u64)
        .read_until(b'\n', line)
        .await?;
    if line.is_empty() {
        return Err(HttpError::UnexpectedEof);
    }
    if !line.ends_with(b"\n") {
        return Err(HttpError::Malformed("chunk line too long"));
    }
    Ok(())
}

fn chunk_size(line: &[u8]) -> Result<u64, HttpError> {
    let text = std::str::from_utf8(trim_line(line))
        .map_err(|_| HttpError::Malformed("invalid chunk size"))?;
    let size = text.split(';').next().unwrap_or_default().trim();
    u64::from_str_radix(size, 16).map_err(|_| HttpError::Malformed("invalid chunk size"))
}

async fn copy_exact<R, W>(reader: &mut R, writer: &mut W, len: u64) -> Result<(), HttpError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let copied = tokio::io::copy_buf(&mut (&mut *reader).take(len), writer).await?;
    if copied == len {
        Ok(())
    } else {
        Err(HttpError::UnexpectedEof)
    }
}

/// Forwards one body unchanged. [`Framing::UntilClose`] copies nothing: the caller switches the
/// connection to a raw stream.
pub async fn copy_body<R, W>(
    framing: Framing,
    reader: &mut R,
    writer: &mut W,
) -> Result<(), HttpError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    match framing {
        Framing::Empty | Framing::UntilClose => Ok(()),
        Framing::Length(len) => copy_exact(reader, writer, len).await,
        Framing::Chunked => {
            let mut line = Vec::new();
            loop {
                read_line(reader, &mut line).await?;
                writer.write_all(&line).await?;
                let size = chunk_size(&line)?;
                if size == 0 {
                    loop {
                        read_line(reader, &mut line).await?;
                        writer.write_all(&line).await?;
                        if trim_line(&line).is_empty() {
                            return Ok(());
                        }
                    }
                }
                let with_crlf = size
                    .checked_add(2)
                    .ok_or(HttpError::Malformed("chunk size out of range"))?;
                copy_exact(reader, writer, with_crlf).await?;
            }
        }
    }
}

/// Reads one request body into memory, decoding chunks, up to `limit` bytes.
pub async fn read_body<R: AsyncBufRead + Unpin>(
    framing: Framing,
    reader: &mut R,
    limit: usize,
) -> Result<Vec<u8>, HttpError> {
    let too_large = || HttpError::BodyTooLarge { limit };
    let mut body = Vec::new();
    match framing {
        Framing::Empty => {}
        Framing::UntilClose => {
            return Err(HttpError::Malformed("a request body needs a length"));
        }
        Framing::Length(len) => {
            let len = usize::try_from(len)
                .ok()
                .filter(|len| *len <= limit)
                .ok_or_else(too_large)?;
            body.resize(len, 0);
            reader
                .read_exact(&mut body)
                .await
                .map_err(|_| HttpError::UnexpectedEof)?;
        }
        Framing::Chunked => {
            let mut line = Vec::new();
            loop {
                read_line(reader, &mut line).await?;
                let size = chunk_size(&line)?;
                if size == 0 {
                    loop {
                        read_line(reader, &mut line).await?;
                        if trim_line(&line).is_empty() {
                            return Ok(body);
                        }
                    }
                }
                let size = usize::try_from(size)
                    .ok()
                    .filter(|size| {
                        body.len()
                            .checked_add(*size)
                            .is_some_and(|end| end <= limit)
                    })
                    .ok_or_else(too_large)?;
                let start = body.len();
                body.resize(start + size, 0);
                reader
                    .read_exact(&mut body[start..])
                    .await
                    .map_err(|_| HttpError::UnexpectedEof)?;
                let mut crlf = [0; 2];
                reader
                    .read_exact(&mut crlf)
                    .await
                    .map_err(|_| HttpError::UnexpectedEof)?;
                if &crlf != b"\r\n" {
                    return Err(HttpError::Malformed("chunk without CRLF"));
                }
            }
        }
    }
    Ok(body)
}

/// A complete response with a JSON body, the format Docker clients show as
/// "Error response from daemon".
pub fn json_response(status: u16, body: &str, close: bool) -> Vec<u8> {
    let reason = match status {
        400 => "Bad Request",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let connection = if close { "Connection: close\r\n" } else { "" };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{connection}\r\n{body}",
        body.len(),
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::*;

    async fn head_of(input: &[u8]) -> (Option<Vec<u8>>, Vec<u8>) {
        let mut reader = BufReader::new(input);
        let head = read_head(&mut reader).await.unwrap();
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        (head, rest)
    }

    #[tokio::test]
    async fn reads_a_head_and_leaves_the_body() {
        let (head, rest) =
            head_of(b"\r\nPOST /v1.47/containers/create HTTP/1.1\r\nHost: docker\r\nContent-Length: 2\r\n\r\n{}").await;
        let head = head.unwrap();
        assert!(head.starts_with(b"POST "));
        assert_eq!(rest, b"{}");
        let request = parse_request(&head).unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/v1.47/containers/create");
        assert_eq!(request.framing().unwrap(), Framing::Length(2));
    }

    #[tokio::test]
    async fn a_clean_close_is_no_request() {
        assert_eq!(head_of(b"").await.0, None);
        assert_eq!(head_of(b"\r\n").await.0, None);
        let mut reader = BufReader::new(&b"GET / HTTP/1.1\r\nHost: x\r\n"[..]);
        assert!(matches!(
            read_head(&mut reader).await,
            Err(HttpError::UnexpectedEof),
        ));
    }

    #[tokio::test]
    async fn an_oversized_head_is_refused() {
        let mut input = b"GET / HTTP/1.1\r\nX: ".to_vec();
        input.resize(MAX_HEAD_LEN + 10, b'a');
        let mut reader = BufReader::new(&input[..]);
        assert!(matches!(
            read_head(&mut reader).await,
            Err(HttpError::HeadTooLarge),
        ));
    }

    #[test]
    fn request_framing_follows_rfc_9112() {
        let framing = |headers: &str| {
            parse_request(format!("POST / HTTP/1.1\r\n{headers}\r\n").as_bytes())
                .unwrap()
                .framing()
        };
        assert_eq!(framing("").unwrap(), Framing::Empty);
        assert_eq!(framing("Content-Length: 0\r\n").unwrap(), Framing::Empty);
        assert_eq!(
            framing("content-length: 12\r\n").unwrap(),
            Framing::Length(12),
        );
        assert_eq!(
            framing("Transfer-Encoding: chunked\r\nContent-Length: 5\r\n").unwrap(),
            Framing::Chunked,
        );
        assert!(framing("Transfer-Encoding: gzip\r\n").is_err());
        assert!(framing("Content-Length: 1\r\nContent-Length: 2\r\n").is_err());
        assert!(framing("Content-Length: -1\r\n").is_err());
    }

    #[test]
    fn response_framing_covers_hijacks_and_empty_bodies() {
        let response = |text: &str| parse_response(text.as_bytes()).unwrap();
        let upgraded =
            response("HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n");
        assert!(upgraded.is_switching_protocols());
        let raw =
            response("HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\n");
        assert_eq!(raw.framing(false).unwrap(), Framing::UntilClose);
        let ping = response("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n");
        assert_eq!(ping.framing(false).unwrap(), Framing::Length(2));
        assert_eq!(ping.framing(true).unwrap(), Framing::Empty);
        let logs = response("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert_eq!(logs.framing(false).unwrap(), Framing::Chunked);
        let no_content = response("HTTP/1.1 204 No Content\r\n\r\n");
        assert_eq!(no_content.framing(false).unwrap(), Framing::Empty);
        let interim = response("HTTP/1.1 100 Continue\r\n\r\n");
        assert!(interim.is_interim());
        assert!(parse_response(b"HTTP/1.1 2000 OK\r\n\r\n").is_err());
    }

    #[tokio::test]
    async fn chunked_bodies_pass_through_byte_for_byte() {
        let body = b"4;ext=1\r\nWiki\r\n5\r\npedia\r\n0\r\nTrailer: x\r\n\r\nNEXT";
        let mut reader = BufReader::new(&body[..]);
        let mut out = Vec::new();
        copy_body(Framing::Chunked, &mut reader, &mut out)
            .await
            .unwrap();
        assert_eq!(out, &body[..body.len() - 4]);
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"NEXT");
    }

    #[test]
    fn incomplete_or_invalid_chunks_stay_on_the_streaming_path() {
        let body = b"2\r\n{}\r\n0\r\nTrailer: true\r\n\r\n";
        for end in 0..body.len() {
            assert_eq!(Framing::Chunked.buffered_body(&body[..end]), None);
        }
        assert_eq!(Framing::Chunked.buffered_body(body), Some(body.as_slice()));
        for bad in [
            b"1\r\naxx0\r\n\r\n".as_slice(),
            b"ffffffffffffffff\r\n",
            b"?\r\n",
        ] {
            assert_eq!(Framing::Chunked.buffered_body(bad), None);
        }
        let long = format!("0;{}\r\n\r\n", "a".repeat(MAX_CHUNK_LINE_LEN));
        assert_eq!(Framing::Chunked.buffered_body(long.as_bytes()), None);
    }

    #[tokio::test]
    async fn chunked_bodies_decode_for_rewriting() {
        let body = b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        let mut reader = BufReader::new(&body[..]);
        let decoded = read_body(Framing::Chunked, &mut reader, 64).await.unwrap();
        assert_eq!(decoded, b"Wikipedia");
        let mut reader = BufReader::new(&body[..]);
        assert!(matches!(
            read_body(Framing::Chunked, &mut reader, 8).await,
            Err(HttpError::BodyTooLarge { limit: 8 }),
        ));
        let mut reader = BufReader::new(&b"4\r\nWikiXX"[..]);
        assert!(read_body(Framing::Chunked, &mut reader, 64).await.is_err());
    }

    #[tokio::test]
    async fn an_overflowing_chunk_size_is_malformed() {
        let body = b"ffffffffffffffff\r\nabc";
        let mut reader = BufReader::new(&body[..]);
        assert!(matches!(
            copy_body(Framing::Chunked, &mut reader, &mut Vec::new()).await,
            Err(HttpError::Malformed(_)),
        ));
        let mut reader = BufReader::new(&body[..]);
        assert!(matches!(
            read_body(Framing::Chunked, &mut reader, 64).await,
            Err(HttpError::BodyTooLarge { .. }),
        ));
    }

    #[tokio::test]
    async fn length_bodies_are_exact() {
        let mut reader = BufReader::new(&b"abcdef"[..]);
        let mut out = Vec::new();
        copy_body(Framing::Length(4), &mut reader, &mut out)
            .await
            .unwrap();
        assert_eq!(out, b"abcd");
        let mut reader = BufReader::new(&b"ab"[..]);
        assert!(matches!(
            copy_body(Framing::Length(4), &mut reader, &mut Vec::new()).await,
            Err(HttpError::UnexpectedEof),
        ));
        let mut reader = BufReader::new(&b"abcdef"[..]);
        assert!(matches!(
            read_body(Framing::Length(6), &mut reader, 4).await,
            Err(HttpError::BodyTooLarge { .. }),
        ));
    }

    #[test]
    fn a_continue_expectation_is_recognized() {
        let expects = |headers: &str| {
            parse_request(format!("POST / HTTP/1.1\r\n{headers}\r\n").as_bytes())
                .unwrap()
                .expects_continue()
        };
        assert!(expects("Expect: 100-continue\r\n"));
        assert!(expects("expect: 100-Continue\r\n"));
        assert!(!expects(""));
        assert!(!expects("Expect: something-else\r\n"));
    }

    #[test]
    fn rewritten_heads_get_a_new_content_length() {
        let head = b"POST /containers/create HTTP/1.1\r\nHost: docker\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\nContent-Type: application/json\r\ncontent-length: 3\r\n\r\n";
        let out = with_content_length(head, 42);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "POST /containers/create HTTP/1.1\r\nHost: docker\r\nContent-Type: application/json\r\nContent-Length: 42\r\n\r\n",
        );
    }

    #[test]
    fn json_errors_are_complete_responses() {
        let response = json_response(400, r#"{"message":"bad"}"#, false);
        let text = String::from_utf8(response).unwrap();
        assert!(text.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(text.ends_with("Content-Length: 17\r\n\r\n{\"message\":\"bad\"}"));
    }
}
