use std::{fmt, io, path::PathBuf, time::Duration};

use wisp_core::{ErrorCode, HasErrorCode};

use super::{DistroName, ForeignDistro, WslVersion, detect::MIN_WSL_VERSION, output};

const HINT_INSTALL: &str =
    "Run `wsl --install --no-distribution` in an administrator terminal and restart Windows.";
const HINT_UPDATE: &str = "Run `wsl --update`.";
const HINT_WSL1: &str =
    "Run `wsl --set-default-version 2`. Wisp itself always uses WSL 2, but other tools may not.";
const HINT_VIRTUALIZATION: &str = "Enable virtualization (Intel VT-x or AMD-V/SVM) in the BIOS/UEFI settings and the Windows feature \"Virtual Machine Platform\" (`wsl --install --no-distribution`), then restart Windows.";
const HINT_DISTRO: &str =
    "Start the engine again to reinstall it; images and volumes of the removed distro are gone.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WslAction {
    Version,
    List,
    Import,
    SetSparse,
    Compact,
    Move,
    Terminate,
    Unregister,
    Exec,
    Spawn,
}

impl fmt::Display for WslAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Version => "--version",
            Self::List => "--list",
            Self::Import => "--import",
            Self::SetSparse => "--manage --set-sparse",
            Self::Move => "--manage --move",
            Self::Compact => "--manage --compact",
            Self::Terminate => "--terminate",
            Self::Unregister => "--unregister",
            Self::Exec => "--exec",
            Self::Spawn => "--exec (engine)",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WslError {
    #[error("WSL is not installed. {HINT_INSTALL}")]
    NotInstalled,
    #[error(
        "{} is too old; Wisp needs WSL {MIN_WSL_VERSION} or newer. {HINT_UPDATE}",
        found.map_or_else(|| "the WSL built into Windows".to_owned(), |v| format!("WSL {v}")),
    )]
    TooOld { found: Option<WslVersion> },
    #[error("new WSL distros default to WSL 1. {HINT_WSL1}")]
    Wsl1Default,
    #[error(
        "hardware virtualization is not available, so WSL 2 cannot start. {HINT_VIRTUALIZATION}"
    )]
    VirtualizationDisabled,
    #[error("the WSL distro {0} is not registered. {HINT_DISTRO}")]
    DistroNotFound(DistroName),
    #[error(transparent)]
    Foreign(#[from] ForeignDistro),
    #[error("refusing to unregister {0}: Wisp only unregisters disposable wisp-test-* distros")]
    Protected(DistroName),
    #[error(
        "the WSL distro {distro} is not managed by Wisp: it is stored in {}, not in {}. Unregister or rename it, then start the engine again",
        found.as_ref().map_or_else(|| "an unknown location".to_owned(), |p| p.display().to_string()),
        expected.display(),
    )]
    NotManaged {
        distro: DistroName,
        found: Option<PathBuf>,
        expected: PathBuf,
    },
    #[error("cannot read the WSL registration of {distro}: {source}")]
    Registry {
        distro: DistroName,
        #[source]
        source: io::Error,
    },
    #[error("cannot run wsl.exe {action}: {source}")]
    Spawn {
        action: WslAction,
        #[source]
        source: io::Error,
    },
    #[error("wsl.exe {action} did not finish within {}s", after.as_secs())]
    Timeout { action: WslAction, after: Duration },
    #[error("wsl.exe {action} failed ({status}): {output}")]
    Failed {
        action: WslAction,
        status: String,
        code: Option<String>,
        output: String,
    },
}

