use std::sync::{Mutex, PoisonError};

use super::http::{Connection, Header, ResponseHead};

/// Headers the answer sets itself, or that only describe one response.
const PER_RESPONSE: [&str; 6] = [
    "content-length",
    "content-type",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "date",
];

/// The headers of dockerd's last `/_ping` answer (`Api-Version`, `Ostype`, `Builder-Version`,
/// …), so a ping can be answered while the engine is stopped without starting it (#36).
#[derive(Debug, Default)]
pub struct PingCache(Mutex<Option<Vec<Header>>>);

impl PingCache {
    pub fn remember(&self, response: &ResponseHead) {
        if response.status != 200 {
            return;
        }
        let headers = response
            .headers
            .iter()
            .filter(|h| !PER_RESPONSE.iter().any(|n| h.name.eq_ignore_ascii_case(n)))
            .cloned()
            .collect();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(headers);
    }

    /// The answer dockerd would give, or `None` before the first real ping.
    pub fn answer(&self, head_request: bool) -> Option<Vec<u8>> {
        self.answer_with_connection(head_request, Connection::Implicit)
    }

    pub(super) fn answer_with_connection(
        &self,
        head_request: bool,
        connection: Connection,
    ) -> Option<Vec<u8>> {
        let cached = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let headers = cached.as_ref()?;
        let body: &[u8] = if head_request { b"" } else { b"OK" };
        let mut response = b"HTTP/1.1 200 OK\r\n".to_vec();
        for header in headers {
            response.extend_from_slice(format!("{}: {}\r\n", header.name, header.value).as_bytes());
        }
        match connection {
            Connection::Implicit => {}
            Connection::KeepAlive => response.extend_from_slice(b"Connection: keep-alive\r\n"),
            Connection::Close => response.extend_from_slice(b"Connection: close\r\n"),
        }
        response.extend_from_slice(
            format!(
                "Content-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
                body.len(),
            )
            .as_bytes(),
        );
        response.extend_from_slice(body);
        Some(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::http::parse_response;

    #[test]
    fn answers_like_dockerd_once_it_has_seen_a_ping() {
        let cache = PingCache::default();
        assert_eq!(cache.answer(false), None);
        cache.remember(
            &parse_response(
                b"HTTP/1.1 200 OK\r\nApi-Version: 1.52\r\nContent-Length: 2\r\nDate: x\r\nOstype: linux\r\n\r\n",
            )
            .unwrap(),
        );
        assert_eq!(
            String::from_utf8(cache.answer(false).unwrap()).unwrap(),
            "HTTP/1.1 200 OK\r\nApi-Version: 1.52\r\nOstype: linux\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 2\r\n\r\nOK",
        );
        assert!(
            String::from_utf8(cache.answer(true).unwrap())
                .unwrap()
                .ends_with("Content-Length: 0\r\n\r\n"),
        );
    }

    #[test]
    fn errors_are_not_remembered() {
        let cache = PingCache::default();
        cache.remember(&parse_response(b"HTTP/1.1 500 Oops\r\nApi-Version: 1.52\r\n\r\n").unwrap());
        assert_eq!(cache.answer(true), None);
    }
}
