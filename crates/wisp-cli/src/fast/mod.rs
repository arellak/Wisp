//! Optional single-user client. Each request is answered exactly once, in order.
//! Unsupported commands and unverified inputs can delegate before submission.
//! A submitted operation is never retried through the fallback.

use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde::Serialize;
use wisp_agent_proto::task::{MAX_PARALLEL, TaskRequest, TaskResult};
use wisp_ipc::{Client, Method, Reply, isolated_task_profile as isolated};

use crate::session::Session;

mod cache;
mod compose;
mod docker;
mod parallel;
#[cfg(test)]
mod tests;

const MAX_REQUEST: usize = 128 * 1024;
const PIPE_REPLY: &str = "WFP1";

#[derive(Default, Debug)]
struct Output {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Serialize)]
struct Response {
    code: i32,
    stdout: String,
    stderr: String,
    fallback: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    launch: Option<DockerLaunch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipe_reply: Option<&'static str>,
}

fn command_error(error: anyhow::Error) -> Output {
    Output {
        code: 125,
        stderr: format!("wisp fast: {error:#}\n").into_bytes(),
        ..Output::default()
    }
}

fn response(result: Result<Option<Output>>) -> Response {
    let fallback = matches!(result, Ok(None));
    let out = result
        .map(Option::unwrap_or_default)
        .unwrap_or_else(command_error);
    Response {
        code: out.code,
        stdout: BASE64_STANDARD.encode(out.stdout),
        stderr: BASE64_STANDARD.encode(out.stderr),
        fallback,
        launch: None,
        pipe_reply: None,
    }
}

fn write_pipe_reply(mut writer: impl Write, result: Result<Output>) -> Result<()> {
    let out = result.unwrap_or_else(command_error);
    ensure!(
        out.stdout.len().saturating_add(out.stderr.len()) <= docker::PIPE_LIMIT,
        "binary output exceeds 8 MiB",
    );
    writer.write_all(PIPE_REPLY.as_bytes())?;
    writer.write_all(&out.code.to_le_bytes())?;
    writer.write_all(&(out.stdout.len() as u32).to_le_bytes())?;
    writer.write_all(&(out.stderr.len() as u32).to_le_bytes())?;
    writer.write_all(&out.stdout)?;
    writer.write_all(&out.stderr)?;
    writer.flush()?;
    Ok(())
}

// Until resolution, a non-prepared task can contain a local Docker tag.
fn image_to_resolve(request: &mut TaskRequest) -> Option<&mut String> {
    match request {
        TaskRequest::Prepare { image, .. }
        | TaskRequest::Run { image, .. }
        | TaskRequest::RunPeer {
            image,
            prepared: false,
            ..
        } => Some(image),
        TaskRequest::RunPrepared { .. }
        | TaskRequest::RunPeer { prepared: true, .. }
        | TaskRequest::Prune {} => None,
    }
}

fn parse_task(args: &[String]) -> Result<TaskRequest> {
    match args {
        [op] if op == "prune" => Ok(TaskRequest::Prune {}),
        [op, image] if op == "prepare" && !image.starts_with('-') => Ok(TaskRequest::Prepare {
            image: image.clone(),
            slots: 1,
        }),
        [op, flag, count, image]
            if op == "prepare" && flag == "--slots" && !image.starts_with('-') =>
        {
            let slots = count.parse::<u8>().context("expected --slots 1 to 4")?;
            ensure!(
                (1..=MAX_PARALLEL).contains(&slots),
                "expected --slots 1 to 4",
            );
            Ok(TaskRequest::Prepare {
                image: image.clone(),
                slots,
            })
        }
        [op, rest @ ..] if op == "run" => parse_run(rest),
        _ => bail!(
            "expected task prepare [--slots N] IMAGE, task run [--prepared] [--peer PORT [--bridge] [--fresh-network]] IMAGE -- COMMAND [ARG…], or task prune",
        ),
    }
}

