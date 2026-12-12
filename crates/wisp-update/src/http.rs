//! A blocking HTTPS client that follows redirects itself, so every hop passes the
//! [`ReleaseSource`] policy, and that never reads more than the caller allows. TLS is Windows'
//! own (Schannel) with the Windows trust store.

use std::{
    io::{self, Read, Write},
    time::Duration,
};

use ureq::{Agent, Body, http::Response};

use crate::{UpdateError, source::ReleaseSource};

pub const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const BODY_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone)]
pub struct HttpClient {
    agent: Agent,
    source: ReleaseSource,
}

impl HttpClient {
    pub fn new(source: ReleaseSource) -> Self {
        let config = Agent::config_builder()
            .https_only(source.https_only())
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(RESPONSE_TIMEOUT))
            .timeout_recv_body(Some(BODY_TIMEOUT))
            .user_agent(format!("Wisp/{}", wisp_core::VERSION));
        #[cfg(windows)]
        let config = config.tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        );
        Self {
            agent: config.build().new_agent(),
            source,
        }
    }

    pub fn source(&self) -> &ReleaseSource {
        &self.source
    }

    /// The whole body, refused when it is larger than `limit`.
    pub fn get(&self, url: &str, limit: u64) -> Result<Vec<u8>, UpdateError> {
        let mut bytes = Vec::new();
        self.download(url, limit, &mut bytes)?;
        Ok(bytes)
    }

    /// Streams the body into `out`, refused once it passes `limit`. Returns the byte count.
    pub fn download(&self, url: &str, limit: u64, out: &mut dyn Write) -> Result<u64, UpdateError> {
        let response = self.open(url)?;
        let mut body = response
            .into_body()
            .into_reader()
            .take(limit.saturating_add(1));
        let copied = io::copy(&mut body, out).map_err(|e| UpdateError::Http {
            url: url.to_owned(),
            message: e.to_string(),
        })?;
        if copied > limit {
            return Err(UpdateError::TooLarge {
                url: url.to_owned(),
                limit,
            });
        }
        Ok(copied)
    }

    fn open(&self, url: &str) -> Result<Response<Body>, UpdateError> {
        self.source.check_asset(url)?;
        let mut current = url.to_owned();
        for _ in 0..=MAX_REDIRECTS {
            let response = self
                .agent
                .get(&current)
                .call()
                .map_err(|e| UpdateError::Http {
                    url: current.clone(),
                    message: e.to_string(),
                })?;
            let status = response.status().as_u16();
            if (200..300).contains(&status) {
                return Ok(response);
            }
            if !matches!(status, 301 | 302 | 303 | 307 | 308) {
                return Err(UpdateError::Status {
                    url: current,
                    status,
                });
            }
            let location = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| UpdateError::Http {
                    url: current.clone(),
                    message: format!("HTTP {status} without a location"),
                })?;
            let next = resolve(&current, location);
            self.source.check_redirect(&next)?;
            current = next;
        }
        Err(UpdateError::TooManyRedirects {
            url: url.to_owned(),
            limit: MAX_REDIRECTS,
        })
    }
}

