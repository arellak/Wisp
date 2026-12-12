//! Where updates come from: release assets of arellak/Wisp on github.com, over HTTPS. GitHub
//! answers an asset request with a redirect to its download host, so redirects may also go to
//! `*.githubusercontent.com`, and nowhere else.

use semver::Version;
use wisp_core::config::UpdateChannel;

use crate::UpdateError;

pub const GITHUB_RELEASES: &str = "https://github.com/arellak/Wisp/releases";
pub const MANIFEST_NAME: &str = "latest.json";
pub const SIGNATURE_NAME: &str = "latest.json.sig";
/// The release whose assets the beta channel reads; the owner replaces them.
pub const BETA_TAG: &str = "beta";
const DOWNLOAD_HOST_SUFFIX: &str = ".githubusercontent.com";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseSource {
    base: String,
    loopback: bool,
}

impl ReleaseSource {
    pub fn github() -> Self {
        Self {
            base: GITHUB_RELEASES.to_owned(),
            loopback: false,
        }
    }

    /// A test server on this machine, over plain HTTP. Only tests build it.
    #[cfg(test)]
    pub(crate) fn loopback(address: std::net::SocketAddr) -> Self {
        Self {
            base: format!("http://{address}/arellak/Wisp/releases"),
            loopback: true,
        }
    }

    pub fn https_only(&self) -> bool {
        !self.loopback
    }

    pub fn manifest_url(&self, channel: UpdateChannel) -> String {
        match channel {
            UpdateChannel::Stable => format!("{}/latest/download/{MANIFEST_NAME}", self.base),
            UpdateChannel::Beta => self.asset_url(BETA_TAG, MANIFEST_NAME),
        }
    }

    /// The manifest published with one release, for a downgrade to it.
    pub fn tagged_manifest_url(&self, version: &Version) -> String {
        self.asset_url(&format!("v{version}"), MANIFEST_NAME)
    }

    pub fn asset_url(&self, tag: &str, name: &str) -> String {
        format!("{}/download/{tag}/{name}", self.base)
    }

    pub fn signature_url(manifest_url: &str) -> String {
        format!("{manifest_url}.sig")
    }

    /// A URL the client may request: an asset of this repository's releases.
    pub fn check_asset(&self, url: &str) -> Result<(), UpdateError> {
        let reject = |reason| {
            Err(UpdateError::UrlRejected {
                url: url.to_owned(),
                reason,
            })
        };
        let Some(rest) = url
            .strip_prefix(self.base.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return reject("not a release asset of arellak/Wisp on github.com");
        };
        let segments: Vec<&str> = rest.split('/').collect();
        let file = match segments.as_slice() {
            ["download", tag, file] if safe_segment(tag) => file,
            ["latest", "download", file] => file,
            _ => return reject("not a release asset of arellak/Wisp on github.com"),
        };
        if !safe_segment(file) {
            return reject("the asset name has characters a release asset never has");
        }
        Ok(())
    }

    /// Where a redirect may lead: another release asset, or GitHub's download host.
    pub fn check_redirect(&self, url: &str) -> Result<(), UpdateError> {
        if self.check_asset(url).is_ok() {
            return Ok(());
        }
        if self.loopback && url.starts_with(&self.origin()) {
            return Ok(());
        }
        let reject = |reason| {
            Err(UpdateError::UrlRejected {
                url: url.to_owned(),
                reason,
            })
        };
        let Some(rest) = url.strip_prefix("https://") else {
            return reject("a redirect must stay on HTTPS");
        };
        if url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
        {
            return reject("the address has characters a download host never sends");
        }
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let valid = host.ends_with(DOWNLOAD_HOST_SUFFIX)
            && host.len() > DOWNLOAD_HOST_SUFFIX.len()
            && host
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
        if !valid {
            return reject("redirects may only lead to GitHub's download host");
        }
        Ok(())
    }

