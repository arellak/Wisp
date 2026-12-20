//! Wisp's containerd Runtime v2 task supervisor. The Linux entry point is
//! a separate binary so the VM agent does not serve task RPCs.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod bootstrap;
mod events;
mod model;
mod rpc;
mod stats;
mod wire;

#[cfg(target_os = "linux")]
mod group;
#[cfg(target_os = "linux")]
mod oci;
#[cfg(target_os = "linux")]
mod reservation;
#[cfg(target_os = "linux")]
mod server;
#[cfg(target_os = "linux")]
mod streams;
#[cfg(target_os = "linux")]
mod sys;
#[cfg(target_os = "linux")]
mod task;
#[cfg(target_os = "linux")]
mod timings;

#[cfg(target_os = "linux")]
pub(crate) use reservation::Reservation;
#[cfg(target_os = "linux")]
pub(crate) use sys::Registered;

#[cfg(target_os = "linux")]
pub fn run() -> std::io::Result<()> {
    server::run().map_err(std::io::Error::other)
}
