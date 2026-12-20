pub mod client;
pub mod codec;
#[cfg(windows)]
pub mod docker_pipe;
pub mod endpoint;
pub mod launcher;
pub mod protocol;
pub mod server;
mod transport;
pub mod update;
#[cfg(windows)]
mod win32;

pub use client::{Client, ClientError, Subscription};
pub use codec::{CodecError, MAX_FRAME_LEN};
pub use endpoint::{Endpoint, EndpointError};
pub use launcher::{
    Connected, DaemonLauncher, InstanceArgs, LaunchError, connect_or_launch, spawn_detached,
};
pub use protocol::{
    COMPACT_PARAMS_VERSION, ClientMessage, EngineVersions, ErrorPayload, Event, GuiPage, Hello,
    HelloAck, LAZY_START_VERSION, LogLevel, LogLine, Method, Outcome, PROTOCOL_VERSION, PeerInfo,
    ProtocolVersion, QUIT_VERSION, REBOOT_NOTICE_VERSION, Reply, RequestId, Response,
    ServerMessage, ShowGui, TELEMETRY_VERSION, Topic, UPDATE_VERSION, UnknownPage, VersionInfo,
};
pub use server::{EventBus, Handler, Instance, Server, ServerError, acquire};
pub use transport::Listener;
pub use update::{
    DowngradeUpdate, InstallUpdate, RollbackOffer, UpdateOffer, UpdatePhase, UpdateState,
};
pub use wisp_core::EngineState;

/// The Docker API pipe `\\.\pipe\wisp_engine` (ADR-006).
pub const DEFAULT_DOCKER_PIPE: &str = "wisp_engine";

/// Keep the opt-in task service away from the regular control and Docker pipes.
pub fn isolated_task_profile(
    distro: &str,
    endpoint: Option<&str>,
    pipe: &str,
    custom_home: bool,
) -> bool {
    custom_home
        && distro
            .strip_prefix("wisp-test-fast-")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        && endpoint.is_some_and(|name| name == format!("{distro}-control"))
        && pipe == format!("{distro}-docker")
}

/// The pipe the WSL bridge dials for clients in other distros (GH-225). The relay checks their
/// requests for paths the engine cannot see.
pub fn wsl_docker_pipe(name: &str) -> String {
    format!("{name}_wsl")
}
