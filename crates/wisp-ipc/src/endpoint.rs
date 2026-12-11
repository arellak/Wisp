use std::{fmt, io, path::PathBuf};

use wisp_core::{ErrorCode, HasErrorCode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    address: PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("cannot determine the control endpoint for the current user: {0}")]
pub struct EndpointError(#[source] io::Error);

impl HasErrorCode for EndpointError {
    fn code(&self) -> ErrorCode {
        ErrorCode::Internal
    }
}

impl Endpoint {
    #[cfg(windows)]
    pub fn for_current_user() -> Result<Self, EndpointError> {
        let sid = crate::win32::current_user_sid().map_err(EndpointError)?;
        Ok(Self::named(&format!("wisp-{sid}")))
    }

    #[cfg(not(windows))]
    pub fn for_current_user() -> Result<Self, EndpointError> {
        Ok(Self::named("wisp"))
    }

    #[cfg(windows)]
    pub fn named(name: &str) -> Self {
        Self {
            address: PathBuf::from(format!(r"\\.\pipe\{name}")),
        }
    }

    #[cfg(not(windows))]
    pub fn named(name: &str) -> Self {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self {
            address: dir.join(format!("{name}.sock")),
        }
    }

    pub fn address(&self) -> &std::path::Path {
        &self.address
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.address.display())
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn named_pipe_address() {
        let endpoint = Endpoint::named("wisp-test");
        assert_eq!(endpoint.to_string(), r"\\.\pipe\wisp-test");
    }

    #[test]
    fn current_user_pipe_contains_sid() {
        let endpoint = Endpoint::for_current_user().unwrap();
        let address = endpoint.to_string();
        assert!(address.starts_with(r"\\.\pipe\wisp-S-1-"), "{address}");
    }
}
