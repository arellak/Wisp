//! Fast's private dockerd can invoke this helper as `nft -f -`.
//! All other invocations belong to the bundled nft executable.

#![deny(unsafe_code)]

use std::process::ExitCode;

#[cfg(any(target_os = "linux", test))]
mod scope;
#[cfg(target_os = "linux")]
mod sys;

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("wisp-fast-nft requires Linux");
    ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    use std::{env, os::unix::process::CommandExt, process::Command};

    if scope::eligible()
        && let Some(result) = sys::submit()
    {
        return result;
    }

    let error = Command::new("/usr/sbin/nft")
        .arg0("nft")
        .args(env::args_os().skip(1))
        .exec();
    eprintln!("could not run /usr/sbin/nft: {error}");
    ExitCode::FAILURE
}
