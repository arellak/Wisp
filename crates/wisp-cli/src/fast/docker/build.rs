//! Build a caller-selected archive or a self-contained local Dockerfile.
//! Each invocation uploads the archive and requests a tagged local export.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    pin::Pin,
    task::{Context as TaskContext, Poll, ready},
};

use anyhow::{Context, Result, bail, ensure};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use serde::Deserialize;
use tokio::sync::mpsc;

use super::{Engine, LIMIT, Output, command};

mod directory;
#[cfg(test)]
mod tests;

const CHUNK: usize = 128 * 1024;
const MAX_ARCHIVE: u64 = 1024 * 1024 * 1024;
const MAX_PROGRESS: usize = 128 * 1024 * 1024;

pub(super) struct Target(String);

#[derive(Clone, Copy)]
pub(super) enum Invocation {
    Docker,
    ExplicitArchive,
}

impl Target {
    fn parse(args: &[String]) -> Result<(Self, &str)> {
        let [options @ .., tag, path] = args else {
            bail!("expected build-archive [--no-cache] [--pull] [--network none] TAG CONTEXT.tar",);
        };
        let mut no_cache = false;
        let mut pull = false;
        let mut isolated = false;
        let mut options = options.iter().map(String::as_str);
        while let Some(flag) = options.next() {
            match flag {
                "--no-cache" if !no_cache => no_cache = true,
                "--pull" if !pull => pull = true,
                "--network" | "--network=none" if !isolated => {
                    ensure!(
                        flag == "--network=none" || options.next() == Some("none"),
                        "build-archive supports only --network none",
                    );
                    isolated = true;
                }
                _ => bail!("unsupported or repeated build-archive option"),
            }
        }
        let target = Self::new(tag, no_cache, pull, isolated)?;
        ensure!(
            !path.is_empty() && !path.contains('\0'),
            "missing or invalid archive path",
        );
        Ok((target, path))
    }

    fn new(tag: &str, no_cache: bool, pull: bool, isolated: bool) -> Result<Self> {
        ensure!(
            command::image_reference(tag) && !tag.contains('@') && tag.len() <= 384,
            "expected an image name with an optional tag",
        );
        let mut target = format!("/build?version=2&t={tag}");
        if no_cache {
            target.push_str("&nocache=1");
        }
        if pull {
            target.push_str("&pull=1");
        }
        if isolated {
            target.push_str("&networkmode=none");
        }
        Ok(Self(target))
    }

    pub(super) fn path(&self) -> &str {
        &self.0
    }
}

pub(super) async fn archive(engine: &Engine, args: &[String]) -> Result<Output> {
    let (target, path) = Target::parse(args)?;
    let path = path.to_owned();
    let body = tokio::task::spawn_blocking(move || Archive::open(Path::new(&path)))
        .await?
        .context("cannot open the build context")?;
    engine
        .build(&target, body, Invocation::ExplicitArchive)
        .await
}

pub(super) async fn local(engine: &Engine, cwd: &str, args: &[String]) -> Result<Option<Output>> {
    let Some(plan) = directory::Plan::parse(cwd, args) else {
        return Ok(None);
    };
    let Some(build) = tokio::task::spawn_blocking(move || plan.prepare())
        .await
        .context("could not prepare the local build context")?
    else {
        return Ok(None);
    };
    build.submit(engine).await
}

pub(super) struct Archive {
    remaining: u64,
    first: Option<Bytes>,
    chunks: Option<mpsc::Receiver<io::Result<Bytes>>>,
}

impl Archive {
    fn open(path: &Path) -> Result<Self> {
        ensure!(
            fs::symlink_metadata(path)?.is_file(),
            "choose a regular tar file",
        );
        let mut file = fs::File::open(path)?;
        let metadata = file.metadata()?;
        let size = metadata.len();
        ensure!(
            metadata.is_file() && (1536..=MAX_ARCHIVE).contains(&size) && size.is_multiple_of(512),
            "expected an uncompressed tar context up to 1 GiB",
        );
        // Guard against accidentally sending a plain Dockerfile or other file.
        // Leave the actual archive parser and context semantics to BuildKit.
        let mut first = vec![0; size.min(CHUNK as u64) as usize];
        file.read_exact(&mut first)?;
        let rest = size - first.len() as u64;
        let mut trailer = [0; 1024];
        let end = if rest == 0 {
            &first[first.len() - 1024..]
        } else {
            file.seek(SeekFrom::End(-1024))?;
            file.read_exact(&mut trailer)?;
            file.seek(SeekFrom::Start(first.len() as u64))?;
            &trailer[..]
        };
        ensure!(
            &first[257..262] == b"ustar" && end == [0; 1024],
            "expected a tar header and two final zero blocks",
        );
        // One blocking reader overlaps disk I/O with the pipe. A single queued
        // chunk bounds read-ahead even when the engine stops accepting data.
        let chunks = (rest != 0).then(|| {
            let (send, receive) = mpsc::channel(1);
            tokio::task::spawn_blocking(move || read_chunks(file, rest, send));
            receive
        });
        Ok(Self {
            remaining: size,
            first: Some(first.into()),
            chunks,
        })
    }