impl WslError {
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Self::NotInstalled => Some(HINT_INSTALL),
            Self::TooOld { .. } => Some(HINT_UPDATE),
            Self::Wsl1Default => Some(HINT_WSL1),
            Self::VirtualizationDisabled => Some(HINT_VIRTUALIZATION),
            Self::DistroNotFound(_) => Some(HINT_DISTRO),
            _ => None,
        }
    }

    /// Whether wsl.exe failed with this (non-localized) error code, e.g. `ERROR_SHARING_VIOLATION`.
    pub fn has_code(&self, needle: &str) -> bool {
        matches!(self, Self::Failed { code: Some(code), .. } if code.contains(needle))
    }

    pub(crate) fn spawn(action: WslAction, source: io::Error) -> Self {
        if source.kind() == io::ErrorKind::NotFound {
            Self::NotInstalled
        } else {
            Self::Spawn { action, source }
        }
    }

    /// Turns a failed wsl.exe run into the most specific error its (non-localized) error code allows.
    pub(crate) fn from_output(
        action: WslAction,
        distro: Option<&DistroName>,
        status: String,
        text: &str,
    ) -> Self {
        let code = output::error_code(text);
        let has = |needle: &str| code.is_some_and(|c| c.contains(needle));
        if has("WSL_E_DISTRO_NOT_FOUND")
            && let Some(distro) = distro
        {
            return Self::DistroNotFound(distro.clone());
        }
        if has("HCS_E_HYPERV_NOT_INSTALLED") {
            return Self::VirtualizationDisabled;
        }
        if has("WSL_E_WSL_OPTIONAL_COMPONENT_REQUIRED") {
            return Self::NotInstalled;
        }
        Self::Failed {
            action,
            status,
            code: code.map(str::to_owned),
            output: text.trim().to_owned(),
        }
    }
}

impl HasErrorCode for WslError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::NotInstalled => ErrorCode::WslMissing,
            Self::TooOld { .. } => ErrorCode::WslTooOld,
            Self::Wsl1Default => ErrorCode::Wsl1Default,
            Self::VirtualizationDisabled => ErrorCode::VirtualizationDisabled,
            Self::DistroNotFound(_) => ErrorCode::DistroMissing,
            Self::Foreign(e) => e.code(),
            Self::Protected(_) => ErrorCode::InvalidArgument,
            Self::NotManaged { .. } => ErrorCode::Conflict,
            Self::Registry { .. } => ErrorCode::Io,
            Self::Spawn { .. } => ErrorCode::Io,
            Self::Timeout { .. } | Self::Failed { .. } => ErrorCode::EngineFailed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wsl::output::decode_output;

    fn classify(text: &str) -> WslError {
        WslError::from_output(
            WslAction::Exec,
            Some(&DistroName::new("wisp-test-x").unwrap()),
            "exit code: 1".to_owned(),
            text,
        )
    }

    #[test]
    fn captured_distro_not_found_is_typed() {
        let text = decode_output(include_bytes!("fixtures/distro-not-found.utf16"));
        let err = classify(&text);
        assert!(matches!(err, WslError::DistroNotFound(_)));
        assert_eq!(err.code(), ErrorCode::DistroMissing);
    }

    #[test]
    fn virtualization_errors_are_typed() {
        let text = "Please enable the Virtual Machine Platform Windows feature and ensure virtualization is enabled in the BIOS.\r\nFor information please visit https://aka.ms/enablevirtualization\r\nError code: Wsl/Service/CreateInstance/CreateVm/HCS/HCS_E_HYPERV_NOT_INSTALLED\r\n";
        let err = classify(text);
        assert_eq!(err.code(), ErrorCode::VirtualizationDisabled);
        assert!(err.hint().unwrap().contains("BIOS"));
    }

    #[test]
    fn unknown_failures_keep_code_and_output() {
        let text = "Catastrophic failure\r\nError code: Wsl/Service/E_UNEXPECTED\r\n";
        match classify(text) {
            WslError::Failed { code, output, .. } => {
                assert_eq!(code.as_deref(), Some("Wsl/Service/E_UNEXPECTED"));
                assert!(output.starts_with("Catastrophic failure"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn missing_wsl_exe_means_not_installed() {
        let err = WslError::spawn(WslAction::Version, io::ErrorKind::NotFound.into());
        assert_eq!(err.code(), ErrorCode::WslMissing);
        assert!(err.to_string().contains("wsl --install"));
    }

    #[test]
    fn too_old_names_the_version() {
        let err = WslError::TooOld {
            found: WslVersion::parse("1.2.5.0"),
        };
        assert_eq!(err.code(), ErrorCode::WslTooOld);
        assert!(err.to_string().starts_with("WSL 1.2.5.0 is too old"));
        assert!(
            WslError::TooOld { found: None }
                .to_string()
                .starts_with("the WSL built into Windows"),
        );
    }
}
