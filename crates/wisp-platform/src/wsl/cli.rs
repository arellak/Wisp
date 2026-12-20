use std::{
    ffi::OsStr,
    io,
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};

use super::{
    DistroName, WslAction, WslError,
    detect::{VersionReport, classify_version_failure, parse_version_output},
    output::{decode_output, error_code, parse_distro_list},
};

const QUICK: Duration = Duration::from_secs(60);
const SLOW: Duration = Duration::from_secs(15 * 60);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(crate) const ROOT: &str = "root";

pub(crate) fn command() -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.env("WSL_UTF8", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// A `wsl.exe` child that dies with wispd, even when wispd is killed.
#[derive(Debug)]
pub(crate) struct Contained {
    pub child: Child,
    #[cfg(windows)]
    _job: super::win32::KillOnCloseJob,
}

pub(crate) fn spawn(cmd: &mut Command, action: WslAction) -> Result<Contained, WslError> {
    #[cfg(windows)]
    let (child, job) = super::win32::spawn_in_job(cmd, CREATE_NO_WINDOW)
        .map_err(|e| WslError::spawn(action, e))?;
    #[cfg(not(windows))]
    let child = cmd.spawn().map_err(|e| WslError::spawn(action, e))?;
    Ok(Contained {
        child,
        #[cfg(windows)]
        _job: job,
    })
}

pub(crate) fn exec_command<S: AsRef<OsStr>>(
    distro: &DistroName,
    program: &str,
    args: &[S],
) -> Command {
    let mut cmd = command();
    cmd.args(["--distribution"])
        .arg(distro)
        .args(["--user", ROOT, "--exec", program])
        .args(args);
    cmd
}

struct Captured {
    success: bool,
    status: String,
    stdout: String,
    text: String,
}

async fn capture(
    action: WslAction,
    mut cmd: Command,
    limit: Duration,
    input: Option<Vec<u8>>,
) -> Result<Captured, WslError> {
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let contained = spawn(&mut cmd, action)?;
    let mut child = contained.child;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        tokio::spawn(async move {
            if let Err(e) = stdin.write_all(&input).await {
                tracing::debug!(error = %e, "wsl.exe did not read all of its input");
            }
        });
    }
    let output = collect(&mut child, action, limit).await?;
    let stdout = decode_output(&output.stdout);
    let stderr = decode_output(&output.stderr);
    let text = format!("{}\n{}", stdout.trim(), stderr.trim())
        .trim()
        .to_owned();
    Ok(Captured {
        success: output.status.success(),
        status: output.status.to_string(),
        stdout,
        text,
    })
}

/// Reads the output and waits for the exit. Past `limit` or on a pipe error it kills the child
/// and waits for that too, so no `wsl.exe` outlives the call (GH-88). A dropped call kills it
/// through `kill_on_drop` and the job.
async fn collect(
    child: &mut Child,
    action: WslAction,
    limit: Duration,
) -> Result<Output, WslError> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let finished = async {
        let (status, stdout, stderr) =
            tokio::try_join!(child.wait(), read_all(stdout), read_all(stderr))?;
        io::Result::Ok(Output {
            status,
            stdout,
            stderr,
        })
    };
    let result = tokio::time::timeout(limit, finished).await;
    let error = match result {
        Ok(Ok(output)) => return Ok(output),
        Ok(Err(e)) => WslError::spawn(action, e),
        Err(_) => WslError::Timeout {
            action,
            after: limit,
        },
    };
    if let Ok(None) = child.try_wait()
        && let Err(e) = child.kill().await
    {
        tracing::warn!(error = %e, %action, "cannot kill wsl.exe");
    }
    Err(error)
}

async fn read_all(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes).await?;
    }
    Ok(bytes)
}

async fn run(
    action: WslAction,
    distro: Option<&DistroName>,
    cmd: Command,
    limit: Duration,
) -> Result<String, WslError> {
    run_with_input(action, distro, cmd, limit, None).await
}

async fn run_with_input(
    action: WslAction,
    distro: Option<&DistroName>,
    cmd: Command,
    limit: Duration,
    input: Option<Vec<u8>>,
) -> Result<String, WslError> {
    let captured = capture(action, cmd, limit, input).await?;
    if captured.success {
        Ok(captured.stdout)
    } else {
        Err(WslError::from_output(
            action,
            distro,
            captured.status,
            &captured.text,
        ))
    }
}

pub async fn version() -> Result<VersionReport, WslError> {
    let mut cmd = command();
    cmd.arg("--version");
    let captured = capture(WslAction::Version, cmd, QUICK, None).await?;
    match parse_version_output(&captured.stdout) {
        Some(report) if captured.success => Ok(report),
        _ => Err(classify_version_failure(&captured.text)),
    }
}