    fn origin(&self) -> String {
        let after_scheme = self.base.find("://").map_or(0, |i| i + 3);
        let end = self.base[after_scheme..]
            .find('/')
            .map_or(self.base.len(), |i| after_scheme + i);
        format!("{}/", &self.base[..end])
    }
}

fn safe_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_urls_point_at_the_repository_releases() {
        let source = ReleaseSource::github();
        assert_eq!(
            source.manifest_url(UpdateChannel::Stable),
            "https://github.com/arellak/Wisp/releases/latest/download/latest.json",
        );
        assert_eq!(
            source.manifest_url(UpdateChannel::Beta),
            "https://github.com/arellak/Wisp/releases/download/beta/latest.json",
        );
        assert_eq!(
            source.tagged_manifest_url(&Version::new(0, 1, 0)),
            "https://github.com/arellak/Wisp/releases/download/v0.1.0/latest.json",
        );
        for url in [
            source.manifest_url(UpdateChannel::Stable),
            ReleaseSource::signature_url(&source.manifest_url(UpdateChannel::Stable)),
            source.asset_url("v0.2.0", "Wisp-0.2.0-x64.msi"),
        ] {
            source.check_asset(&url).unwrap();
        }
    }

    #[test]
    fn other_addresses_are_not_assets() {
        let source = ReleaseSource::github();
        for url in [
            "http://github.com/arellak/Wisp/releases/download/v0.2.0/Wisp-0.2.0-x64.msi",
            "https://github.com/someone/Wisp/releases/download/v0.2.0/Wisp-0.2.0-x64.msi",
            "https://github.com/arellak/Wisp/releases/download/v0.2.0/../../x.msi",
            "https://github.com/arellak/Wisp/releases/download/v0.2.0/x.msi?y=1",
            "https://github.com/arellak/Wisp/releases/download/v0.2.0/sub/x.msi",
            "https://github.com/arellak/Wisp/releases/download/v0.2.0/",
            "https://github.com/arellak/Wisp/releases/tag/v0.2.0",
            "https://github.com.evil.example/arellak/Wisp/releases/download/v0.2.0/x.msi",
            "https://github.com/arellak/Wisp/releasesX/download/v0.2.0/x.msi",
            "https://evil.example/x.msi",
            "https://github.com/arellak/Wisp/releases/download/v0.2.0/x y.msi",
        ] {
            assert!(source.check_asset(url).is_err(), "{url}");
        }
    }

    #[test]
    fn redirects_may_reach_the_download_host_only() {
        let source = ReleaseSource::github();
        for url in [
            "https://release-assets.githubusercontent.com/github-production-release-asset/1/2?sp=r&sig=abc",
            "https://objects.githubusercontent.com/x",
            "https://github.com/arellak/Wisp/releases/download/v0.2.0/latest.json",
        ] {
            source.check_redirect(url).unwrap();
        }
        for url in [
            "http://objects.githubusercontent.com/x",
            "https://githubusercontent.com/x",
            "https://objects.githubusercontent.com.evil.example/x",
            "https://user@objects.githubusercontent.com/x",
            "https://objects.githubusercontent.com:8443/x",
            "https://evil.example/?h=.githubusercontent.com",
            "https://github.com/someone/else",
            "https://objects.githubusercontent.com/a b",
        ] {
            assert!(source.check_redirect(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_loopback_source_accepts_its_own_server_only() {
        let source = ReleaseSource::loopback("127.0.0.1:4321".parse().unwrap());
        assert!(!source.https_only());
        source
            .check_asset("http://127.0.0.1:4321/arellak/Wisp/releases/download/v1.0.0/a.msi")
            .unwrap();
        source
            .check_redirect("http://127.0.0.1:4321/elsewhere")
            .unwrap();
        assert!(
            source
                .check_redirect("http://127.0.0.1:4322/elsewhere")
                .is_err(),
        );
        assert!(ReleaseSource::github().https_only());
    }
}
