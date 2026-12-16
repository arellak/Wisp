use std::{path::PathBuf, process::ExitCode};

use clap::{Args, Parser, Subcommand};
use wisp_agent::{ControlChannel, control_auth::SecretSource};

#[cfg(target_os = "linux")]
mod fast_namespace;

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
    /// Dedicated offline fast profile. Enter private namespaces before any worker starts.
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true)]
    fast_network: bool,
    /// Keep a handle for the fast profile's opt-in egress helper.
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires = "fast_network")]
    fast_egress: bool,
    /// Combined tmpfs budget for a disposable Docker and containerd store.
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires = "fast_network", value_parser = clap::value_parser!(u32).range(128..=65536))]
    fast_ephemeral_mib: Option<u32>,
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

    let original_net = match fast_namespace::prepare(&args) {
        Ok(original) => original,
        Err(error) => {
            eprintln!("wisp-agent: cannot isolate the fast profile: {error}");
            return ExitCode::FAILURE;
        }
    };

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
        fast_profile: args.fast_network,
        original_net,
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_private_network_requires_explicit_opt_in() {
        for enabled in [false, true] {
            let mut args = vec!["wisp-agent", "serve"];
            if enabled {
                args.push("--fast-network");
            }
            let Command::Serve(args) = Cli::try_parse_from(args).unwrap().command else {
                panic!("expected serve");
            };
            assert_eq!(args.fast_network, enabled);
            assert!(!args.fast_egress);
            assert!(args.fast_ephemeral_mib.is_none());
        }
    }

    #[test]
    fn disposable_storage_needs_a_private_profile_and_a_bounded_size() {
        assert!(
            Cli::try_parse_from(["wisp-agent", "serve", "--fast-ephemeral-mib", "512"]).is_err(),
        );
        for size in ["0", "1", "127", "65537", "unlimited", "768"] {
            let result = Cli::try_parse_from([
                "wisp-agent",
                "serve",
                "--fast-network",
                "--fast-ephemeral-mib",
                size,
            ]);
            assert_eq!(result.is_ok(), size == "768");
        }
    }

    #[test]
    fn egress_cannot_be_requested_without_an_isolated_fast_profile() {
        assert!(Cli::try_parse_from(["wisp-agent", "serve", "--fast-egress"]).is_err());
        let parsed =
            Cli::try_parse_from(["wisp-agent", "serve", "--fast-network", "--fast-egress"])
                .unwrap();
        let Command::Serve(args) = parsed.command else {
            panic!("expected serve");
        };
        assert!(args.fast_network && args.fast_egress);
    }

    #[test]
    fn the_fast_profile_cannot_use_an_own_vm_control_channel() {
        let parsed = Cli::try_parse_from([
            "wisp-agent",
            "serve",
            "--fast-network",
            "--control",
            "vsock:42",
            "--cgroup-root",
            "/invalid",
        ])
        .unwrap();
        let Command::Serve(args) = parsed.command else {
            panic!("expected serve");
        };
        let error = fast_namespace::prepare(&args).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}