fn parse_run(args: &[String]) -> Result<TaskRequest> {
    let mut args = args.iter();
    let mut prepared = false;
    let mut port = None;
    let mut bridge = false;
    let mut fresh = false;
    let image = loop {
        let arg = args.next().context("task run requires an image")?;
        match arg.as_str() {
            "--prepared" if !prepared => prepared = true,
            "--bridge" if !bridge => bridge = true,
            "--fresh-network" if !fresh => fresh = true,
            "--peer" if port.is_none() => {
                let value = args.next().context("expected --peer PORT")?;
                port = Some(
                    value
                        .parse::<u16>()
                        .ok()
                        .filter(|&p| p > 0 && value.bytes().all(|b| b.is_ascii_digit()))
                        .context("expected --peer PORT from 1 to 65535")?,
                );
            }
            flag if flag.starts_with('-') => bail!("unknown or repeated task run option {flag}"),
            "" => bail!("task run requires an image"),
            _ => break arg.clone(),
        }
    };
    ensure!(
        port.is_some() || (!bridge && !fresh),
        "--bridge and --fresh-network require --peer PORT",
    );
    let mut argv = args.as_slice();
    if argv.first().is_some_and(|s| s == "--") {
        argv = &argv[1..];
    } else {
        ensure!(port.is_none(), "expected IMAGE -- COMMAND for a peer task");
    }
    ensure!(!argv.is_empty(), "task run requires an explicit command");
    let argv = argv.to_vec();
    let request = if let Some(port) = port {
        TaskRequest::RunPeer {
            image,
            argv,
            prepared,
            port,
            bridge,
            fresh,
        }
    } else if prepared {
        TaskRequest::RunPrepared { image, argv }
    } else {
        TaskRequest::Run { image, argv }
    };
    if prepared {
        request.validate().map_err(anyhow::Error::msg)?;
    }
    Ok(request)
}

struct Connection<'a> {
    session: &'a Session,
    docker: docker::Client,
    control: Option<Client>,
}

impl Connection<'_> {
    async fn lifecycle(&mut self, start: bool) -> Result<Option<Output>> {
        self.docker.release_idle().await;
        if start {
            let client = self.session.connect_or_launch().await?;
            require_fast_daemon(&client)?;
            client.start_engine().await?;
            self.control = Some(client);
        } else {
            let client = match self.control.take() {
                Some(client) => Some(client),
                None => self.session.connect().await?,
            };
            if let Some(client) = client {
                stop_profile(client).await?;
            }
            await_shutdown(self.session).await?;
        }
        Ok(Some(Output::default()))
    }

    async fn dispatch(&mut self, args: &[String]) -> Result<Option<Output>> {
        ensure!(!args.is_empty(), "missing fast command");
        if args[0] == "profile-start" {
            let ephemeral = wisp_core::paths::fast_ephemeral_mib()? != 0;
            ensure!(
                if ephemeral {
                    args == ["profile-start", "--ephemeral"]
                } else if wisp_core::paths::fast_disk() {
                    args == ["profile-start", "--fast-disk"]
                } else {
                    args.len() == 1
                },
                "use the matching Fast shell module and storage setting",
            );
            return self.lifecycle(true).await;
        }
        if args == ["profile-shutdown"] {
            return self.lifecycle(false).await;
        }
        if args[0] == "parallel" {
            return parallel::dispatch(self, &args[1..]).await.map(Some);
        }
        if args[0] == "compose-cache" {
            return cache::compose(&args[1..]).map(Some);
        }
        if args[0] != "task" {
            return self.docker.execute(args).await;
        }
        let mut request = parse_task(&args[1..])?;
        self.ensure_control().await?.check_fast_task(&request)?;
        if let Some(image) = image_to_resolve(&mut request) {
            *image = self.docker.image_id(image).await?;
        }
        request.validate().map_err(anyhow::Error::msg)?;
        let result = self.request(request).await;
        if result.is_err() {
            // A later command can reconnect. Do not retry a possibly accepted request.
            self.control = None;
        }
        result.map(Some)
    }

    async fn ensure_control(&mut self) -> Result<&Client> {
        ensure!(
            !wisp_core::policy::current().disable_tools,
            "Tools are disabled by machine policy",
        );
        if self.control.is_none() {
            let client = self
                .session
                .connect()
                .await?
                .context("start the fast profile first")?;
            require_fast_daemon(&client)?;
            self.control = Some(client);
        }
        self.control.as_ref().context("missing daemon connection")
    }

    async fn request(&self, request: TaskRequest) -> Result<Output> {
        let client = self.control.as_ref().context("missing daemon connection")?;
        // Return the ID that was actually staged, even if the tag changes
        // while the image is being prepared. No second inspection is needed.
        let prepared = match &request {
            TaskRequest::Prepare { image, .. } => Some(format!("{image}\n").into_bytes()),
            _ => None,
        };
        let answered = client
            .request_with_timeout(Method::FastTask(request), Duration::from_secs(125))
            .await;
        let Reply::FastTask(TaskResult {
            code,
            stdout,
            stderr,
        }) = answered?
        else {
            bail!("unexpected response to fast task");
        };
        Ok(Output {
            code: code.into(),
            stdout: prepared.filter(|_| code == 0).unwrap_or(stdout),
            stderr,
        })
    }
}

