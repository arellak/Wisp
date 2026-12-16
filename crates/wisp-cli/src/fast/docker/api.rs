//! One HTTP/1.1 request at a time per pipe. A wait or upgraded stream owns its
//! connection, so another command can still start or stop the container.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use http_body_util::{BodyExt, Either, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    client::conn::http1::SendRequest,
    header,
    upgrade::Upgraded,
};
use hyper_util::rt::TokioIo;
use serde_json::Value;
#[cfg(any(windows, test))]
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout},
};

use super::{LIMIT, Output, REUSE, build};

// Allow for a lazy engine start including a first import.
const REQUEST: Duration = Duration::from_secs(190);
type Payload = Either<Full<Bytes>, Box<build::Archive>>;
type Sender = SendRequest<Payload>;

enum Endpoint {
    Pipe(String),
    #[cfg(test)]
    Fixture(Mutex<std::collections::VecDeque<tokio::io::DuplexStream>>),
}

pub(super) struct Engine {
    endpoint: Endpoint,
    idle: Mutex<Vec<(Instant, Sender)>>,
}

pub(super) struct Wait<'a> {
    engine: &'a Engine,
    sender: Sender,
    response: Response<Incoming>,
}

impl Wait<'_> {
    pub async fn result(self) -> Result<Value> {
        let result = decode(self.response).await?;
        self.engine.recycle(self.sender).await;
        Ok(result)
    }
}

#[cfg(any(windows, test))]
async fn connect(stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static) -> Result<Sender> {
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    Ok(sender)
}

#[cfg(windows)]
async fn open(pipe: &str) -> Result<Sender> {
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    let address = format!(r"\\.\pipe\{pipe}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match ClientOptions::new().open(&address) {
            Ok(client) => {
                ensure!(
                    wisp_ipc::docker_pipe::owned_by_current_user(&client)?,
                    "the Wisp Docker pipe belongs to another user",
                );
                return connect(client).await;
            }
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Err(error) => return Err(error).context("cannot open the Wisp Docker pipe"),
        }
    }
}

#[cfg(not(windows))]
async fn open(_pipe: &str) -> Result<Sender> {
    anyhow::bail!("the Wisp Docker pipe requires Windows")
}

async fn bytes(response: Response<Incoming>, limit: usize) -> Result<Bytes> {
    let body = Limited::new(response.into_body(), limit)
        .collect()
        .await
        .map_err(|error| anyhow::anyhow!("could not read Docker response: {error}"))?;
    Ok(body.to_bytes())
}

async fn error(response: Response<Incoming>) -> anyhow::Error {
    let status = response.status();
    let message = match timeout(Duration::from_secs(5), bytes(response, 16 * 1024)).await {
        Ok(Ok(bytes)) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned()),
        _ => "no readable error message".to_owned(),
    };
    anyhow::anyhow!("Docker API {status}: {}", message.trim())
}

async fn decode(response: Response<Incoming>) -> Result<Value> {
    let body = bytes(response, LIMIT).await?;
    serde_json::from_slice(&body).context("invalid Docker API response")
}

pub(super) struct Change<'a> {
    engine: &'a Engine,
    sender: Sender,
    request: Request<Payload>,
    allow_unchanged: bool,
}

impl Change<'_> {
    pub async fn submit(mut self) -> Result<()> {
        let response = submit(&mut self.sender, self.request).await?;
        if response.status() != StatusCode::NO_CONTENT
            && !(self.allow_unchanged && response.status() == StatusCode::NOT_MODIFIED)
        {
            return Err(error(response).await);
        }
        timeout(REQUEST, bytes(response, LIMIT)).await??;
        self.engine.recycle(self.sender).await;
        Ok(())
    }
}

async fn submit(sender: &mut Sender, request: Request<Payload>) -> Result<Response<Incoming>> {
    // After submission a lost reply does not tell us whether Moby acted.
    // Never retry the command or hand it to another client in that case.
    timeout(REQUEST, sender.send_request(request))
        .await
        .context("Docker request timed out, outcome unknown")?
        .context("Docker connection lost, outcome unknown")
}

fn request_builder(method: Method, path: &str) -> hyper::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(format!("/v1.52{path}"))
        .header(header::HOST, "docker")
        .header(
            header::USER_AGENT,
            concat!("wisp-fast/", env!("CARGO_PKG_VERSION")),
        )
}

fn request(
    method: Method,
    path: &str,
    body: Option<&Value>,
    upgrade: bool,
) -> Result<Request<Payload>> {
    let mut request = request_builder(method, path);
    if upgrade {
        request = request
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "tcp");
    }
    let data = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Bytes::from(serde_json::to_vec(body)?)
        }
        None => Bytes::new(),
    };
    ensure!(data.len() <= LIMIT, "Docker request exceeds 4 MiB");
    Ok(request
        .header(header::CONTENT_LENGTH, data.len())
        .body(Either::Left(Full::new(data)))?)
}

impl Engine {
    pub fn new(pipe: &str) -> Result<Self> {
        ensure!(
            wisp_platform::probe::valid_pipe_name(pipe),
            "invalid Wisp Docker pipe",
        );
        Ok(Self {
            endpoint: Endpoint::Pipe(pipe.to_owned()),
            idle: Mutex::default(),
        })
    }