    pub(super) fn content_length(&self) -> u64 {
        self.remaining
    }
}

fn read_chunks(mut file: impl Read, mut remaining: u64, send: mpsc::Sender<io::Result<Bytes>>) {
    while remaining > 0 && !send.is_closed() {
        let size = remaining.min(CHUNK as u64) as usize;
        let mut bytes = vec![0; size];
        if let Err(error) = file.read_exact(&mut bytes) {
            let _ = send.blocking_send(Err(error));
            return;
        }
        if send.blocking_send(Ok(bytes.into())).is_err() {
            return;
        }
        remaining -= size as u64;
    }
}

impl Body for Archive {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }
        let next = if let Some(mut first) = this.first.take() {
            // A directory snapshot may span multiple frames. Splitting
            // shares the allocation and bounds each write to the pipe.
            if first.len() > CHUNK {
                this.first = Some(first.split_off(CHUNK));
            }
            Some(Ok(first))
        } else if let Some(chunks) = &mut this.chunks {
            ready!(chunks.poll_recv(cx))
        } else {
            None
        };
        let part = next.unwrap_or_else(|| Err(io::ErrorKind::UnexpectedEof.into()));
        this.remaining = match &part {
            Ok(bytes) => this.remaining - bytes.len() as u64,
            Err(_) => 0,
        };
        Poll::Ready(Some(part.map(Frame::data)))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

// Ignore the large base64 trace payload at deserialization. Only a final
// export record needs a second pass to read its small auxiliary object.
#[derive(Deserialize)]
struct Record {
    id: Option<String>,
    error: Option<String>,
    #[serde(rename = "errorDetail")]
    detail: Option<BuildError>,
}

#[derive(Deserialize)]
struct BuildError {
    message: Option<String>,
}

#[derive(Deserialize)]
struct Export {
    aux: Image,
}

#[derive(Deserialize)]
struct Image {
    #[serde(rename = "ID")]
    id: String,
}

#[derive(Default)]
struct Replies {
    line: Vec<u8>,
    total: usize,
    image: Option<String>,
}

impl Replies {
    fn push(&mut self, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() <= MAX_PROGRESS - self.total,
            "BuildKit progress exceeded 128 MiB, outcome unknown",
        );
        self.total += data.len();
        for part in data.split_inclusive(|&b| b == b'\n') {
            ensure!(
                part.len() <= LIMIT - self.line.len(),
                "BuildKit record exceeded 4 MiB, outcome unknown",
            );
            self.line.extend_from_slice(part);
            if part.ends_with(b"\n") {
                self.consume()?;
                self.line.clear();
            }
        }
        Ok(())
    }

    fn consume(&mut self) -> Result<()> {
        let value: Record =
            serde_json::from_slice(&self.line).context("invalid BuildKit message")?;
        if value.detail.is_some() || value.error.is_some() {
            let why = value
                .detail
                .and_then(|detail| detail.message)
                .or(value.error)
                .unwrap_or_else(|| "unknown build error".to_owned());
            bail!("BuildKit failed: {why}");
        }
        match value.id.as_deref() {
            Some("moby.buildkit.trace") => {}
            Some("moby.image.id") => {
                let id = serde_json::from_slice::<Export>(&self.line)
                    .context("missing image ID")?
                    .aux
                    .id;
                ensure!(
                    self.image.is_none()
                        && id.strip_prefix("sha256:").is_some_and(|digest| {
                            digest.len() == 64
                                && digest
                                    .bytes()
                                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                        }),
                    "expected one full image ID from BuildKit",
                );
                self.image = Some(id);
            }
            _ => bail!("unexpected BuildKit message, outcome unknown"),
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Output> {
        if !self.line.is_empty() {
            self.consume()?;
        }
        let id = self
            .image
            .context("no BuildKit image export, outcome unknown")?;
        Ok(Output {
            stdout: format!("{id}\n").into_bytes(),
            ..Output::default()
        })
    }
}

pub(super) async fn response(mut body: Incoming) -> Result<Output> {
    // Moby can report a build failure inside an HTTP 200 response. Drain the
    // complete JSON stream, including records following moby.image.id.
    let mut replies = Replies::default();
    while let Some(frame) = body.frame().await {
        if let Some(data) = frame?.data_ref() {
            replies.push(data)?;
        }
    }
    replies.finish()
}
