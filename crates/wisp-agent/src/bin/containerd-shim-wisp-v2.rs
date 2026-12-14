//! Task runtime launched inside Wisp's Linux distro by containerd.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    match wisp_agent::runtime::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("containerd-shim-wisp-v2: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("Wisp's container runtime requires Linux");
    std::process::ExitCode::FAILURE
}
