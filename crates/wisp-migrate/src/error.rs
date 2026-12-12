use std::{io, path::PathBuf};

use crate::manifest::Manifest;

#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error("invalid Docker host {host:?}: {reason}")]
    InvalidHost { host: String, reason: &'static str },
    #[error("cannot connect to the Docker engine at {host}: {source}")]
    Connect {
        host: String,
        #[source]
        source: bollard::errors::Error,
    },
    #[error("the Docker engine at {host} failed to {action}: {source}")]
    Api {
        host: String,
        action: String,
        #[source]
        source: bollard::errors::Error,
    },
    #[error("cannot read {path} from the Docker engine at {host}: {reason}")]
    Raw {
        host: String,
        path: String,
        reason: String,
    },
    #[error(
        "the source and the target are the same Docker engine (ID {id}); point --from at \
         Docker Desktop's engine"
    )]
    SameEngine { id: String },
    #[error(
        "the source engine runs {os_type} containers; switch Docker Desktop to Linux \
         containers first"
    )]
    NotLinux { os_type: String },
    #[error("cannot read or write the migration state {path}: {source}")]
    StateIo {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot read Docker Desktop's {path}: {reason}")]
    SettingsFile { path: PathBuf, reason: String },
    #[error("the migration state {path} is damaged ({reason}); pass --fresh to start over")]
    StateParse { path: PathBuf, reason: String },
    #[error(
        "the migration state belongs to another pair of engines (recorded {recorded}, now \
         {current}); pass --fresh to start over"
    )]
    StateMismatch { recorded: String, current: String },
    #[error("another `wisp migrate` is running (it holds {path})")]
    Locked { path: PathBuf },
    #[error(
        "the source engine has no image to create a helper container from, and the migration \
         never adds one to it; pull any small image there (`docker pull busybox`) and run again"
    )]
    NoHelperImage,
    #[error(
        "the Docker engine at {host} sent nothing for {seconds} s while {action}; it may have \
         stopped. Start it again and retry to resume"
    )]
    Stalled {
        host: String,
        action: String,
        seconds: u64,
    },
    #[error("the target did not load image {image}: {reason}")]
    Load { image: String, reason: String },
    #[error(
        "volume {volume} differs after the copy: source {source_manifest}, target {target_manifest}"
    )]
    Verify {
        volume: String,
        source_manifest: Box<Manifest>,
        target_manifest: Box<Manifest>,
    },
    #[error("cannot read the tar stream of volume {volume}: {source}")]
    Manifest {
        volume: String,
        #[source]
        source: io::Error,
    },
}
