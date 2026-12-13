use std::{path::PathBuf, process::ExitCode};

use clap::{Args, Parser, Subcommand};
use wisp_agent::{ControlChannel, control_auth::SecretSource};

#[derive(Parser)]
#[command(
    name = "wisp-agent",
    version,
    about = "Wisp engine supervisor inside the VM"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Speak the control protocol, start containerd and dockerd and supervise them
    Serve(ServeArgs),
    /// Connect Linux Docker clients in this WSL distro to Wisp's Windows pipe
    #[cfg(target_os = "linux")]
    WslBridge {
        /// Absolute Linux path to Wisp's Windows docker.exe on a mounted drive
        #[arg(long)]
        docker_exe: PathBuf,
        /// New Unix socket inside a private directory owned by this user
        #[arg(long)]
        socket: PathBuf,
        /// The Windows pipe wispd serves for WSL clients
        #[arg(long, default_value = wisp_agent::linux::bridge::DEFAULT_PIPE)]
        pipe: String,
    },
    /// Relay framed datagrams on stdio to one UDP port on the VM's own loopback
    #[cfg(target_os = "linux")]
    UdpRelay {
        /// `127.0.0.1:<port>` or `[::1]:<port>`
        target: wisp_agent::udp_relay::Target,
    },
}

#[derive(Args)]
struct ServeArgs {
    /// Control channel: `stdio` (WSL) or `vsock:<port>` (own VM)
    #[arg(long, default_value = "stdio")]
    control: ControlChannel,
    /// Secret the host presents on `vsock:<port>`: `file:<path>` or `cmdline:<name>`
    #[arg(long, value_name = "SOURCE")]
    control_secret: Option<SecretSource>,
    /// cgroup2 mount of the agent's cgroup namespace
    #[arg(long, default_value = "/sys/fs/cgroup", hide = true)]
    cgroup_root: PathBuf,
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Serve(args) => serve(args),
        #[cfg(target_os = "linux")]
        Command::WslBridge {
            docker_exe,
            socket,
            pipe,
        } => match wisp_agent::linux::bridge::run(&docker_exe, &socket, &pipe) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("wisp-agent: cannot run the WSL bridge: {error}");
                ExitCode::FAILURE
            }
        },
        #[cfg(target_os = "linux")]
        Command::UdpRelay { target } => udp_relay(target),
    }
}

#[cfg(target_os = "linux")]
fn udp_relay(target: wisp_agent::udp_relay::Target) -> ExitCode {
    use wisp_agent::udp_relay::{FLOW_IDLE, run};

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("wisp-agent: error: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(
        tokio::io::stdin(),
        tokio::io::stdout(),
        target,
        FLOW_IDLE,
    )) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("wisp-agent: the UDP relay to {} failed: {e}", target.addr());
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
fn serve(args: ServeArgs) -> ExitCode {
    use wisp_agent::linux::serve::{ServeOptions, run};
    use wisp_agent_proto::ExitReason;

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("wisp-agent: error: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let options = ServeOptions {
        control: args.control,
        control_secret: args.control_secret,
        cgroup_root: args.cgroup_root,
    };
    let result = runtime.block_on(run(options));
    // The stdin reader blocks in a thread that a normal runtime drop would wait for.
    runtime.shutdown_background();
    match result {
        Ok(ExitReason::Fatal) => ExitCode::FAILURE,
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("wisp-agent: error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn serve(args: ServeArgs) -> ExitCode {
    let _ = (args.control, args.control_secret, args.cgroup_root);
    eprintln!("wisp-agent: error: `serve` runs only inside the Linux VM");
    ExitCode::FAILURE
}
