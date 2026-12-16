use std::fmt;

use wisp_core::{ErrorCode, HasErrorCode};

use super::DEFAULT_DISTRO;

const TEST_PREFIX: &str = "wisp-test-";

/// A distro name Wisp may manage: `wisp` itself or a disposable `wisp-test-*` distro.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DistroName(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "refusing to manage the WSL distro {0:?}: Wisp only manages \"wisp\" and \"wisp-test-*\" distros"
)]
pub struct ForeignDistro(String);

impl HasErrorCode for ForeignDistro {
    fn code(&self) -> ErrorCode {
        ErrorCode::InvalidArgument
    }
}

impl DistroName {
    pub fn new(name: &str) -> Result<Self, ForeignDistro> {
        let allowed = name == DEFAULT_DISTRO
            || name.strip_prefix(TEST_PREFIX).is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            });
        if allowed {
            Ok(Self(name.to_owned()))
        } else {
            Err(ForeignDistro(name.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_test(&self) -> bool {
        self.0.starts_with(TEST_PREFIX)
    }

    /// Dedicated fast profiles get a fresh private network on every start.
    pub fn is_fast(&self) -> bool {
        self.0
            .strip_prefix("wisp-test-fast-")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

impl Default for DistroName {
    fn default() -> Self {
        Self(DEFAULT_DISTRO.to_owned())
    }
}

impl fmt::Display for DistroName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<std::ffi::OsStr> for DistroName {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dedicated_fast_profile_names_get_the_private_network() {
        let id = "0123456789abcdef0123456789abcdef";
        assert!(
            DistroName::new(&format!("wisp-test-fast-{id}"))
                .unwrap()
                .is_fast(),
        );
        for ordinary in [
            "wisp",
            "wisp-test-fast",
            "wisp-test-fast-x",
            "wisp-test-fast-0123456789abcdef0123456789abcdeg",
            "wisp-test-fast-0123456789abcdef0123456789abcdef0",
            "wisp-test-other-0123456789abcdef0123456789abcdef",
        ] {
            assert!(!DistroName::new(ordinary).unwrap().is_fast());
        }
    }

    #[test]
    fn accepts_wisp_and_test_distros() {
        assert_eq!(DistroName::new("wisp").unwrap(), DistroName::default());
        assert!(DistroName::new("wisp-test-backend").unwrap().is_test());
        assert!(!DistroName::default().is_test());
    }

    #[test]
    fn refuses_foreign_distros() {
        for name in [
            "docker-desktop",
            "docker-desktop-data",
            "Ubuntu",
            "wisp-test-",
            "wisp-build-1234",
            "wisp-test-a b",
            "wisp-test-../x",
            "",
        ] {
            assert!(DistroName::new(name).is_err(), "{name:?} was accepted");
        }
    }
}
