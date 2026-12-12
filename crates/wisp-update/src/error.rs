use std::{io, path::PathBuf};

use wisp_core::{ErrorCode, HasErrorCode};

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error(
        "this build has no update key (release/update-key.pub is the placeholder), so it cannot verify updates"
    )]
    NoKey,
    #[error("invalid key file: {0}")]
    InvalidKey(String),
    #[error("the signature of the release manifest is not valid")]
    BadSignature,
    #[error("invalid release manifest: {0}")]
    InvalidManifest(String),
    #[error("`{version}` is not a version: {message}")]
    InvalidVersion { version: String, message: String },
    #[error("{url} is not an address updates may come from: {reason}")]
    UrlRejected { url: String, reason: &'static str },
    #[error("cannot download {url}: {message}")]
    Http { url: String, message: String },
    #[error("{url} answered HTTP {status}")]
    Status { url: String, status: u16 },
    #[error("{url} redirected more than {limit} times")]
    TooManyRedirects { url: String, limit: usize },
    #[error("{url} is larger than {limit} bytes")]
    TooLarge { url: String, limit: u64 },
    #[error("the installer's SHA256 is {actual}, the signed manifest says {expected}")]
    HashMismatch { expected: String, actual: String },
    #[error("the installer has {actual} bytes, the signed manifest says {expected}")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("the manifest is for version {found}, expected {expected}")]
    VersionMismatch { expected: String, found: String },
    #[error("release {version} has no installer for {arch}")]
    NoInstaller { version: String, arch: String },
    #[error("cannot use {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl UpdateError {
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// The download or its content was refused on purpose, as opposed to a failed transfer.
    pub fn is_rejection(&self) -> bool {
        self.code() == ErrorCode::UpdateRejected
    }
}

impl HasErrorCode for UpdateError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::BadSignature
            | Self::InvalidManifest(_)
            | Self::InvalidVersion { .. }
            | Self::UrlRejected { .. }
            | Self::TooManyRedirects { .. }
            | Self::TooLarge { .. }
            | Self::HashMismatch { .. }
            | Self::SizeMismatch { .. }
            | Self::VersionMismatch { .. } => ErrorCode::UpdateRejected,
            Self::NoKey | Self::Http { .. } | Self::Status { .. } | Self::NoInstaller { .. } => {
                ErrorCode::UpdateUnavailable
            }
            Self::InvalidKey(_) => ErrorCode::ConfigInvalid,
            Self::Io { .. } => ErrorCode::Io,
        }
    }
}
