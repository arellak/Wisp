use std::fmt;

use super::{WslError, cli};

/// `wsl --manage --set-sparse` and the `WSL_UTF8` switch arrived with the Store-based WSL 2.
pub const MIN_WSL_VERSION: WslVersion = WslVersion([2, 0, 0, 0]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WslVersion([u32; 4]);

impl WslVersion {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = [0; 4];
        let mut count = 0;
        for (slot, part) in parts.iter_mut().zip(text.split('.')) {
            *slot = part.parse().ok()?;
            count += 1;
        }
        (count >= 2 && text.split('.').count() <= 4).then_some(Self(parts))
    }
}

impl fmt::Display for WslVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionReport {
    pub wsl: WslVersion,
    pub kernel: Option<String>,
    pub windows: Option<String>,
}

/// Parses `wsl --version`. The labels are localized, but the line order is fixed:
/// WSL, kernel, WSLg, MSRDC, Direct3D, DXCore, Windows.
pub fn parse_version_output(text: &str) -> Option<VersionReport> {
    let values: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.rsplit([':', '：']).next())
        .map(str::trim)
        .collect();
    let wsl = WslVersion::parse(values.first()?)?;
    let field = |index: usize| {
        values
            .get(index)
            .filter(|value| !value.is_empty())
            .map(|value| (*value).to_owned())
    };
    Some(VersionReport {
        wsl,
        kernel: field(1),
        windows: (values.len() >= 7)
            .then(|| field(values.len() - 1))
            .flatten(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslInfo {
    pub version: VersionReport,
    /// `None` when unset, which means WSL 2 for the Store-based WSL.
    pub default_version: Option<u32>,
    /// `None` when it cannot be determined on this platform.
    pub virtualization: Option<bool>,
}

impl WslInfo {
    /// Every fixable problem, for `wisp doctor` and the installer.
    pub fn problems(&self) -> Vec<WslError> {
        let mut problems = Vec::new();
        if self.version.wsl < MIN_WSL_VERSION {
            problems.push(WslError::TooOld {
                found: Some(self.version.wsl),
            });
        }
        if self.virtualization == Some(false) {
            problems.push(WslError::VirtualizationDisabled);
        }
        if self.default_version == Some(1) {
            problems.push(WslError::Wsl1Default);
        }
        problems
    }

    /// Fails on problems that stop Wisp's own distro. A WSL 1 default does not: Wisp imports with `--version 2`.
    pub fn ensure_usable(&self) -> Result<(), WslError> {
        match self
            .problems()
            .into_iter()
            .find(|problem| !matches!(problem, WslError::Wsl1Default))
        {
            Some(problem) => Err(problem),
            None => Ok(()),
        }
    }
}

pub(crate) fn classify_version_failure(text: &str) -> WslError {
    let error = WslError::from_output(super::WslAction::Version, None, String::new(), text);
    if !matches!(error, WslError::Failed { .. }) {
        return error;
    }
    if text.contains("--distribution") {
        WslError::TooOld { found: None }
    } else if text.contains("--install") {
        WslError::NotInstalled
    } else {
        error
    }
}

pub async fn detect() -> Result<WslInfo, WslError> {
    let version = cli::version().await?;
    Ok(WslInfo {
        version,
        default_version: super::win32::default_version(),
        virtualization: super::win32::virtualization_available(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wsl::{decode_output, output::tests::utf16le};

    fn report(version: &str) -> WslInfo {
        WslInfo {
            version: VersionReport {
                wsl: WslVersion::parse(version).unwrap(),
                kernel: None,
                windows: None,
            },
            default_version: None,
            virtualization: Some(true),
        }
    }

    #[test]
    fn parses_captured_utf16_version_output() {
        let text = decode_output(include_bytes!("fixtures/version-3.0.5.utf16"));
        let report = parse_version_output(&text).unwrap();
        assert_eq!(report.wsl, WslVersion([3, 0, 5, 0]));
        assert_eq!(report.kernel.as_deref(), Some("6.18.58.1-1"));
        assert_eq!(report.windows.as_deref(), Some("10.0.26300.10248"));
    }

    #[test]
    fn parses_captured_utf8_version_output() {
        let text = decode_output(include_bytes!("fixtures/version-3.0.5.utf8"));
        assert_eq!(
            parse_version_output(&text).unwrap().wsl,
            WslVersion([3, 0, 5, 0]),
        );
    }

    #[test]
    fn parses_localized_version_output() {
        let german = "WSL-Version: 2.0.14.0\r\nKernelversion: 5.15.133.1-1\r\nWSLg-Version: 1.0.59\r\nMSRDC-Version: 1.2.4677\r\nDirect3D-Version: 1.611.1-81528511\r\nDXCore-Version: 10.0.25131.1002-220531-1700.rs-onecore-base2-hyp\r\nWindows-Version: 10.0.22631.2861\r\n";
        let report = parse_version_output(&decode_output(&utf16le(german, false))).unwrap();
        assert_eq!(report.wsl, WslVersion([2, 0, 14, 0]));
        assert_eq!(report.kernel.as_deref(), Some("5.15.133.1-1"));
        assert_eq!(report.windows.as_deref(), Some("10.0.22631.2861"));

        let chinese = "WSL 版本： 2.3.26.0\r\n内核版本： 5.15.167.4-1\r\n";
        assert_eq!(
            parse_version_output(chinese).unwrap().wsl,
            WslVersion([2, 3, 26, 0]),
        );
    }

    #[test]
    fn usage_text_is_not_a_version() {
        let text = decode_output(include_bytes!("fixtures/help.utf16"));
        assert_eq!(parse_version_output(&text), None);
        assert!(matches!(
            classify_version_failure(&text),
            WslError::TooOld { found: None },
        ));
    }

    #[test]
    fn missing_optional_component_means_not_installed() {
        let stub = "The Windows Subsystem for Linux is not installed. You can install by running 'wsl.exe --install'.\r\nFor more information please visit https://aka.ms/wslinstall\r\n";
        assert!(matches!(
            classify_version_failure(stub),
            WslError::NotInstalled,
        ));
        let coded = "Error code: Wsl/WSL_E_WSL_OPTIONAL_COMPONENT_REQUIRED\r\n";
        assert!(matches!(
            classify_version_failure(coded),
            WslError::NotInstalled,
        ));
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(WslVersion::parse("2.0.14.0").unwrap() > WslVersion::parse("2.0.9").unwrap());
        assert!(WslVersion::parse("1.2.5.0").unwrap() < MIN_WSL_VERSION);
        assert_eq!(WslVersion::parse("6.18.58.1-1"), None);
        assert_eq!(WslVersion::parse("2"), None);
        assert_eq!(WslVersion::parse("1.2.3.4.5"), None);
    }

    #[test]
    fn current_wsl_has_no_problems() {
        assert!(report("3.0.5.0").problems().is_empty());
        assert!(report("3.0.5.0").ensure_usable().is_ok());
    }

    #[test]
    fn old_wsl_and_disabled_virtualization_are_blocking() {
        assert!(matches!(
            report("1.2.5.0").ensure_usable(),
            Err(WslError::TooOld { .. }),
        ));
        let mut info = report("2.6.1.0");
        info.virtualization = Some(false);
        assert!(matches!(
            info.ensure_usable(),
            Err(WslError::VirtualizationDisabled),
        ));
    }

    #[test]
    fn wsl1_default_is_reported_but_not_blocking() {
        let mut info = report("2.6.1.0");
        info.default_version = Some(1);
        assert!(matches!(info.problems()[..], [WslError::Wsl1Default]));
        assert!(info.ensure_usable().is_ok());
    }
}