    #[cfg(test)]
    pub fn fixture(streams: Vec<tokio::io::DuplexStream>) -> Self {
        Self {
            endpoint: Endpoint::Fixture(Mutex::new(streams.into())),
            idle: Mutex::default(),
        }
    }

    pub(super) async fn release_idle(&self) {
        self.idle.lock().await.clear();
    }

    async fn checkout(&self) -> Result<Sender> {
        loop {
            let Some((at, mut sender)) = self.idle.lock().await.pop() else {
                break;
            };
            if at.elapsed() < REUSE && sender.ready().await.is_ok() {
                return Ok(sender);
            }
        }
        let mut sender = match &self.endpoint {
            Endpoint::Pipe(pipe) => open(pipe).await?,
            #[cfg(test)]
            Endpoint::Fixture(streams) => {
                let stream = streams
                    .lock()
                    .await
                    .pop_front()
                    .context("unexpected request")?;
                connect(stream).await?
            }
        };
        sender.ready().await?;
        Ok(sender)
    }

    async fn recycle(&self, sender: Sender) {
        if !sender.is_closed() {
            let mut idle = self.idle.lock().await;
            idle.retain(|(at, sender)| at.elapsed() < REUSE && !sender.is_closed());
            if idle.len() < 8 {
                idle.push((Instant::now(), sender));
            }
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        upgrade: bool,
    ) -> Result<(Sender, Response<Incoming>)> {
        let request = request(method, path, body, upgrade)?;
        let mut sender = self.checkout().await?;
        let response = submit(&mut sender, request).await?;
        Ok((sender, response))
    }

    pub async fn get(&self, path: &str) -> Result<Option<Value>> {
        let (sender, response) = self.send(Method::GET, path, None, false).await?;
        let result = match response.status() {
            StatusCode::OK => Some(timeout(REQUEST, decode(response)).await??),
            StatusCode::NOT_FOUND => {
                timeout(REQUEST, bytes(response, LIMIT)).await??;
                None
            }
            _ => return Err(error(response).await),
        };
        self.recycle(sender).await;
        Ok(result)
    }

    pub async fn build(
        &self,
        target: &build::Target,
        archive: build::Archive,
        invocation: build::Invocation,
    ) -> Result<Output> {
        let request = request_builder(Method::POST, target.path())
            .header(header::CONTENT_TYPE, "application/x-tar")
            .header(header::CONTENT_LENGTH, archive.content_length())
            .body(Either::Right(Box::new(archive)))?;
        let mut sender = self.checkout().await?;
        // A tiny context can still run a long compilation. Ordinary quiet
        // builds wait for the export just as the delegated Docker CLI does.
        let response = match invocation {
            build::Invocation::Docker => sender
                .send_request(request)
                .await
                .context("Docker connection lost, outcome unknown")?,
            build::Invocation::ExplicitArchive => submit(&mut sender, request).await?,
        };
        if response.status() != StatusCode::OK {
            return Err(error(response).await);
        }
        let export = build::response(response.into_body());
        let output = match invocation {
            build::Invocation::Docker => export.await?,
            build::Invocation::ExplicitArchive => timeout(Duration::from_secs(900), export)
                .await
                .context("BuildKit response timed out, outcome unknown")??,
        };
        self.recycle(sender).await;
        Ok(output)
    }

    pub async fn create(&self, path: &str, body: &Value) -> Result<Value> {
        let (sender, response) = self.send(Method::POST, path, Some(body), false).await?;
        if response.status() != StatusCode::CREATED {
            return Err(error(response).await);
        }
        let result = timeout(REQUEST, decode(response)).await??;
        self.recycle(sender).await;
        Ok(result)
    }

    pub async fn post_empty(&self, path: &str, body: &Value) -> Result<()> {
        let (sender, response) = self.send(Method::POST, path, Some(body), false).await?;
        if response.status() != StatusCode::OK {
            return Err(error(response).await);
        }
        timeout(REQUEST, bytes(response, 0)).await??;
        self.recycle(sender).await;
        Ok(())
    }

    pub async fn change(&self, method: Method, path: &str) -> Result<()> {
        self.prepare_change(method, path).await?.submit().await
    }

    pub async fn prepare_change(&self, method: Method, path: &str) -> Result<Change<'_>> {
        let verb = path
            .split('?')
            .next()
            .and_then(|path| path.rsplit('/').next());
        let allow_unchanged = method == Method::POST && matches!(verb, Some("start" | "stop"));
        let request = request(method, path, None, false)?;
        Ok(Change {
            engine: self,
            sender: self.checkout().await?,
            request,
            allow_unchanged,
        })
    }

    pub async fn upgrade(&self, path: &str, body: Option<&Value>) -> Result<TokioIo<Upgraded>> {
        let (_sender, response) = self.send(Method::POST, path, body, true).await?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(error(response).await);
        }
        let stream = hyper::upgrade::on(response).await?;
        Ok(TokioIo::new(stream))
    }

    pub async fn wait_removed(&self, id: &str) -> Result<Wait<'_>> {
        let path = format!("/containers/{id}/wait?condition=removed");
        let (sender, response) = self.send(Method::POST, &path, None, false).await?;
        if response.status() != StatusCode::OK {
            return Err(error(response).await);
        }
        Ok(Wait {
            engine: self,
            sender,
            response,
        })
    }
}
