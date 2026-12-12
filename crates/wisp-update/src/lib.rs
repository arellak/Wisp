//! Auto-update (GH-60): signed release manifests on GitHub Releases, verified installer
//! downloads and the msiexec plan that replaces the running install.

mod error;
mod hex;
pub mod http;
pub mod install;
pub mod key;
pub mod manifest;
pub mod record;
pub mod releases;
pub mod signature;
pub mod source;

pub use error::UpdateError;
pub use http::HttpClient;
pub use install::{InstallOutcome, InstallPlan, InstallStep};
pub use key::{PublicKeyFile, SecretKey, UpdateKey};
pub use manifest::{Arch, Installer, Manifest};
pub use record::{InstallResult, PendingUpdate, UpdateKind};
pub use releases::{GithubReleases, Releases, VerifiedInstaller};
pub use semver::Version;
pub use source::{MANIFEST_NAME, ReleaseSource, SIGNATURE_NAME};

/// The version of this build, as the manifest compares it.
pub fn current_version() -> Result<Version, UpdateError> {
    Version::parse(wisp_core::VERSION).map_err(|e| UpdateError::InvalidVersion {
        version: wisp_core::VERSION.to_owned(),
        message: e.to_string(),
    })
}

/// Whether `candidate` replaces `current`: strictly newer, so a replayed older manifest is no
/// update.
pub fn is_newer(candidate: &Version, current: &Version) -> bool {
    candidate > current
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn only_a_strictly_newer_version_is_an_update() {
        assert!(is_newer(&v("0.2.0"), &v("0.1.0")));
        assert!(is_newer(&v("0.1.1"), &v("0.1.0")));
        assert!(is_newer(&v("1.0.0"), &v("0.99.99")));
        assert!(is_newer(&v("0.10.0"), &v("0.9.0")));
        assert!(!is_newer(&v("0.1.0"), &v("0.1.0")));
        assert!(!is_newer(&v("0.1.0"), &v("0.2.0")));
    }

    #[test]
    fn pre_releases_sort_before_their_release() {
        assert!(is_newer(&v("0.2.0"), &v("0.2.0-beta.1")));
        assert!(is_newer(&v("0.2.0-beta.2"), &v("0.2.0-beta.1")));
        assert!(is_newer(&v("0.2.0-beta.1"), &v("0.1.0")));
        assert!(!is_newer(&v("0.2.0-beta.1"), &v("0.2.0")));
    }

    #[test]
    fn this_build_has_a_version() {
        assert_eq!(current_version().unwrap().to_string(), wisp_core::VERSION);
    }
}