/// All registered distros. Read-only, so it may see distros Wisp does not manage.
pub async fn list() -> Result<Vec<String>, WslError> {
    let mut cmd = command();
    cmd.args(["--list", "--quiet"]);
    let captured = capture(WslAction::List, cmd, QUICK, None).await?;
    if captured.success {
        return Ok(parse_distro_list(&captured.stdout));
    }
    if error_code(&captured.text)
        .is_some_and(|code| code.contains("WSL_E_DEFAULT_DISTRO_NOT_FOUND"))
    {
        return Ok(Vec::new());
    }
    Err(WslError::from_output(
        WslAction::List,
        None,
        captured.status,
        &captured.text,
    ))
}

pub async fn is_registered(distro: &DistroName) -> Result<bool, WslError> {
    Ok(list().await?.iter().any(|name| name == distro.as_str()))
}

pub async fn import(
    distro: &DistroName,
    install_dir: &Path,
    tarball: &Path,
) -> Result<(), WslError> {
    import_image(distro, install_dir, tarball, false).await
}

pub(super) async fn import_disk(
    distro: &DistroName,
    install_dir: &Path,
    disk: &super::fast_disk::Template,
) -> Result<(), WslError> {
    import_image(distro, install_dir, &disk.path, true).await
}

async fn import_image(
    distro: &DistroName,
    install_dir: &Path,
    image: &Path,
    vhd: bool,
) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--import").arg(distro).arg(install_dir).arg(image);
    if vhd {
        // Import a private copy. Import-in-place would share or consume the template.
        cmd.arg("--vhd");
    }
    cmd.args(["--version", "2"]);
    run(WslAction::Import, Some(distro), cmd, SLOW)
        .await
        .map(drop)
}

pub(super) async fn is_running(distro: &DistroName) -> Result<bool, WslError> {
    let mut cmd = command();
    cmd.args(["--list", "--running", "--quiet"]);
    let text = run(WslAction::List, None, cmd, QUICK).await?;
    Ok(parse_distro_list(&text)
        .iter()
        .any(|name| name.eq_ignore_ascii_case(distro.as_str())))
}

pub(super) async fn move_distro(distro: &DistroName, target: &Path) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--manage").arg(distro).arg("--move").arg(target);
    run(
        WslAction::Move,
        Some(distro),
        cmd,
        Duration::from_secs(6 * 3600),
    )
    .await
    .map(drop)
}

pub async fn set_sparse(distro: &DistroName) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--manage")
        .arg(distro)
        .args(["--set-sparse", "true"]);
    run(WslAction::SetSparse, Some(distro), cmd, QUICK)
        .await
        .map(drop)
}

/// Detaches the stopped distro's VHDX from the WSL VM and compacts it; refused for sparse disks.
pub async fn compact(distro: &DistroName) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--manage").arg(distro).arg("--compact");
    run(WslAction::Compact, Some(distro), cmd, SLOW)
        .await
        .map(drop)
}

pub async fn terminate(distro: &DistroName) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--terminate").arg(distro);
    run(WslAction::Terminate, Some(distro), cmd, QUICK)
        .await
        .map(drop)
}

/// The test cleanup path can never unregister the production engine.
pub async fn unregister_test_distro(distro: &DistroName) -> Result<(), WslError> {
    if !distro.is_test() {
        return Err(WslError::Protected(distro.clone()));
    }
    unregister(distro).await
}

/// Unregisters the distro, which deletes its disk, only when its disk lives in `install_dir`.
pub async fn unregister_managed(distro: &DistroName, install_dir: &Path) -> Result<(), WslError> {
    super::lxss::ensure_managed(distro, install_dir)?;
    unregister(distro).await
}

async fn unregister(distro: &DistroName) -> Result<(), WslError> {
    let mut cmd = command();
    cmd.arg("--unregister").arg(distro);
    run(WslAction::Unregister, Some(distro), cmd, QUICK)
        .await
        .map(drop)
}

/// Connect one loopback client to a running container from the Wisp guest.
/// The job owns the guest command until the connection ends or the engine stops.
pub async fn bridge_tcp(
    distro: &DistroName,
    destination: std::net::SocketAddrV4,
    mut client: tokio::net::TcpStream,
) -> io::Result<()> {
    if !destination.ip().is_private() || destination.port() == 0 {
        return Err(io::Error::other("expected a private container address"));
    }
    let mut cmd = exec_command(
        distro,
        "/usr/bin/nc",
        &[destination.ip().to_string(), destination.port().to_string()],
    );
    cmd.stdin(Stdio::piped()).stderr(Stdio::null());
    let mut job = spawn(&mut cmd, WslAction::Exec).map_err(io::Error::other)?;
    let input = job
        .child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing nc stdin"))?;
    let output = job
        .child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing nc stdout"))?;
    let mut stream = tokio::io::join(output, input);
    tokio::io::copy_bidirectional(&mut client, &mut stream).await?;
    Ok(())
}

