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
        Self::named(&format!("wisp-{sid}"))
    }

    #[cfg(not(windows))]
    pub fn for_current_user() -> Result<Self, EndpointError> {
        Self::named("wisp")
    }

    #[cfg(windows)]
    pub fn named(name: &str) -> Result<Self, EndpointError> {
        Ok(Self {
            address: PathBuf::from(format!(r"\\.\pipe\{name}")),
        })
    }

    #[cfg(not(windows))]
    pub fn named(name: &str) -> Result<Self, EndpointError> {
        Ok(Self {
            address: runtime_dir()?.join(format!("{name}.sock")),
        })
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

#[cfg(not(windows))]
fn runtime_dir() -> Result<PathBuf, EndpointError> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    {
        return Ok(dir);
    }
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".wisp").join("run"))
        .ok_or_else(|| {
            EndpointError(io::Error::new(
                io::ErrorKind::NotFound,
                "neither XDG_RUNTIME_DIR nor a home directory is available",
            ))
        })
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn socket_lives_in_the_user_runtime_dir() {
        let endpoint = Endpoint::named("wisp-test").unwrap();
        assert_eq!(
            endpoint.address(),
            runtime_dir().unwrap().join("wisp-test.sock"),
        );
        assert_ne!(
            endpoint.address().parent(),
            Some(std::env::temp_dir().as_path()),
        );
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn named_pipe_address() {
        let endpoint = Endpoint::named("wisp-test").unwrap();
        assert_eq!(endpoint.to_string(), r"\\.\pipe\wisp-test");
    }

    #[test]
    fn current_user_pipe_contains_sid() {
        let endpoint = Endpoint::for_current_user().unwrap();
        let address = endpoint.to_string();
        assert!(address.starts_with(r"\\.\pipe\wisp-S-1-"), "{address}");
    }
}