/// An absolute location as is; a path relative to the current origin.
fn resolve(current: &str, location: &str) -> String {
    if !location.starts_with('/') || location.starts_with("//") {
        return location.to_owned();
    }
    let after_scheme = current.find("://").map_or(0, |i| i + 3);
    let origin_end = current[after_scheme..]
        .find('/')
        .map_or(current.len(), |i| after_scheme + i);
    format!("{}{location}", &current[..origin_end])
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader},
        net::{SocketAddr, TcpListener, TcpStream},
        sync::{Arc, Mutex},
        thread,
    };

    use super::*;

    #[derive(Clone)]
    pub enum Reply {
        Body(Vec<u8>),
        Redirect(String),
        Status(u16),
    }

    /// A minimal HTTP/1.1 server on 127.0.0.1 for the download path; nothing leaves the machine.
    pub struct FakeServer {
        address: SocketAddr,
        routes: Arc<Mutex<HashMap<String, Reply>>>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl FakeServer {
        pub fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let routes = Arc::new(Mutex::new(HashMap::<String, Reply>::new()));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (served, seen) = (routes.clone(), requests.clone());
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { return };
                    let (routes, requests) = (served.clone(), seen.clone());
                    thread::spawn(move || serve(stream, &routes, &requests));
                }
            });
            Self {
                address,
                routes,
                requests,
            }
        }

        pub fn source(&self) -> ReleaseSource {
            ReleaseSource::loopback(self.address)
        }

        pub fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.address)
        }

        pub fn route(&self, url: &str, reply: Reply) {
            let path = url
                .strip_prefix(&format!("http://{}", self.address))
                .unwrap_or(url);
            self.routes.lock().unwrap().insert(path.to_owned(), reply);
        }

        pub fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn serve(
        stream: TcpStream,
        routes: &Mutex<HashMap<String, Reply>>,
        requests: &Mutex<Vec<String>>,
    ) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                break;
            }
        }
        requests.lock().unwrap().push(path.clone());
        let reply = routes.lock().unwrap().get(&path).cloned();
        let mut stream = stream;
        let head = |status: u16, extra: &str, length: usize| {
            format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {length}\r\nconnection: close\r\n{extra}\r\n",
            )
        };
        let _ = match reply {
            Some(Reply::Body(body)) => stream
                .write_all(head(200, "", body.len()).as_bytes())
                .and_then(|()| stream.write_all(&body)),
            Some(Reply::Redirect(to)) => {
                stream.write_all(head(302, &format!("location: {to}\r\n"), 0).as_bytes())
            }
            Some(Reply::Status(status)) => stream.write_all(head(status, "", 0).as_bytes()),
            None => stream.write_all(head(404, "", 0).as_bytes()),
        };
    }

    fn asset(server: &FakeServer, name: &str) -> String {
        server.source().asset_url("v1.0.0", name)
    }

    #[test]
    fn downloads_an_asset() {
        let server = FakeServer::start();
        let url = asset(&server, "latest.json");
        server.route(&url, Reply::Body(b"{}".to_vec()));
        let client = HttpClient::new(server.source());
        assert_eq!(client.get(&url, 10).unwrap(), b"{}");
    }

    #[test]
    fn follows_redirects_within_the_policy() {
        let server = FakeServer::start();
        let url = server.source().manifest_url(Default::default());
        let tagged = asset(&server, "latest.json");
        server.route(&url, Reply::Redirect(tagged.clone()));
        server.route(&tagged, Reply::Redirect("/storage/blob".to_owned()));
        server.route("/storage/blob", Reply::Body(b"manifest".to_vec()));
        let client = HttpClient::new(server.source());
        assert_eq!(client.get(&url, 100).unwrap(), b"manifest");
        assert_eq!(server.requests().len(), 3);
    }

    #[test]
    fn a_redirect_off_the_policy_is_refused_before_it_is_followed() {
        let server = FakeServer::start();
        let url = asset(&server, "latest.json");
        server.route(
            &url,
            Reply::Redirect("https://evil.example/latest.json".to_owned()),
        );
        let err = HttpClient::new(server.source()).get(&url, 100).unwrap_err();
        assert!(matches!(err, UpdateError::UrlRejected { .. }), "{err}");
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn a_redirect_loop_ends() {
        let server = FakeServer::start();
        let url = asset(&server, "latest.json");
        server.route(&url, Reply::Redirect(url.clone()));
        let err = HttpClient::new(server.source()).get(&url, 100).unwrap_err();
        assert!(matches!(err, UpdateError::TooManyRedirects { .. }), "{err}");
    }

    #[test]
    fn a_body_over_the_limit_is_refused() {
        let server = FakeServer::start();
        let url = asset(&server, "latest.json");
        server.route(&url, Reply::Body(vec![b'x'; 11]));
        let client = HttpClient::new(server.source());
        assert!(matches!(
            client.get(&url, 10),
            Err(UpdateError::TooLarge { limit: 10, .. }),
        ));
        assert_eq!(client.get(&url, 11).unwrap().len(), 11);
    }

    #[test]
    fn errors_and_foreign_urls_fail() {
        let server = FakeServer::start();
        let url = asset(&server, "latest.json");
        server.route(&url, Reply::Status(500));
        let client = HttpClient::new(server.source());
        assert!(matches!(
            client.get(&url, 10),
            Err(UpdateError::Status { status: 500, .. }),
        ));
        assert!(matches!(
            client.get(&asset(&server, "missing.json"), 10),
            Err(UpdateError::Status { status: 404, .. }),
        ));
        let err = client.get(&server.url("/elsewhere"), 10).unwrap_err();
        assert!(matches!(err, UpdateError::UrlRejected { .. }));
        assert!(!server.requests().contains(&"/elsewhere".to_owned()));
    }

    #[test]
    fn the_github_client_refuses_plain_http() {
        let client = HttpClient::new(ReleaseSource::github());
        let err = client
            .get(
                "http://github.com/arellak/Wisp/releases/download/v1.0.0/latest.json",
                10,
            )
            .unwrap_err();
        assert!(matches!(err, UpdateError::UrlRejected { .. }));
    }

    #[test]
    fn relative_locations_keep_the_origin() {
        assert_eq!(
            resolve("https://github.com/a/b?c", "/x/y"),
            "https://github.com/x/y",
        );
        assert_eq!(
            resolve("https://github.com/a", "https://h.githubusercontent.com/z"),
            "https://h.githubusercontent.com/z",
        );
        assert_eq!(resolve("https://github.com/a", "//evil/x"), "//evil/x");
    }
}