/// `wisp-agent udp-relay` in the engine distro (GH-275). Dropping it ends the relay.
pub struct UdpRelayProcess {
    input: tokio::process::ChildStdin,
    output: tokio::process::ChildStdout,
    process: Contained,
}

impl UdpRelayProcess {
    /// The relay's stdin and stdout, and a guard that ends the relay when dropped.
    pub fn into_parts(
        self,
    ) -> (
        tokio::process::ChildStdin,
        tokio::process::ChildStdout,
        Box<dyn Send>,
    ) {
        (self.input, self.output, Box::new(self.process))
    }
}

pub fn udp_relay(distro: &DistroName, target: std::net::SocketAddr) -> io::Result<UdpRelayProcess> {
    if !target.ip().is_loopback() || target.port() == 0 {
        return Err(io::Error::other("expected a port on the VM's loopback"));
    }
    let mut cmd = exec_command(
        distro,
        super::backend::AGENT_PROGRAM,
        &["udp-relay".to_owned(), target.to_string()],
    );
    cmd.stdin(Stdio::piped()).stderr(Stdio::null());
    let mut process = spawn(&mut cmd, WslAction::Exec).map_err(io::Error::other)?;
    let input = process
        .child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing relay stdin"))?;
    let output = process
        .child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing relay stdout"))?;
    Ok(UdpRelayProcess {
        input,
        output,
        process,
    })
}

pub async fn exec<S: AsRef<OsStr>>(
    distro: &DistroName,
    program: &str,
    args: &[S],
) -> Result<String, WslError> {
    let cmd = exec_command(distro, program, args);
    run(WslAction::Exec, Some(distro), cmd, QUICK).await
}

pub async fn exec_with_stdin<S: AsRef<OsStr>>(
    distro: &DistroName,
    program: &str,
    args: &[S],
    stdin: std::fs::File,
) -> Result<String, WslError> {
    let mut cmd = exec_command(distro, program, args);
    cmd.stdin(Stdio::from(stdin));
    run(WslAction::Exec, Some(distro), cmd, SLOW).await
}

pub async fn exec_with_input<S: AsRef<OsStr>>(
    distro: &DistroName,
    program: &str,
    args: &[S],
    input: Vec<u8>,
) -> Result<String, WslError> {
    let cmd = exec_command(distro, program, args);
    run_with_input(WslAction::Exec, Some(distro), cmd, QUICK, Some(input)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn fake_wsl(seconds: u32) -> Command {
        let mut cmd = Command::new("ping.exe");
        cmd.args(["-n", &(seconds + 1).to_string(), "127.0.0.1"]);
        cmd
    }

    #[cfg(not(windows))]
    fn fake_wsl(seconds: u32) -> Command {
        let mut cmd = Command::new("sleep");
        cmd.arg(seconds.to_string());
        cmd
    }

    fn spawn_fake(seconds: u32) -> Child {
        let mut cmd = fake_wsl(seconds);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd.spawn().unwrap()
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cancelling_a_capture_does_not_leave_the_child_running() {
        let mut cmd = fake_wsl(60);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut contained = spawn(&mut cmd, WslAction::Exec).unwrap();
        let pid = contained.child.id().unwrap();
        let running = || {
            crate::probe::processes()
                .unwrap()
                .iter()
                .any(|p| p.pid == pid)
        };
        assert!(running());

        // Cancel while collect is waiting for output, before its own timeout.
        let cancelled = tokio::time::timeout(
            Duration::from_millis(100),
            collect(&mut contained.child, WslAction::Exec, QUICK),
        )
        .await;
        assert!(cancelled.is_err());
        drop(contained);
        tokio::time::timeout(Duration::from_secs(5), async {
            while running() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the fake wsl.exe process survived cancellation");
    }

    #[tokio::test]
    async fn a_child_past_the_limit_is_killed_and_reaped() {
        let mut child = spawn_fake(60);
        let error = collect(&mut child, WslAction::Exec, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(matches!(error, WslError::Timeout { .. }), "{error:?}");
        assert!(
            child.try_wait().unwrap().is_some(),
            "the child exited before collect returned",
        );
    }

    #[tokio::test]
    async fn a_finished_child_is_reaped_with_its_output() {
        let mut child = spawn_fake(0);
        let output = collect(&mut child, WslAction::Exec, Duration::from_secs(30))
            .await
            .unwrap();
        assert!(output.status.success());
        assert!(child.try_wait().unwrap().is_some());
    }
}
