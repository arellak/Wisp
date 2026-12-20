//! Buffered, noninteractive Docker operations on the selected Wisp pipe.
//! Each command sees current engine state. Only connections are reused.

mod api;
mod build;
mod command;
mod display;
mod network;
mod pipe;
mod process;
mod service;
mod stats;
mod stream;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};

use super::Output;
use api::Engine;
use command::Command;
use pipe::Channels;

const LIMIT: usize = 4 * 1024 * 1024;
pub(super) const REUSE: std::time::Duration = std::time::Duration::from_secs(10);
pub(super) const PIPE_LIMIT: usize = 8 * 1024 * 1024;

pub(super) struct Client {
    engine: Engine,
}

pub(super) struct Grouped(command::Pipe);

impl Grouped {
    pub fn parse(args: &[String]) -> Option<Self> {
        let args = match args {
            [kind, rest @ ..] if kind == "container" => rest,
            _ => args,
        };
        let job = command::Pipe::transfer(args, false)?;
        if let command::Pipe::Run(options) = &job
            && options.path != "/containers/create"
        {
            return None;
        }
        Some(Self(job))
    }

    pub async fn execute(self, client: &Client) -> Result<Output> {
        client.transfer(self.0, Channels::Buffered(None)).await
    }
}

impl Client {
    pub(super) async fn release_idle(&self) {
        self.engine.release_idle().await;
    }

    pub(super) async fn pipe(&self, args: &[String], input: &[u8]) -> Result<Output> {
        ensure!(input.len() <= PIPE_LIMIT, "binary stdin exceeds 8 MiB");
        let command = command::Pipe::parse(args).context(
            "expected pipe exec -i CONTAINER COMMAND... or pipe run --rm -i [OPTIONS] IMAGE [COMMAND...] with a local image",
        )?;
        self.transfer(command, Channels::Buffered(Some(input)))
            .await
    }

    async fn transfer(&self, command: command::Pipe, channels: Channels<'_>) -> Result<Output> {
        match command {
            command::Pipe::Exec { name, argv } => {
                process::exec(&self.engine, &name, argv, channels).await
            }
            command::Pipe::Run(options) => process::create(&self.engine, options, channels).await,
        }
    }

    pub(super) fn new(pipe: &str) -> Result<Self> {
        Ok(Self {
            engine: Engine::new(pipe)?,
        })
    }

    pub(super) async fn image_id(&self, image: &str) -> Result<String> {
        ensure!(command::image_reference(image), "invalid image reference");
        let data = self
            .engine
            .get(&format!("/images/{image}/json"))
            .await?
            .with_context(|| format!("image {image} is unavailable locally"))?;
        let id = data["Id"].as_str().context("missing Docker image ID")?;
        let is_id = |value: &str| {
            value.strip_prefix("sha256:").is_some_and(|digest| {
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
        };
        ensure!(is_id(id), "expected a full SHA-256 Docker image ID");
        ensure!(!is_id(image) || image == id, "Docker image ID mismatch");
        Ok(id.to_owned())
    }

    /// None permits an official-client fallback. This is possible only
    /// before mutations, including when a missing image needs a registry.
    pub(super) async fn execute(&self, args: &[String]) -> Result<Option<Output>> {
        if let [op, rest @ ..] = args
            && op == "stream"
        {
            return stream::execute(&self.engine, rest).await.map(Some);
        }
        if let [op, rest @ ..] = args
            && op == "compose-exec"
        {
            return service::execute(&self.engine, rest).await.map(Some);
        }
        if let [op, rest @ ..] = args
            && op == "build-archive"
        {
            return build::archive(&self.engine, rest).await.map(Some);
        }
        if let [op, marker, cwd, rest @ ..] = args
            && op == "build"
            && marker == "--wisp-shell-v1"
        {
            return build::local(&self.engine, cwd, rest).await;
        }
        if let Some(operation) = network::Operation::parse(args) {
            return operation.execute(&self.engine).await;
        }
        let Some(command) = Command::parse(args) else {
            return Ok(None);
        };
        let output = match command {
            Command::Stats(plan) => stats::snapshot(&self.engine, plan).await?,
            Command::Port { path, private } => {
                return Ok(self
                    .engine
                    .get(&path)
                    .await?
                    .and_then(|info| network::published_port(&info, private)));
            }
            Command::Info(template) => {
                let data = self
                    .engine
                    .get("/info")
                    .await?
                    .context("missing Docker engine information")?;
                display::inspect(&data, Some(template))?
            }
            Command::CreateVolume(body) => {
                let created = self.engine.create("/volumes/create", &body).await?;
                let name = created["Name"]
                    .as_str()
                    .context("missing Docker volume name")?;
                ensure!(
                    match body["Name"].as_str() {
                        Some(expected) => name == expected,
                        None =>
                            name.len() == 64
                                && name
                                    .bytes()
                                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
                    },
                    "Docker returned an unexpected volume name",
                );
                Output {
                    stdout: format!("{name}\n").into_bytes(),
                    ..Output::default()
                }
            }
            Command::List(list) => {
                let data = self
                    .engine
                    .get(list.path())
                    .await?
                    .context("Docker list endpoint not found")?;
                display::list(&list, &data)?
            }
            Command::Inspect { paths, template } => {
                for path in paths {
                    if let Some(data) = self.engine.get(&path).await? {
                        return display::inspect(&data, template).map(Some);
                    }
                }
                return Ok(None);
            }
            Command::Change { method, path, name } => {
                self.engine.change(method, &path).await?;
                Output {
                    stdout: format!("{name}\n").into_bytes(),
                    ..Output::default()
                }
            }
            Command::Create(options) => {
                if options.pull_if_missing
                    && self
                        .engine
                        .get(&format!("/images/{}/json", options.image))
                        .await?
                        .is_none()
                {
                    return Ok(None);
                }
                process::create(&self.engine, options, Channels::Buffered(None)).await?
            }
            Command::Exec { name, argv, tty } => {
                let channels = if tty {
                    Channels::Tty
                } else {
                    Channels::Buffered(None)
                };
                process::exec(&self.engine, &name, argv, channels).await?
            }
        };
        Ok(Some(output))
    }
}