fn require_fast_daemon(client: &Client) -> Result<()> {
    ensure!(
        client.server().protocol_version >= wisp_ipc::protocol::FAST_TASK_VERSION,
        "the selected daemon does not support the fast profile",
    );
    Ok(())
}

async fn stop_profile(client: Client) -> Result<()> {
    require_fast_daemon(&client)?;
    // Shutdown acknowledges the request before the daemon drains. Stop
    // explicitly so we can report a failed guest shutdown to the user.
    client.stop_engine().await?;
    client.shutdown().await?;
    Ok(())
}

async fn await_shutdown(session: &Session) -> Result<()> {
    use wisp_platform::probe::{PipeState, pipe_state};

    let control = session
        .endpoint_name
        .as_deref()
        .context("missing fast endpoint")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut pause = Duration::from_millis(5);
    loop {
        if pipe_state(control)? == PipeState::Absent
            && pipe_state(&session.docker_pipe)? == PipeState::Absent
        {
            return Ok(());
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "the fast daemon still owns its endpoints",
        );
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

fn read_request(input: &mut impl BufRead) -> Result<Option<Vec<String>>> {
    let mut line = Vec::new();
    if input
        .take((MAX_REQUEST + 1) as u64)
        .read_until(b'\n', &mut line)?
        == 0
    {
        return Ok(None);
    }
    ensure!(line.len() <= MAX_REQUEST, "fast request exceeds 128 KiB");
    ensure!(line.last() == Some(&b'\n'), "truncated fast request");
    let args: Vec<String> = serde_json::from_slice(&line).context("expected a JSON argv array")?;
    ensure!(!args.is_empty(), "empty request");
    Ok(Some(args))
}

enum Frame {
    Command(Vec<String>),
    Pipe {
        args: Vec<String>,
        input: Vec<u8>,
        binary_reply: bool,
    },
}

/// Both pipe verbs consume exactly the byte count in argv[1]. Only the
/// reply encoding differs. An invalid frame terminates the whole session.
fn read_frame(reader: &mut impl BufRead) -> Result<Option<Frame>> {
    let Some(mut args) = read_request(reader)? else {
        return Ok(None);
    };
    let binary_reply = match args[0].as_str() {
        "pipe" => false,
        "pipe-binary" => true,
        _ => return Ok(Some(Frame::Command(args))),
    };
    let count = args.get(1).context("missing binary input length")?;
    ensure!(
        !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()),
        "invalid binary input length",
    );
    let count: usize = count.parse().context("invalid binary input length")?;
    ensure!(count <= docker::PIPE_LIMIT, "binary stdin exceeds 8 MiB");
    let mut input = vec![0; count];
    reader
        .read_exact(&mut input)
        .context("truncated binary frame")?;
    Ok(Some(Frame::Pipe {
        args: args.split_off(2),
        input,
        binary_reply,
    }))
}

fn redirected_stdin() -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let stdin = io::stdin();
    ensure!(!stdin.is_terminal(), "fast pipe requires redirected stdin");
    stdin
        .lock()
        .take((docker::PIPE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= docker::PIPE_LIMIT,
        "binary stdin exceeds 8 MiB",
    );
    Ok(bytes)
}

async fn serve(mut connection: Connection<'_>, shell: Option<&Path>) -> Result<()> {
    loop {
        let mut read = tokio::task::spawn_blocking(|| read_frame(&mut io::stdin().lock()));
        // Keep one blocking stdin reader. Only pooled, unused Docker pipes
        // are closed while this command session is idle.
        let frame = match tokio::time::timeout(docker::REUSE, &mut read).await {
            Ok(frame) => frame??,
            Err(_) => {
                connection.docker.release_idle().await;
                read.await??
            }
        };
        let Some(frame) = frame else {
            return Ok(());
        };
        let reply = match frame {
            Frame::Command(argv) => {
                let explicit = shell.is_some() && argv[0] == "forward";
                let result = if explicit {
                    Ok(None)
                } else {
                    connection.dispatch(&argv).await
                };
                if matches!(result, Ok(None))
                    && let Some(home) = shell
                {
                    // The shell already owns the original argv and console
                    // handles. Keep both out of the response.
                    let args = if explicit { &argv[1..] } else { &argv[..] };
                    match launch_for(connection.session, home, args) {
                        Ok(launch) => Response {
                            launch: Some(launch.for_shell(
                                home,
                                &connection.session.paths.resources_dir,
                                &argv,
                            )),
                            ..response(Ok(None))
                        },
                        Err(error) => response(Err(error)),
                    }
                } else {
                    let mut reply = response(result);
                    if shell.is_some() && argv[0] == "profile-start" && reply.code == 0 {
                        reply.pipe_reply = Some(PIPE_REPLY);
                    }
                    reply
                }
            }
            Frame::Pipe {
                args,
                input,
                binary_reply,
            } => {
                let result = connection.docker.pipe(&args, &input).await;
                if binary_reply {
                    write_pipe_reply(io::stdout().lock(), result)?;
                    continue;
                }
                response(result.map(Some))
            }
        };
        let mut output = io::stdout().lock();
        serde_json::to_writer(&mut output, &reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

fn docker_exe(session: &Session) -> Result<PathBuf> {
    select_docker(
        &session.paths.resources_dir,
        &std::env::current_exe()?,
        &session.paths.bin_dir(),
    )
    .context("the bundled Docker CLI is required for this command")
}

fn bundled_docker(resources: &Path, cli: &Path) -> PathBuf {
    if cli.parent() == Some(resources) {
        resources.join("docker.exe")
    } else {
        resources.join("bin/docker.exe")
    }
}

fn select_docker(resources: &Path, cli: &Path, bin: &Path) -> Option<PathBuf> {
    let program = bundled_docker(resources, cli);
    // Installed and portable modules validate the sibling at start. Do not
    // let another copy in bin/bin or the profile take over if it disappears.
    if program.is_file() {
        return Some(program);
    }
    if cli.parent() == Some(resources) {
        return None;
    }
    [cli.with_file_name("docker.exe"), bin.join("docker.exe")]
        .into_iter()
        .find(|path| path.is_file())
}

#[derive(Serialize)]
struct DockerLaunch {
    program: PathBuf,
    // Older shell modules ignore this and still invoke docker.exe.
    #[serde(skip_serializing_if = "Option::is_none")]
    compose_plugin: Option<PathBuf>,
    host: String,
    config: PathBuf,
    remove: &'static [&'static str],
}

fn docker_plan(
    exe: &Path,
    home: &Path,
    resources: &Path,
    pipe: &str,
    args: &[String],
) -> Result<DockerLaunch> {
    ensure!(
        args == ["--version"]
            || args == ["-v"]
            || args
                .first()
                .is_some_and(|s| !s.starts_with('-') && !s.is_empty()),
        "use a Docker subcommand without global options in the isolated profile",
    );
    #[derive(serde::Deserialize)]
    struct Config {
        #[serde(rename = "cliPluginsExtraDirs")]
        plugins: Vec<PathBuf>,
    }

    let config = home.join("docker");
    let file = std::fs::File::open(config.join("config.json"))
        .context("missing Docker configuration for this profile")?;
    let client_config: Config = serde_json::from_reader(io::BufReader::new(file))
        .context("invalid Docker configuration for this profile")?;
    ensure!(
        client_config.plugins == [resources.join("cli-plugins")],
        "use this profile's original Docker CLI resources",
    );
    let remove = &[
        "DOCKER_CONTEXT",
        "DOCKER_TLS",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
        "DOCKER_API_VERSION",
        "DOCKER_DEFAULT_PLATFORM",
        "DOCKER_CLI_PLUGIN_EXTRA_DIRS",
        "DOCKER_AUTH_CONFIG",
        "BUILDX_CONFIG",
        "BUILDX_BUILDER",
        "BUILDKIT_HOST",
    ];
    Ok(DockerLaunch {
        program: std::path::absolute(exe)?,
        compose_plugin: None,
        config: std::path::absolute(config)?,
        host: format!("npipe:////./pipe/{pipe}"),
        remove,
    })
}

impl DockerLaunch {
    fn for_shell(mut self, home: &Path, resources: &Path, argv: &[String]) -> Self {
        // Match the original shell arguments, including an explicit "forward".
        self.compose_plugin = compose::plugin(home, resources, &self.program, argv);
        self
    }

    fn command(&self, args: &[String]) -> tokio::process::Command {
        let mut client = tokio::process::Command::new(&self.program);
        for key in self.remove {
            client.env_remove(key);
        }
        client
            .env("DOCKER_CONFIG", &self.config)
            .env("DOCKER_HOST", &self.host)
            .arg("--host")
            .arg(&self.host)
            .args(args)
            .kill_on_drop(true);
        client
    }
}

fn launch_for(session: &Session, home: &Path, args: &[String]) -> Result<DockerLaunch> {
    docker_plan(
        &docker_exe(session)?,
        home,
        &session.paths.resources_dir,
        &session.docker_pipe,
        args,
    )
}

async fn forward(session: &Session, home: &Path, args: &[String]) -> Result<u8> {
    let status = launch_for(session, home, args)?
        .command(args)
        .status()
        .await
        .context("cannot launch the bundled Docker CLI")?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1))
}

pub(crate) async fn run(session: &Session, args: Vec<String>) -> Result<u8> {
    if args == ["powershell"] {
        io::stdout().write_all(include_bytes!("Wisp.Fast.psm1"))?;
        return Ok(0);
    }
    ensure!(
        isolated(
            session.distro.as_str(),
            session.endpoint_name.as_deref(),
            &session.docker_pipe,
            std::env::var_os("WISP_HOME").is_some_and(|home| !home.is_empty()),
        ),
        "fast mode requires an isolated home, distro and endpoints. See docs/fast.md",
    );
    let home = session.paths.fast_home(
        session.distro.as_str(),
        std::env::var("WISP_FAST_EGRESS").ok().as_deref() == Some("1"),
    )?;
    if let [op, rest @ ..] = &args[..]
        && op == "forward"
    {
        return forward(session, home, rest).await;
    }
    let mut connection = Connection {
        session,
        docker: docker::Client::new(&session.docker_pipe)?,
        control: None,
    };
    if args == ["serve"] || args == ["serve", "--shell"] {
        serve(connection, (args.len() == 2).then_some(home)).await?;
        return Ok(0);
    }
    let out = if let [op, rest @ ..] = &args[..]
        && op == "pipe"
    {
        ensure!(cfg!(windows), "the Wisp Docker pipe requires Windows");
        let input = redirected_stdin()?;
        connection.docker.pipe(rest, &input).await?
    } else {
        let Some(out) = connection.dispatch(&args).await? else {
            return forward(session, home, &args).await;
        };
        out
    };
    io::stdout().write_all(&out.stdout)?;
    io::stderr().write_all(&out.stderr)?;
    Ok(u8::try_from(out.code).unwrap_or(1))
}
